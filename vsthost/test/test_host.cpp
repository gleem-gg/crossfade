// End-to-end test of crossfade-vsthost on Linux: plays the engine's part
// (shared memory, request/done semaphores, the JSON protocol) against a
// real VST3 bundle.
//
//   test-host <crossfade-vsthost> <bundle.vst3> [stereo class] [mono class]
//
// Defaults fit LSP's bundle (lsp-plugins.vst3).
#include <algorithm>
#include <chrono>
#include <cmath>
#include <csignal>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>
#include <vector>

#include "../src/json.h"
#include "../src/transport.h"

namespace {

int failures = 0;

void check(bool ok, const std::string& what) {
    std::printf("%s %s\n", ok ? "ok  " : "FAIL", what.c_str());
    if (!ok)
        failures++;
}

struct Host {
    pid_t pid = -1;
    FILE* in = nullptr;  // our end of its stdin
    FILE* out = nullptr; // our end of its stdout

    bool spawn(const std::string& exe, const std::string& shm, const std::string& state) {
        int toChild[2], fromChild[2];
        if (pipe(toChild) || pipe(fromChild))
            return false;
        pid = fork();
        if (pid == 0) {
            dup2(toChild[0], 0);
            dup2(fromChild[1], 1);
            close(toChild[1]);
            close(fromChild[0]);
            execl(exe.c_str(), exe.c_str(), "--shm", shm.c_str(), "--state", state.c_str(),
                  static_cast<char*>(nullptr));
            _exit(127);
        }
        close(toChild[0]);
        close(fromChild[1]);
        in = fdopen(toChild[1], "w");
        out = fdopen(fromChild[0], "r");
        return pid > 0;
    }

    void send(const json::Value& msg) {
        std::string line = msg.dump() + "\n";
        std::fputs(line.c_str(), in);
        std::fflush(in);
    }

    /// Next reply line of the given kind (others are skipped).
    bool expect(const std::string& kind, json::Value& msg) {
        char buf[1 << 20];
        while (std::fgets(buf, sizeof buf, out)) {
            if (!json::Value::parse(std::string(buf, std::strcspn(buf, "\n")), msg))
                continue;
            if (msg["reply"].asString() == kind)
                return true;
        }
        return false;
    }

    int quit() {
        send([] {
            json::Value m = json::Value::object();
            m.set("cmd", "quit");
            return m;
        }());
        int status = 0;
        waitpid(pid, &status, 0);
        std::fclose(in);
        std::fclose(out);
        return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
    }
};

json::Value pluginEntry(uint64_t cfgId, const std::string& path, const std::string& name,
                        json::Value params = json::Value::object()) {
    json::Value p = json::Value::object();
    p.set("cfg_id", cfgId);
    p.set("path", path);
    p.set("format", "vst3");
    p.set("label", "");
    p.set("name", name);
    p.set("active", true);
    p.set("params", std::move(params));
    return p;
}

json::Value loadCommand(std::vector<json::Value> plugins) {
    json::Value list = json::Value::array();
    for (auto& p : plugins)
        list.push(std::move(p));
    json::Value msg = json::Value::object();
    msg.set("cmd", "load");
    msg.set("plugins", std::move(list));
    return msg;
}

/// Run `blocks` requests of `frames` frames of a 440 Hz sine; returns the
/// output RMS and records per-block round-trip times.
double runAudio(Transport& t, int blocks, uint32_t frames, double amplitude,
                std::vector<double>* micros = nullptr, int* misses = nullptr) {
    CfVstShm* shm = t.shm();
    static uint64_t phase = 0;
    double sum = 0;
    uint64_t count = 0;
    for (int b = 0; b < blocks; b++) {
        for (uint32_t i = 0; i < frames; i++, phase++) {
            float v = static_cast<float>(amplitude * std::sin(2 * M_PI * 440.0 * phase / 48000.0));
            shm->input[2 * i] = v;
            shm->input[2 * i + 1] = v;
        }
        shm->frames = frames;
        uint32_t seq = atomicField(shm->request_seq).load() + 1;
        auto start = std::chrono::steady_clock::now();
        atomicField(shm->request_seq).store(seq, std::memory_order_release);
        t.signalRequest();
        bool done = false;
        while (t.waitDone(1000)) {
            if (atomicField(shm->done_seq).load(std::memory_order_acquire) == seq) {
                done = true;
                break;
            }
        }
        auto us = std::chrono::duration<double, std::micro>(std::chrono::steady_clock::now() - start)
                      .count();
        if (!done) {
            if (misses)
                (*misses)++;
            continue;
        }
        if (micros)
            micros->push_back(us);
        // Skip the first blocks: filters and envelopes settle.
        if (b >= blocks / 2)
            for (uint32_t i = 0; i < 2 * frames; i++) {
                double v = shm->output[i];
                sum += v * v;
                count++;
            }
    }
    return count ? std::sqrt(sum / count) : 0;
}

const json::Value* findParam(const json::Value& plugin, const std::string& needle) {
    for (const auto& p : plugin["params"].items())
        if (p["name"].asString().find(needle) != std::string::npos)
            return &p;
    return nullptr;
}

} // namespace

int main(int argc, char** argv) {
    if (argc < 3) {
        std::fprintf(stderr, "usage: %s <crossfade-vsthost> <bundle.vst3> [stereo] [mono]\n",
                     argv[0]);
        return 2;
    }
    std::signal(SIGPIPE, SIG_IGN);
    std::setvbuf(stdout, nullptr, _IOLBF, 0);
    std::string exe = argv[1];
    std::string bundle = argv[2];
    std::string stereo = argc > 3 ? argv[3] : "Compressor Stereo";
    std::string mono = argc > 4 ? argv[4] : "Gate Mono";

    std::string shmName = "/cf-vsthost-test-" + std::to_string(getpid());
    char stateTemplate[] = "/tmp/cf-vsthost-state-XXXXXX";
    std::string stateDir = mkdtemp(stateTemplate);

    Transport t;
    std::string error;
    check(t.create(shmName, error), "create the audio block " + error);

    // ---- Passthrough before load, then load ----------------------------------
    Host host;
    check(host.spawn(exe, shmName, stateDir), "spawn the host");
    json::Value msg;
    check(host.expect("ready", msg), "host reports ready");
    double dry = runAudio(t, 20, 240, 0.5);
    check(std::fabs(dry - 0.5 / std::sqrt(2.0)) < 0.01, "audio passes through before load (rms " +
                                                             std::to_string(dry) + ")");

    host.send(loadCommand({pluginEntry(1, bundle, stereo), pluginEntry(2, bundle, mono),
                           pluginEntry(3, "/nonexistent/x.vst3", "Nothing")}));
    check(host.expect("loaded", msg), "load reply");
    const auto& plugins = msg["plugins"].items();
    check(plugins.size() == 3, "three results");
    json::Value first = plugins.size() > 0 ? plugins[0] : json::Value();
    check(first["ok"].asBool(), stereo + " loaded: " + first["error"].asString());
    check(plugins.size() > 1 && plugins[1]["ok"].asBool(),
          mono + " loaded: " + (plugins.size() > 1 ? plugins[1]["error"].asString() : ""));
    check(plugins.size() > 2 && !plugins[2]["ok"].asBool() && !plugins[2]["error"].asString().empty(),
          "missing file fails with: " + (plugins.size() > 2 ? plugins[2]["error"].asString() : ""));
    std::printf("     %s: %zu parameters\n", first["name"].asString().c_str(),
                first["params"].items().size());

    // ---- Processing and timing --------------------------------------------------
    std::vector<double> micros;
    int misses = 0;
    double wet = runAudio(t, 400, 240, 0.5, &micros, &misses);
    check(misses == 0, "every block answered (" + std::to_string(misses) + " missed)");
    check(wet > 0.01 && std::isfinite(wet), "processed audio is sane (rms " + std::to_string(wet) + ")");
    std::sort(micros.begin(), micros.end());
    if (!micros.empty())
        std::printf("     round trip per 5 ms block: median %.0f us, p99 %.0f us, max %.0f us\n",
                    micros[micros.size() / 2], micros[micros.size() * 99 / 100], micros.back());
    for (uint32_t frames : {1u, 17u, 480u, 4800u, 4801u}) {
        int m = 0;
        double r = runAudio(t, 6, frames, 0.5, nullptr, &m);
        check(m == 0 && std::isfinite(r), "block of " + std::to_string(frames) + " frames");
    }

    // ---- A parameter change is audible, and persists -------------------------
    const json::Value* gain = findParam(first, "Output gain");
    check(gain != nullptr, "stereo plugin has an \"Output gain\" parameter");
    uint32_t gainId = 0;
    double gainMin = 0;
    if (gain) {
        gainId = static_cast<uint32_t>((*gain)["index"].asNumber());
        gainMin = (*gain)["min"].asNumber();
        std::printf("     Output gain: id %u, range %g..%g, value %g\n", gainId, gainMin,
                    (*gain)["max"].asNumber(), (*gain)["value"].asNumber());
        json::Value set = json::Value::object();
        set.set("cmd", "set");
        set.set("cfg_id", 1);
        set.set("param", gainId);
        set.set("value", gainMin);
        host.send(set);
        usleep(100000);
        double quiet = runAudio(t, 200, 240, 0.5);
        check(quiet < wet * 0.1, "output gain at minimum silences it (rms " + std::to_string(quiet) + ")");
    }

    // A disabled plugin is skipped.
    json::Value off = json::Value::object();
    off.set("cmd", "active");
    off.set("cfg_id", 1);
    off.set("on", false);
    host.send(off);
    usleep(100000);
    double bypassed = runAudio(t, 200, 240, 0.5);
    check(bypassed > wet * 0.5, "inactive plugin is bypassed (rms " + std::to_string(bypassed) + ")");

    check(host.quit() == 0, "host quits cleanly");
    struct stat st {};
    bool written = stat((stateDir + "/p1.vst3state").c_str(), &st) == 0;
    check(written && st.st_size > 12,
          "state file written (" + std::to_string(st.st_size) + " bytes)");

    // ---- State is restored on the next load ---------------------------------------
    Host again;
    check(again.spawn(exe, shmName, stateDir), "respawn the host");
    check(again.expect("ready", msg), "ready again");
    again.send(loadCommand({pluginEntry(1, bundle, stereo)}));
    check(again.expect("loaded", msg), "reloaded");
    if (gain && !msg["plugins"].items().empty()) {
        const json::Value* restored = findParam(msg["plugins"].items()[0], "Output gain");
        double v = restored ? (*restored)["value"].asNumber() : -1;
        check(restored && std::fabs(v - gainMin) < 1e-6,
              "output gain restored from state (" + std::to_string(v) + ")");
    }
    // Config values win over the state file.
    check(again.quit() == 0, "quits again");

    if (gain) {
        Host third;
        third.spawn(exe, shmName, stateDir);
        third.expect("ready", msg);
        json::Value params = json::Value::object();
        params.set(std::to_string(gainId), (*gain)["value"].asNumber());
        third.send(loadCommand({pluginEntry(1, bundle, stereo, params)}));
        check(third.expect("loaded", msg), "loaded with config values");
        const json::Value* p =
            msg["plugins"].items().empty() ? nullptr : findParam(msg["plugins"].items()[0], "Output gain");
        check(p && std::fabs((*p)["value"].asNumber() - (*gain)["value"].asNumber()) < 1e-6,
              "config value applied over the state");
        double loud = runAudio(t, 200, 240, 0.5);
        check(loud > wet * 0.5, "and is audible (rms " + std::to_string(loud) + ")");

        // A host that dies leaves the engine waiting: requests time out.
        kill(third.pid, SIGKILL);
        waitpid(third.pid, nullptr, 0);
        int m = 0;
        runAudio(t, 1, 240, 0.5, nullptr, &m);
        check(m == 1, "a dead host's block times out");
    }

    std::string cleanup = "rm -rf '" + stateDir + "'";
    if (std::system(cleanup.c_str()) != 0)
        std::fprintf(stderr, "could not remove %s\n", stateDir.c_str());
    std::printf("%s\n", failures ? "FAILED" : "all passed");
    return failures ? 1 : 0;
}
