# Windows VST3 support: handoff notes

Notes for whoever picks up `feat/windows-vst` on a Windows machine. Delete
this file once the checklist below is done and the branch is ready to
merge.

## Where things stand

- #47 (user-defined mixes) is merged, and `main` was merged into this
  branch afterwards (`4a779cb`). That merge brought in the Linux rack's
  live edits and latency reports, effects bypass, and per-channel input
  conditioning, lip-sync delay and meter taps. On Windows:
  - The shared protocol in `rack.rs` now covers all of it.
  - The Windows host sends no `caps`, so it takes no live edits and is
    replaced on any rack change. It sends no latency reports either, so
    the dialog shows no latency.
  - Conditioning runs after the plugins, as on Linux.
- The design, the protocol and the file map are in `vsthost/README.md` and
  in the `vsthost/` and `audio/wasapi/fxhost.rs` entries of `CLAUDE.md`.
  Read those first.
- Written on Linux. Verified so far:
  - The host's portable core: `make -C vsthost test` against LSP's VST3
    bundle on Linux passes (loading, processing, parameters, bypass,
    state save/restore, killed host).
  - The Windows Rust code type-checks and passes clippy from Linux
    (`x86_64-pc-windows-gnu`, nothing linked or run).
- On Windows (VS 2022 Build Tools, Windows SDK 10.0.26100), verified
  without the UI. The test account ran everything elevated, which blocks
  UI automation.
  - The host, the app and the installer build. The host needed two fixes:
    `_CRT_SECURE_NO_WARNINGS` (for `_wfopen`) and the SDK's
    `commoniids.cpp` (the editor's `IPlugFrame` and
    `IPlugViewContentScaleSupport` IIDs).
  - `test_host.cpp` ported to Win32 (`CreateProcess`, pipes) passes
    against the SDK's AGain sample: loading, block sizes, a 10 µs median
    round trip, parameters, bypass, state save/restore, config values over
    the state and a killed host.
  - In the app, measured by playing a tone into "Crossfade: System" and
    recording the Stream Mix mic:
    - AGain at 0.25 lowers the channel by 12.0 dB.
    - Disabling the plugin brings back the dry level.
    - No silent gaps in 15 s with two channels' hosts running under load.
    - After the merge with `main`: −6 dB input gain gives −6.0 dB, with
      AGain at 0.25 on top −18.1 dB, and bypass brings back −6.0 dB with
      no host running.
  - See the ticked items in the checklist below.
- **Not yet checked on Windows:** everything in the UI: the effects
  dialog, the plugin editor window (`editor_win.cpp` compiles but has
  never been opened), presets and reordering. Also the channel settings'
  "Bypass Effects" switch and the "Input" meter tap with a plugin running.
  Also not checked: quit from the tray, and installing over a running app.

## Setup

Requirements: Rust, git, the gvsbuild GTK4 bundle in `C:\gtk`, Visual
Studio 2022 (or Build Tools) with the C++ workload. Also the WDK and Inno
Setup 6 for the driver and the installer.

```powershell
.\vsthost\build.ps1                # fetches the pinned VST3 SDK, builds the host
$env:PKG_CONFIG_PATH = 'C:\gtk\lib\pkgconfig'
$env:Path = "C:\gtk\bin;$env:Path"
$env:LIB = "C:\gtk\lib;$env:LIB"
cargo clippy -- -D warnings
cargo build
$env:CROSSFADE_VSTHOST = "$PWD\vsthost\build\x64\Release\crossfade-vsthost.exe"
.\target\debug\gleem-crossfade.exe
```

Without the Crossfade driver installed, set `CROSSFADE_ALLOW_NO_DRIVER=1`.
Only the Monitor mix works then, which is enough to hear and meter
effects.

## Where to look when something goes wrong

On Windows, glib's `user_config_dir()` and `user_data_dir()` resolve to
`%LOCALAPPDATA%`. `user_cache_dir()` and `user_runtime_dir()` resolve to
the Internet cache folder, `%LOCALAPPDATA%\Microsoft\Windows\INetCache`.

| What | Where |
|---|---|
| Host stderr, per channel | `%LOCALAPPDATA%\Microsoft\Windows\INetCache\gleem-crossfade-vst-ch<id>.log` |
| Saved plugin state | `%LOCALAPPDATA%\gleem-crossfade\vst-state\ch<id>\p<plugin>.vst3state` |
| Discovery cache | `%LOCALAPPDATA%\Microsoft\Windows\INetCache\gleem-crossfade\vst-scan-v2.json` (delete it to re-probe) |
| Config | `%LOCALAPPDATA%\gleem-crossfade\config.json` (`vst_plugins` per channel) |
| App messages | the console of a debug build (`gleem-crossfade: …` lines) |

You can also run the host by hand:

- `crossfade-vsthost.exe --probe "C:\Program Files\Common Files\VST3\X.vst3"`
  prints one JSON line per effect.
- `gleem-crossfade.exe --list-vst` prints what the picker will offer.
  The debug build prints it. The release build is a GUI-subsystem exe
  with no console, so it prints nothing.
- `--shm` mode needs the engine's mapping. To test it without the app,
  port `vsthost/test/test_host.cpp` to Windows: swap fork/pipes for
  `CreateProcess`; `Transport::create` already has a Windows version.
  A straight port passed; the plugin and parameter names need to be
  arguments (AGain: `"AGain VST3"`, `"ADelay"`, parameter `"Gain"`).
- No VST3 effect at hand? Build the SDK's samples:
  `git clone --recurse-submodules --branch v3.8.1_build_84
  https://github.com/steinbergmedia/vst3sdk`, configure with CMake
  (`-DSMTG_CREATE_PLUGIN_LINK=OFF`), build the `again` and `adelay`
  targets and point `%VST3_PATH%` at `build\VST3\Release`. AGain has a
  VSTGUI editor.

## Compile issues to expect

- Our sources build at `/W4 /WX`; the SDK is an `/external:I` include with
  its warnings off. If SDK headers still warn, check the vcxproj's
  `ExternalWarningLevel` before adding pragmas. Likely `/W4` hits in our
  own code are conversions (C4244/C4267) and unreferenced parameters
  (C4100).
- `editor_win.cpp` uses `GetDpiForWindow`, `AdjustWindowRectExForDpi` and
  `SetProcessDpiAwarenessContext` (Windows 10 1607 or later). They need
  `_WIN32_WINNT >= 0x0A00`, which the 10.0.26100 SDK uses by default.
- `textconv.h` assumes `Steinberg::char16` is `char16_t` on MSVC.
- The SDK's `stringconvert.cpp` uses `<codecvt>`, deprecated in C++17.
  `_SILENCE_ALL_CXX17_DEPRECATION_WARNINGS` is defined for that.

## Test checklist

Use any free VST3 effect, for example TDR Nova or Valhalla Supermassive.
VST2-only plugins (ReaPlugs, the RNNoise `.dll`) are not listed on
Windows by design.

- [x] `vsthost\build.ps1` and `cargo clippy -- -D warnings` are clean.
- [ ] Discovery: the picker (and `--list-vst`) lists the installed VST3
      effects, not instruments. A second scan comes from the cache.
- [ ] Add a plugin to a mic or app channel:
  - [ ] the dialog goes from "Loading…" to parameter rows
  - [ ] the audio changes and the channel meter shows the processed
        signal
- [ ] No crackles at idle with one or two plugins. The engine waits at
      most `FX_DEADLINE` (3 ms) per tick for all hosts; a miss is a
      silent 5 ms block. If heavy plugins (big reverbs, neural noise
      suppression) cause misses, tune `FX_DEADLINE` in `engine.rs`.
- [ ] Parameter sliders are audible and survive a restart (config
      values).
- [ ] The editor window button:
  - [ ] the window opens in front and is sized to the plugin
  - [ ] it is resizable when the plugin is
  - [ ] it stays sharp at 150% scaling and when moved between monitors
        with different DPI
  - [ ] edits made in it move the dialog's sliders
  - [ ] closing it writes the `.vst3state` file
- [ ] A preset loaded inside a plugin's editor is reported back:
      sliders update and the config is saved.
- [ ] Restart the app: plugin state (including non-parameter state) is
      restored.
- [ ] Reorder, disable and remove plugins: the host restarts with the
      new set. Old state is saved before the new host loads it
      (`FxHosts::stop` waits up to 2 s).
- [ ] Kill `crossfade-vsthost.exe` in Task Manager: the channel plays
      dry, then the host comes back. Kill it twice within 5 s of
      starting: the dialog shows "keeps crashing" and the channel stays
      dry until the plugin set changes.
- [ ] Channel settings with a plugin running: "Bypass Effects" stops the
      host and the channel plays dry; the "Input" meter tap shows the
      signal before the plugin, the default tap after it and after the
      input gain.
- [x] Kill `gleem-crossfade.exe`: no orphaned hosts remain (job
      object).
- [ ] Quit from the tray, and run the installer over a running app
      (`--quit`): the hosts exit and state is saved.
- [ ] Installer (`packaging\windows\build-installer.ps1`):
      `bin\crossfade-vsthost.exe` and `THIRD-PARTY-NOTICES.txt` are
      installed, and the installed app finds the host without
      `CROSSFADE_VSTHOST`.
- [x] Two channels with plugins at once: the hosts run in parallel and
      there are no misses.

## Design decisions to keep (or consciously change)

- One host process per channel, like Linux; a crash only costs that
  channel.
- The engine hands a channel to its host only after the host says
  `ready`. Until then, and while plugins load, the channel plays dry.
- Input conditioning (mapping, gain, balance, polarity) comes after the
  plugins, matching Linux, where the VST rack feeds the filter chain that
  starts with it. The "Input" meter tap reads the block before the
  plugins.
- A missed block is silence, not the dry signal: a noise gate or
  suppressor that briefly lets everything through is worse than a
  dropout.
- Parameters are addressed by VST3 `ParamID` and carry plain values.
- State is restored after `setupProcessing`: LSP's compressor divided by
  a zero sample rate otherwise. Config parameter values are applied on
  top of it.
- The editor runs per-monitor DPI v2 with `IPlugViewContentScaleSupport`.
  If non-scaling plugins look tiny on HiDPI screens, system-aware DPI is
  the fallback to consider.
- VST3 only and x64 only. VST2 would need a clean-room header, because
  Steinberg no longer licenses the VST2 SDK.
