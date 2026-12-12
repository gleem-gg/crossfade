// crossfade-vsthost: hosts one Crossfade channel's VST3 plugins in a
// process of their own, so a crashing plugin takes down only this process
// (Crossfade then plays the channel dry), never the mixer.
//
//   crossfade-vsthost --shm <name> [--state <dir>]
//   crossfade-vsthost --probe <plugin.vst3>
//
// Audio arrives through the shared-memory block of cfvst.h. Control is a
// JSON-lines protocol on stdin/stdout, the same one Crossfade speaks with
// its Carla-based helper on Linux (data/vsthost.py):
//
//   stdin  <- {"cmd": "load", "plugins": [{"cfg_id", "path", "format",
//              "label", "name", "active", "params": {"<id>": value}}, ...]}
//   stdin  <- {"cmd": "set", "cfg_id": N, "param": ID, "value": V}
//   stdin  <- {"cmd": "active", "cfg_id": N, "on": true}
//   stdin  <- {"cmd": "show_ui", "cfg_id": N, "on": true}
//   stdin  <- {"cmd": "save"}
//   stdin  <- {"cmd": "quit"}          (or end of input)
//
//   {"reply": "ready"}
//   {"reply": "loaded", "plugins": [{"cfg_id", "ok", "name", "has_ui",
//     "error", "params": [{"index", "name", "min", "max", "def", "value",
//     "toggled", "integer"}]}]}
//   {"reply": "param", "cfg_id": N, "param": ID, "value": V}
//   {"reply": "ui", "cfg_id": N, "visible": false}
//   {"reply": "error", "error": "..."}
//
// Parameters are addressed by VST3 parameter id ("index" in the protocol)
// and carry plain values. Each plugin's full state is kept in
// <state dir>/p<cfg_id>.vst3state, written on quit and when its editor
// closes, and restored before the config's parameter values on load.
#include <atomic>
#include <cstdio>
#include <cstring>
#include <string>
#include <memory>
#include <thread>
#include <vector>

#if defined(__x86_64__) || defined(_M_X64) || defined(__i386__) || defined(_M_IX86)
#include <xmmintrin.h>
#define CF_HAVE_SSE 1
#endif

#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <fcntl.h>
#include <io.h>
#include <iostream>
#include <ole2.h>
#include <windows.h>
#include <avrt.h>
#else
#include <poll.h>
#include <unistd.h>
#endif

#include "editor.h"
#include "json.h"
#include "rack.h"
#include "textconv.h"
#include "transport.h"

namespace {

using cf::reply;

json::Value message(const char* kind) {
    json::Value msg = json::Value::object();
    msg.set("reply", kind);
    return msg;
}

/// Run one protocol line; returns false on "quit".
bool handle(cf::Rack& rack, const std::string& line) {
    json::Value msg;
    if (!json::Value::parse(line, msg) || !msg.isObject()) {
        json::Value err = message("error");
        err.set("error", "malformed command");
        reply(err);
        return true;
    }
    const std::string& cmd = msg["cmd"].asString();
    auto plugin = [&]() { return rack.find(static_cast<uint64_t>(msg["cfg_id"].asNumber(-1))); };
    if (cmd == "load") {
        reply(rack.load(msg["plugins"]));
    } else if (cmd == "set") {
        if (cf::Plugin* p = plugin())
            p->setParam(static_cast<cf::ParamID>(msg["param"].asNumber()), msg["value"].asNumber());
    } else if (cmd == "active") {
        if (cf::Plugin* p = plugin())
            p->active = msg["on"].asBool(true);
    } else if (cmd == "show_ui") {
        if (cf::Plugin* p = plugin())
            cf::showEditor(*p, msg["on"].asBool(true));
    } else if (cmd == "save") {
        rack.saveAll();
    } else if (cmd == "quit") {
        return false;
    }
    return true;
}

/// The real-time thread: one block per engine request.
void audioLoop(Transport& transport, cf::Rack& rack, const std::atomic<bool>& quit) {
#ifdef _WIN32
    DWORD task = 0;
    AvSetMmThreadCharacteristicsW(L"Pro Audio", &task);
#endif
#ifdef CF_HAVE_SSE
    // Flush denormals to zero: decaying filter tails must not cost CPU.
    _mm_setcsr(_mm_getcsr() | 0x8040);
#endif
    CfVstShm* shm = transport.shm();
    uint32_t last = atomicField(shm->done_seq).load(std::memory_order_acquire);
    while (!quit.load(std::memory_order_relaxed)) {
        if (!transport.waitRequest(100))
            continue;
        uint32_t seq = atomicField(shm->request_seq).load(std::memory_order_acquire);
        if (seq == last)
            continue;
        uint32_t frames = shm->frames < CFVST_MAX_FRAMES ? shm->frames : CFVST_MAX_FRAMES;
        rack.process(shm->input, shm->output, frames);
        last = seq;
        atomicField(shm->done_seq).store(seq, std::memory_order_release);
        transport.signalDone();
    }
}

#ifdef _WIN32

constexpr UINT WM_APP_LINE = WM_APP + 1;
constexpr UINT WM_APP_EOF = WM_APP + 2;
constexpr UINT_PTR IDLE_TIMER = 1;

struct Loop {
    cf::Rack* rack;
    bool running = true;
};

LRESULT CALLBACK messageProc(HWND hwnd, UINT msg, WPARAM wParam, LPARAM lParam) {
    auto* loop = reinterpret_cast<Loop*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
    switch (msg) {
    case WM_APP_LINE: {
        std::unique_ptr<std::string> line(reinterpret_cast<std::string*>(lParam));
        if (loop && loop->running && !handle(*loop->rack, *line)) {
            loop->running = false;
            PostQuitMessage(0);
        }
        return 0;
    }
    case WM_APP_EOF:
        if (loop && loop->running) {
            loop->running = false;
            PostQuitMessage(0);
        }
        return 0;
    case WM_TIMER:
        if (loop && wParam == IDLE_TIMER)
            loop->rack->idle();
        return 0;
    default:
        return DefWindowProcW(hwnd, msg, wParam, lParam);
    }
}

/// Commands arrive through a message-only window, which (unlike thread
/// messages) keeps receiving them while a plugin window is being moved or
/// resized in a modal loop.
void runCommands(cf::Rack& rack) {
    Loop loop {&rack};
    WNDCLASSEXW wc {};
    wc.cbSize = sizeof wc;
    wc.lpfnWndProc = messageProc;
    wc.hInstance = GetModuleHandleW(nullptr);
    wc.lpszClassName = L"CrossfadeVstHostCommands";
    RegisterClassExW(&wc);
    HWND hwnd = CreateWindowExW(0, wc.lpszClassName, L"", 0, 0, 0, 0, 0, HWND_MESSAGE, nullptr,
                                wc.hInstance, nullptr);
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(&loop));
    SetTimer(hwnd, IDLE_TIMER, 33, nullptr);

    // Blocking reads on a thread of their own; it is simply abandoned on
    // exit.
    std::thread([hwnd] {
        std::string line;
        while (std::getline(std::cin, line)) {
            if (!line.empty() && line.back() == '\r')
                line.pop_back();
            if (line.empty())
                continue;
            PostMessageW(hwnd, WM_APP_LINE, 0, reinterpret_cast<LPARAM>(new std::string(line)));
        }
        PostMessageW(hwnd, WM_APP_EOF, 0, 0);
    }).detach();

    MSG msg;
    while (GetMessageW(&msg, nullptr, 0, 0) > 0) {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    KillTimer(hwnd, IDLE_TIMER);
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
    DestroyWindow(hwnd);
}

#else

void runCommands(cf::Rack& rack) {
    std::string buffer;
    char chunk[65536];
    for (;;) {
        pollfd fds {0, POLLIN, 0};
        int ready = poll(&fds, 1, 33);
        rack.idle();
        if (ready <= 0)
            continue;
        ssize_t n = read(0, chunk, sizeof chunk);
        if (n <= 0)
            return; // Crossfade went away
        buffer.append(chunk, static_cast<size_t>(n));
        size_t pos;
        while ((pos = buffer.find('\n')) != std::string::npos) {
            std::string line = buffer.substr(0, pos);
            buffer.erase(0, pos + 1);
            if (!line.empty() && line.back() == '\r')
                line.pop_back();
            if (line.empty())
                continue;
            if (!handle(rack, line))
                return;
        }
    }
}

#endif

int run(int argc, const std::vector<std::string>& args) {
    std::string shmName, stateDir, probePath;
    for (int i = 1; i + 1 < argc; i += 2) {
        if (args[i] == "--shm")
            shmName = args[i + 1];
        else if (args[i] == "--state")
            stateDir = args[i + 1];
        else if (args[i] == "--probe")
            probePath = args[i + 1];
    }
    if (!probePath.empty())
        return cf::probe(probePath);
    if (shmName.empty()) {
        std::fprintf(stderr,
                     "usage: crossfade-vsthost --shm <name> [--state <dir>]\n"
                     "       crossfade-vsthost --probe <plugin.vst3>\n");
        return 2;
    }

    Transport transport;
    std::string error;
    if (!transport.open(shmName, error)) {
        json::Value msg = message("fatal");
        msg.set("error", error);
        reply(msg);
        return 1;
    }
    cf::Rack rack(stateDir);
    std::atomic<bool> quit {false};
    std::thread audio(audioLoop, std::ref(transport), std::ref(rack), std::cref(quit));
    reply(message("ready"));

    runCommands(rack);

    quit = true;
    audio.join();
    // Editors close and state is saved while every plugin is still alive.
    for (const auto& p : rack.plugins())
        cf::closeEditor(*p);
    rack.saveAll();
    rack.shutdown();
    return 0;
}

} // namespace

#ifdef _WIN32
int wmain(int argc, wchar_t** argv) {
    // No "missing DLL" or crash dialogs from plugins: they would block
    // this headless process.
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    _setmode(_fileno(stdout), _O_BINARY);
    // Plugin editors may use OLE (drag and drop, clipboard).
    OleInitialize(nullptr);
    std::vector<std::string> args;
    for (int i = 0; i < argc; i++)
        args.push_back(narrow(std::wstring(argv[i])));
    int code = run(argc, args);
    OleUninitialize();
    return code;
}
#else
int main(int argc, char** argv) {
    std::vector<std::string> args(argv, argv + argc);
    return run(argc, args);
}
#endif
