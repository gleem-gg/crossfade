// One channel's chain of VST3 plugins: loading, parameters, state and the
// real-time processing of each block. Portable; the editor windows live in
// editor_win.cpp.
#pragma once

#include <atomic>
#include <cstdint>
#include <memory>
#include <string>
#include <vector>

#include "json.h"
#include "pluginterfaces/vst/ivstaudioprocessor.h"
#include "pluginterfaces/vst/ivstcomponent.h"
#include "pluginterfaces/vst/ivsteditcontroller.h"
#include "pluginterfaces/vst/ivstmessage.h"
#include "pluginterfaces/vst/ivstprocesscontext.h"
#include "public.sdk/source/vst/hosting/module.h"
#include "public.sdk/source/vst/hosting/parameterchanges.h"
#include "public.sdk/source/vst/hosting/processdata.h"

namespace cf {

using Steinberg::IPtr;
using Steinberg::Vst::ParamID;

/// Write one protocol line to stdout (any thread).
void reply(const json::Value& msg);

/// The IHostApplication every plugin is initialized with.
Steinberg::FUnknown* hostContext();

struct ParamDesc {
    ParamID id;
    std::string name;
    double min;
    double max;
    bool toggled;
    bool integer;
};

class ComponentHandler;
struct Editor;

class Plugin {
public:
    Plugin(uint64_t cfgId, std::string stateFile);
    ~Plugin();
    Plugin(const Plugin&) = delete;
    Plugin& operator=(const Plugin&) = delete;

    /// Load class `classId` (a UID string; empty = the first effect class,
    /// or the one called `name`) from the module at `path`.
    bool load(const std::string& path, const std::string& classId, const std::string& name,
              std::string& error);

    /// Restore the saved state file, if any. After `load`, before `start`.
    void restoreState();
    /// Write the full component + controller state to the state file.
    void saveState();
    /// Activate the plugin and start processing.
    bool start(std::string& error);
    /// Stop processing and release the plugin. The audio thread must no
    /// longer call `process`.
    void shutdown();

    /// The protocol's description of a loaded plugin (with its parameters).
    json::Value describe();
    /// Set a parameter by plain value (main thread).
    void setParam(ParamID id, double plain);
    /// Apply the config's {"<id>": plain} map (main thread).
    void applyParams(const json::Value& params);

    /// Called by the plugin's controller (main thread): an edit made in its
    /// own editor. Forwarded to the processor and reported to Crossfade.
    void onEdit(ParamID id, double normalized);
    /// The controller says many values changed (a preset was loaded):
    /// report every parameter that moved.
    void onValuesChanged();
    /// Forward parameter output of the processor (meters, gain reduction)
    /// to the controller (main thread, periodically).
    void flushOutputParams();

    /// Process `frames` of stereo audio in place (audio thread).
    void process(float* left, float* right, int32_t frames);

    uint64_t cfgId() const { return cfgId_; }
    const std::string& name() const { return name_; }
    Steinberg::Vst::IEditController* controller() const { return controller_.get(); }
    bool hasEditor() const { return hasEditor_; }

    std::atomic<bool> active{true};
    /// The open native editor, if any (editor_win.cpp).
    Editor* editor = nullptr;

private:
    bool setupBuses(std::string& error);
    void reportParam(ParamID id, double normalized);

    uint64_t cfgId_;
    std::string stateFile_;
    std::string name_;
    VST3::Hosting::Module::Ptr module_;
    IPtr<Steinberg::Vst::IComponent> component_;
    IPtr<Steinberg::Vst::IAudioProcessor> processor_;
    IPtr<Steinberg::Vst::IEditController> controller_;
    IPtr<Steinberg::Vst::IConnectionPoint> componentCP_;
    IPtr<Steinberg::Vst::IConnectionPoint> controllerCP_;
    IPtr<ComponentHandler> handler_;
    bool separateController_ = false;
    bool initialized_ = false;
    bool controllerInitialized_ = false;
    bool active_ = false;
    bool processing_ = false;
    bool hasEditor_ = false;

    int32_t inChannels_ = 0;
    int32_t outChannels_ = 0;
    Steinberg::Vst::HostProcessData data_;
    Steinberg::Vst::ProcessContext context_ {};
    Steinberg::Vst::ParameterChanges inChanges_;
    Steinberg::Vst::ParameterChanges outChanges_;
    /// Main thread → audio thread.
    Steinberg::Vst::ParameterChangeTransfer toProcessor_;
    /// Audio thread → main thread.
    Steinberg::Vst::ParameterChangeTransfer fromProcessor_;
    std::vector<float> mono_, outL_, outR_, silence_, sink_;
    std::vector<ParamDesc> params_;
    /// Last value reported per parameter (normalized), to report only
    /// changes after a preset load.
    std::vector<std::pair<ParamID, double>> reported_;
};

class Rack {
public:
    explicit Rack(std::string stateDir) : stateDir_(std::move(stateDir)) {}
    ~Rack();

    /// Handle the `load` command; returns the `loaded` reply.
    json::Value load(const json::Value& plugins);
    Plugin* find(uint64_t cfgId);
    void saveAll();
    /// Release every plugin. The audio thread must be stopped.
    void shutdown();
    /// Periodic main-thread work.
    void idle();

    /// Process one interleaved stereo block (audio thread). Before `load`
    /// finished, audio passes through untouched.
    void process(const float* in, float* out, uint32_t frames);

    const std::vector<std::unique_ptr<Plugin>>& plugins() const { return plugins_; }

private:
    std::string stateDir_;
    std::vector<std::unique_ptr<Plugin>> plugins_;
    std::atomic<bool> ready_{false};
    bool loaded_ = false;
    std::vector<float> left_, right_;
};

/// `--probe <path>`: print one JSON line per effect class in the module.
int probe(const std::string& path);

} // namespace cf
