#include "rack.h"

#include <algorithm>
#include <cmath>
#include <cstdio>
#include <cstring>
#include <mutex>

#include "cfvst.h"
#include "editor.h"
#include "fileio.h"
#include "pluginterfaces/base/funknownimpl.h"
#include "public.sdk/source/common/memorystream.h"
#include "public.sdk/source/vst/hosting/hostclasses.h"
#include "textconv.h"

namespace cf {

using namespace Steinberg;
using namespace Steinberg::Vst;

namespace {

constexpr double kRate = 48000.0;

class CrossfadeHost : public HostApplication {
public:
    tresult PLUGIN_API getName(String128 name) override {
        std::u16string s = toU16("Crossfade");
        size_t n = std::min<size_t>(s.size(), 127);
        std::memcpy(name, s.data(), n * sizeof(char16));
        name[n] = 0;
        return kResultTrue;
    }
};

std::string lower(std::string s) {
    for (char& c : s)
        if (c >= 'A' && c <= 'Z')
            c = static_cast<char>(c - 'A' + 'a');
    return s;
}

} // namespace

class ComponentHandler : public U::Implements<U::Directly<IComponentHandler>> {
public:
    explicit ComponentHandler(Plugin* plugin) : plugin_(plugin) {}
    void detach() { plugin_ = nullptr; }

    tresult PLUGIN_API beginEdit(ParamID) override { return kResultOk; }
    tresult PLUGIN_API performEdit(ParamID id, ParamValue value) override {
        if (plugin_)
            plugin_->onEdit(id, value);
        return kResultOk;
    }
    tresult PLUGIN_API endEdit(ParamID) override { return kResultOk; }
    tresult PLUGIN_API restartComponent(int32 flags) override {
        if (plugin_ && (flags & (kParamValuesChanged | kParamTitlesChanged)))
            plugin_->onValuesChanged();
        return kResultOk;
    }

private:
    Plugin* plugin_;
};

void reply(const json::Value& msg) {
    static std::mutex lock;
    std::string line = msg.dump();
    line += '\n';
    std::lock_guard<std::mutex> guard(lock);
    std::fwrite(line.data(), 1, line.size(), stdout);
    std::fflush(stdout);
}

FUnknown* hostContext() {
    // Lives for the whole process: plugins may hold on to it.
    static CrossfadeHost* host = new CrossfadeHost;
    return host;
}

// ---- Plugin ----------------------------------------------------------------

Plugin::Plugin(uint64_t cfgId, std::string stateFile)
    : cfgId_(cfgId), stateFile_(std::move(stateFile)) {}

Plugin::~Plugin() {
    shutdown();
}

bool Plugin::load(const std::string& path, const std::string& classId, const std::string& name,
                  std::string& error) {
    if (!pathExists(path)) {
        error = "The plugin is no longer installed (" + path + ")";
        return false;
    }
    std::string moduleError;
    module_ = VST3::Hosting::Module::create(path, moduleError);
    if (!module_) {
        error = moduleError.empty() ? "Cannot load the plugin file" : moduleError;
        return false;
    }
    const auto& factory = module_->getFactory();
    factory.setHostContext(hostContext());

    auto infos = factory.classInfos();
    const VST3::Hosting::ClassInfo* chosen = nullptr;
    // By class id first, then by name (the id may have changed in an
    // update), then the module's first effect.
    for (const auto& ci : infos)
        if (ci.category() == kVstAudioEffectClass && !classId.empty() &&
            lower(ci.ID().toString()) == lower(classId)) {
            chosen = &ci;
            break;
        }
    if (!chosen)
        for (const auto& ci : infos)
            if (ci.category() == kVstAudioEffectClass && !name.empty() && ci.name() == name) {
                chosen = &ci;
                break;
            }
    if (!chosen)
        for (const auto& ci : infos)
            if (ci.category() == kVstAudioEffectClass) {
                chosen = &ci;
                break;
            }
    if (!chosen) {
        error = "The file contains no audio effect";
        return false;
    }
    name_ = chosen->name();

    component_ = factory.createInstance<IComponent>(chosen->ID());
    if (!component_) {
        error = "The plugin could not be created";
        return false;
    }
    if (component_->initialize(hostContext()) != kResultOk) {
        error = "The plugin failed to initialize";
        return false;
    }
    initialized_ = true;

    controller_ = U::cast<IEditController>(component_);
    if (!controller_) {
        TUID cid;
        if (component_->getControllerClassId(cid) == kResultTrue) {
            auto controller = factory.createInstance<IEditController>(VST3::UID::fromTUID(cid));
            if (controller && controller->initialize(hostContext()) == kResultOk) {
                controller_ = controller;
                separateController_ = true;
                controllerInitialized_ = true;
            }
        }
    }
    if (separateController_) {
        componentCP_ = U::cast<IConnectionPoint>(component_);
        controllerCP_ = U::cast<IConnectionPoint>(controller_);
        if (componentCP_ && controllerCP_) {
            componentCP_->connect(controllerCP_);
            controllerCP_->connect(componentCP_);
        } else {
            componentCP_ = nullptr;
            controllerCP_ = nullptr;
        }
    }
    handler_ = owned(new ComponentHandler(this));
    if (controller_)
        controller_->setComponentHandler(handler_);

    processor_ = U::cast<IAudioProcessor>(component_);
    if (!processor_) {
        error = "The plugin does not process audio";
        return false;
    }
    if (processor_->canProcessSampleSize(kSample32) != kResultTrue) {
        error = "The plugin does not support 32-bit processing";
        return false;
    }
    if (!setupBuses(error))
        return false;
    // Before any state is restored: plugins derive settings from the
    // sample rate as soon as their state changes.
    ProcessSetup setup {kRealtime, kSample32, static_cast<int32>(CFVST_MAX_FRAMES), kRate};
    if (processor_->setupProcessing(setup) != kResultOk) {
        error = "The plugin does not support 48 kHz processing";
        return false;
    }

    int32 count = controller_ ? controller_->getParameterCount() : 0;
    int32 capacity = std::max(count, 64);
    toProcessor_.setMaxParameters(std::max(capacity, 512));
    fromProcessor_.setMaxParameters(std::max(capacity, 512));
    inChanges_.setMaxParameters(capacity);
    outChanges_.setMaxParameters(capacity);
    return true;
}

bool Plugin::setupBuses(std::string& error) {
    int32 ins = component_->getBusCount(kAudio, kInput);
    int32 outs = component_->getBusCount(kAudio, kOutput);
    if (ins < 1 || outs < 1) {
        error = "Not an audio effect (no audio input or output)";
        return false;
    }
    std::vector<SpeakerArrangement> inArr(ins, SpeakerArr::kEmpty);
    std::vector<SpeakerArrangement> outArr(outs, SpeakerArr::kEmpty);
    for (int32 i = 0; i < ins; i++)
        processor_->getBusArrangement(kInput, i, inArr[i]);
    for (int32 i = 0; i < outs; i++)
        processor_->getBusArrangement(kOutput, i, outArr[i]);
    // Stereo through, else mono, else mono in / stereo out; failing all
    // three the plugin keeps its own layout and is adapted below.
    const std::pair<SpeakerArrangement, SpeakerArrangement> wanted[] = {
        {SpeakerArr::kStereo, SpeakerArr::kStereo},
        {SpeakerArr::kMono, SpeakerArr::kMono},
        {SpeakerArr::kMono, SpeakerArr::kStereo},
    };
    for (const auto& [in, out] : wanted) {
        inArr[0] = in;
        outArr[0] = out;
        if (processor_->setBusArrangements(inArr.data(), ins, outArr.data(), outs) == kResultTrue)
            break;
    }
    BusInfo info {};
    if (component_->getBusInfo(kAudio, kInput, 0, info) == kResultTrue)
        inChannels_ = info.channelCount;
    if (component_->getBusInfo(kAudio, kOutput, 0, info) == kResultTrue)
        outChannels_ = info.channelCount;
    if (inChannels_ < 1 || outChannels_ < 1) {
        error = "The plugin's audio layout is not supported";
        return false;
    }
    for (int32 i = 0; i < ins; i++)
        component_->activateBus(kAudio, kInput, i, i == 0);
    for (int32 i = 0; i < outs; i++)
        component_->activateBus(kAudio, kOutput, i, i == 0);
    for (int32 i = 0; i < component_->getBusCount(kEvent, kInput); i++)
        component_->activateBus(kEvent, kInput, i, false);
    for (int32 i = 0; i < component_->getBusCount(kEvent, kOutput); i++)
        component_->activateBus(kEvent, kOutput, i, false);
    return true;
}

void Plugin::restoreState() {
    std::string data;
    if (!component_ || !readFile(stateFile_, data))
        return;
    // "CFV3", then the component's and the controller's state, each
    // prefixed with its length (u32, little endian).
    auto u32 = [&](size_t at) -> uint32_t {
        uint32_t v = 0;
        for (int i = 3; i >= 0; i--)
            v = (v << 8) | static_cast<unsigned char>(data[at + i]);
        return v;
    };
    if (data.size() < 12 || data.compare(0, 4, "CFV3") != 0)
        return;
    uint32_t compLen = u32(4);
    if (8 + static_cast<size_t>(compLen) + 4 > data.size())
        return;
    uint32_t ctrlLen = u32(8 + compLen);
    if (12 + static_cast<size_t>(compLen) + ctrlLen > data.size())
        return;
    char* base = data.data();
    if (compLen > 0) {
        MemoryStream comp(base + 8, compLen);
        component_->setState(&comp);
        if (controller_) {
            comp.seek(0, IBStream::kIBSeekSet, nullptr);
            controller_->setComponentState(&comp);
        }
    }
    if (ctrlLen > 0 && controller_) {
        MemoryStream ctrl(base + 12 + compLen, ctrlLen);
        controller_->setState(&ctrl);
    }
}

void Plugin::saveState() {
    if (!component_ || stateFile_.empty())
        return;
    MemoryStream comp;
    if (component_->getState(&comp) != kResultOk)
        comp.setSize(0);
    MemoryStream ctrl;
    if (!controller_ || controller_->getState(&ctrl) != kResultOk)
        ctrl.setSize(0);
    std::string out = "CFV3";
    auto put = [&](uint32_t v) {
        for (int i = 0; i < 4; i++)
            out += static_cast<char>((v >> (8 * i)) & 0xFF);
    };
    put(static_cast<uint32_t>(comp.getSize()));
    out.append(comp.getData() ? comp.getData() : "", static_cast<size_t>(comp.getSize()));
    put(static_cast<uint32_t>(ctrl.getSize()));
    out.append(ctrl.getData() ? ctrl.getData() : "", static_cast<size_t>(ctrl.getSize()));
    writeFileAtomic(stateFile_, out);
}

bool Plugin::start(std::string& error) {
    if (component_->setActive(true) != kResultOk) {
        error = "The plugin could not be activated";
        return false;
    }
    active_ = true;

    size_t n = CFVST_MAX_FRAMES;
    mono_.assign(n, 0.f);
    outL_.assign(n, 0.f);
    outR_.assign(n, 0.f);
    silence_.assign(n, 0.f);
    sink_.assign(n, 0.f);
    data_.prepare(*component_, 0, kSample32);
    // Every channel of every bus gets a buffer: the inactive side-chain
    // inputs read silence, inactive outputs write into a sink.
    for (int32 b = 0; b < data_.numInputs; b++)
        for (int32 c = 0; c < data_.inputs[b].numChannels; c++)
            data_.setChannelBuffer(kInput, b, c, silence_.data());
    for (int32 b = 0; b < data_.numOutputs; b++)
        for (int32 c = 0; c < data_.outputs[b].numChannels; c++)
            data_.setChannelBuffer(kOutput, b, c, sink_.data());
    data_.inputParameterChanges = &inChanges_;
    data_.outputParameterChanges = &outChanges_;
    context_.sampleRate = kRate;
    context_.tempo = 120;
    context_.timeSigNumerator = 4;
    context_.timeSigDenominator = 4;
    context_.state = ProcessContext::kTempoValid | ProcessContext::kTimeSigValid;
    data_.processContext = &context_;

    processor_->setProcessing(true);
    processing_ = true;
    hasEditor_ = editorSupported(*this);
    return true;
}

void Plugin::shutdown() {
    if (editor)
        closeEditor(*this);
    if (processing_ && processor_)
        processor_->setProcessing(false);
    processing_ = false;
    if (active_ && component_)
        component_->setActive(false);
    active_ = false;
    data_.unprepare();
    if (componentCP_ && controllerCP_) {
        componentCP_->disconnect(controllerCP_);
        controllerCP_->disconnect(componentCP_);
    }
    componentCP_ = nullptr;
    controllerCP_ = nullptr;
    if (controller_)
        controller_->setComponentHandler(nullptr);
    if (handler_)
        handler_->detach();
    if (controllerInitialized_ && controller_)
        controller_->terminate();
    controllerInitialized_ = false;
    controller_ = nullptr;
    processor_ = nullptr;
    if (initialized_ && component_)
        component_->terminate();
    initialized_ = false;
    component_ = nullptr;
    handler_ = nullptr;
    // Last: every object of the module must be gone before it unloads.
    module_.reset();
}

json::Value Plugin::describe() {
    json::Value out = json::Value::object();
    out.set("cfg_id", cfgId_);
    out.set("ok", true);
    out.set("name", name_);
    out.set("has_ui", hasEditor_);
    json::Value list = json::Value::array();
    params_.clear();
    reported_.clear();
    int32 count = controller_ ? controller_->getParameterCount() : 0;
    for (int32 i = 0; i < count; i++) {
        ParameterInfo info {};
        if (controller_->getParameterInfo(i, info) != kResultOk)
            continue;
        const int32 skip = ParameterInfo::kIsReadOnly | ParameterInfo::kIsHidden |
                           ParameterInfo::kIsProgramChange | ParameterInfo::kIsBypass;
        if (info.flags & skip)
            continue;
        double a = controller_->normalizedParamToPlain(info.id, 0.0);
        double b = controller_->normalizedParamToPlain(info.id, 1.0);
        std::string title = narrow(info.title);
        std::string units = narrow(info.units);
        if (title.empty())
            title = "Parameter " + std::to_string(info.id);
        if (!units.empty() && units != " ")
            title += " (" + units + ")";
        ParamDesc desc {info.id, title, std::min(a, b), std::max(a, b), info.stepCount == 1,
                        info.stepCount > 1};
        double norm = controller_->getParamNormalized(info.id);
        json::Value p = json::Value::object();
        p.set("index", static_cast<uint32_t>(info.id));
        p.set("name", desc.name);
        p.set("min", desc.min);
        p.set("max", desc.max);
        p.set("def", controller_->normalizedParamToPlain(info.id, info.defaultNormalizedValue));
        p.set("value", controller_->normalizedParamToPlain(info.id, norm));
        p.set("toggled", desc.toggled);
        p.set("integer", desc.integer);
        list.push(std::move(p));
        params_.push_back(desc);
        reported_.emplace_back(info.id, norm);
    }
    out.set("params", std::move(list));
    return out;
}

void Plugin::setParam(ParamID id, double plain) {
    if (!controller_)
        return;
    double norm = std::clamp(controller_->plainParamToNormalized(id, plain), 0.0, 1.0);
    controller_->setParamNormalized(id, norm);
    toProcessor_.addChange(id, norm, 0);
    for (auto& [pid, value] : reported_)
        if (pid == id)
            value = norm;
}

void Plugin::applyParams(const json::Value& params) {
    for (const auto& [key, value] : params.members()) {
        char* end = nullptr;
        unsigned long id = std::strtoul(key.c_str(), &end, 10);
        if (end && *end == '\0' && value.isNumber())
            setParam(static_cast<ParamID>(id), value.asNumber());
    }
}

void Plugin::reportParam(ParamID id, double normalized) {
    for (auto& [pid, value] : reported_)
        if (pid == id)
            value = normalized;
    if (!controller_)
        return;
    json::Value msg = json::Value::object();
    msg.set("reply", "param");
    msg.set("cfg_id", cfgId_);
    msg.set("param", static_cast<uint32_t>(id));
    msg.set("value", controller_->normalizedParamToPlain(id, normalized));
    reply(msg);
}

void Plugin::onEdit(ParamID id, double normalized) {
    toProcessor_.addChange(id, normalized, 0);
    bool listed = std::any_of(reported_.begin(), reported_.end(),
                              [id](const auto& r) { return r.first == id; });
    if (listed)
        reportParam(id, normalized);
}

void Plugin::onValuesChanged() {
    if (!controller_)
        return;
    std::vector<std::pair<ParamID, double>> changed;
    for (const auto& [id, last] : reported_) {
        double now = controller_->getParamNormalized(id);
        if (std::fabs(now - last) > 1e-9)
            changed.emplace_back(id, now);
    }
    for (const auto& [id, value] : changed)
        reportParam(id, value);
}

void Plugin::flushOutputParams() {
    ParamID id;
    ParamValue value;
    int32 offset;
    while (fromProcessor_.getNextChange(id, value, offset))
        if (controller_)
            controller_->setParamNormalized(id, value);
}

void Plugin::process(float* left, float* right, int32_t frames) {
    if (!processing_ || frames <= 0)
        return;
    AudioBusBuffers& in = data_.inputs[0];
    if (inChannels_ >= 2) {
        in.channelBuffers32[0] = left;
        in.channelBuffers32[1] = right;
    } else {
        for (int32_t i = 0; i < frames; i++)
            mono_[i] = 0.5f * (left[i] + right[i]);
        in.channelBuffers32[0] = mono_.data();
    }
    AudioBusBuffers& out = data_.outputs[0];
    out.channelBuffers32[0] = outL_.data();
    if (outChannels_ >= 2)
        out.channelBuffers32[1] = outR_.data();
    in.silenceFlags = 0;
    out.silenceFlags = 0;

    toProcessor_.transferChangesTo(inChanges_);
    data_.numSamples = frames;
    tresult result = kResultFalse;
    try {
        result = processor_->process(data_);
    } catch (...) {
        result = kInternalError;
    }
    context_.projectTimeSamples += frames;
    fromProcessor_.transferChangesFrom(outChanges_);
    inChanges_.clearQueue();
    outChanges_.clearQueue();
    if (result != kResultOk)
        return; // audio passes through unprocessed

    std::memcpy(left, outL_.data(), sizeof(float) * frames);
    std::memcpy(right, (outChannels_ >= 2 ? outR_ : outL_).data(), sizeof(float) * frames);
}

// ---- Rack ------------------------------------------------------------------

Rack::~Rack() {
    shutdown();
}

json::Value Rack::load(const json::Value& plugins) {
    json::Value results = json::Value::array();
    if (loaded_) {
        json::Value msg = json::Value::object();
        msg.set("reply", "error");
        msg.set("error", "plugins are already loaded");
        return msg;
    }
    loaded_ = true;
    left_.assign(CFVST_MAX_FRAMES, 0.f);
    right_.assign(CFVST_MAX_FRAMES, 0.f);

    for (const auto& p : plugins.items()) {
        auto cfgId = static_cast<uint64_t>(p["cfg_id"].asNumber());
        std::string error;
        std::unique_ptr<Plugin> plugin;
        if (p["format"].asString() != "vst3") {
            error = "Only VST3 plugins are supported here";
        } else {
            std::string state =
                stateDir_.empty() ? "" : stateDir_ + "/p" + std::to_string(cfgId) + ".vst3state";
            plugin = std::make_unique<Plugin>(cfgId, state);
            bool ok = false;
            try {
                ok = plugin->load(p["path"].asString(), p["label"].asString(), p["name"].asString(),
                                  error);
                if (ok) {
                    plugin->restoreState();
                    plugin->applyParams(p["params"]);
                    ok = plugin->start(error);
                }
            } catch (...) {
                ok = false;
                error = "The plugin failed while loading";
            }
            if (!ok)
                plugin.reset();
        }
        if (!plugin) {
            json::Value r = json::Value::object();
            r.set("cfg_id", cfgId);
            r.set("ok", false);
            r.set("error", error.empty() ? "Could not load the plugin" : error);
            results.push(std::move(r));
            continue;
        }
        plugin->active = p["active"].asBool(true);
        results.push(plugin->describe());
        plugins_.push_back(std::move(plugin));
    }
    ready_.store(true, std::memory_order_release);

    json::Value msg = json::Value::object();
    msg.set("reply", "loaded");
    msg.set("plugins", std::move(results));
    return msg;
}

Plugin* Rack::find(uint64_t cfgId) {
    for (auto& p : plugins_)
        if (p->cfgId() == cfgId)
            return p.get();
    return nullptr;
}

void Rack::saveAll() {
    for (auto& p : plugins_)
        p->saveState();
}

void Rack::shutdown() {
    ready_.store(false, std::memory_order_release);
    // Reverse order: later plugins may have been built against earlier
    // ones' modules (a bundle loaded twice shares its library).
    while (!plugins_.empty())
        plugins_.pop_back();
}

void Rack::idle() {
    for (auto& p : plugins_)
        p->flushOutputParams();
}

void Rack::process(const float* in, float* out, uint32_t frames) {
    frames = std::min(frames, CFVST_MAX_FRAMES);
    if (!ready_.load(std::memory_order_acquire)) {
        std::memcpy(out, in, sizeof(float) * 2 * frames);
        return;
    }
    for (uint32_t i = 0; i < frames; i++) {
        left_[i] = in[2 * i];
        right_[i] = in[2 * i + 1];
    }
    for (auto& p : plugins_)
        if (p->active.load(std::memory_order_relaxed))
            p->process(left_.data(), right_.data(), static_cast<int32_t>(frames));
    for (uint32_t i = 0; i < frames; i++) {
        out[2 * i] = left_[i];
        out[2 * i + 1] = right_[i];
    }
}

// ---- Discovery ---------------------------------------------------------------

int probe(const std::string& path) {
    std::string error;
    auto module = VST3::Hosting::Module::create(path, error);
    if (!module) {
        std::fprintf(stderr, "crossfade-vsthost: %s: %s\n", path.c_str(), error.c_str());
        return 1;
    }
    const auto& factory = module->getFactory();
    factory.setHostContext(hostContext());
    for (const auto& ci : factory.classInfos()) {
        if (ci.category() != kVstAudioEffectClass)
            continue;
        int32 ins = 0;
        int32 outs = 0;
        try {
            if (auto component = factory.createInstance<IComponent>(ci.ID())) {
                if (component->initialize(hostContext()) == kResultOk) {
                    BusInfo info {};
                    if (component->getBusCount(kAudio, kInput) > 0 &&
                        component->getBusInfo(kAudio, kInput, 0, info) == kResultTrue)
                        ins = info.channelCount;
                    if (component->getBusCount(kAudio, kOutput) > 0 &&
                        component->getBusInfo(kAudio, kOutput, 0, info) == kResultTrue)
                        outs = info.channelCount;
                    component->terminate();
                }
            }
        } catch (...) {
            continue;
        }
        json::Value line = json::Value::object();
        line.set("name", ci.name());
        line.set("label", ci.ID().toString());
        line.set("vendor", ci.vendor());
        line.set("category", ci.subCategoriesString());
        line.set("audio_ins", ins);
        line.set("audio_outs", outs);
        reply(line);
    }
    return 0;
}

} // namespace cf
