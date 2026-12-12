# crossfade-vsthost

The VST3 plugin host Crossfade uses on Windows: one process per mixer
channel with enabled plugins, so a crashing plugin takes down only its own
process (the channel then plays dry and the host is restarted), never the
mixer or the virtual microphones.

- **Control**: JSON lines on stdin/stdout, the same protocol as the Linux
  Carla helper (`data/vsthost.py`); see the top of `src/main.cpp`.
- **Audio**: a shared-memory block and two events per host, created by the
  engine (`src/audio/wasapi/fxhost.rs`); the layout is `include/cfvst.h`.
  Each 5 ms engine tick is one request.
- **State**: each plugin's component and controller state is saved to
  `<config>\gleem-crossfade\vst-state\ch<channel>\p<plugin>.vst3state` on
  quit and when its editor window closes.
- **Discovery**: `crossfade-vsthost --probe <bundle.vst3>` prints one JSON
  line per effect class; Crossfade runs it once per bundle and caches the
  result.

It builds against the [VST 3 SDK](https://github.com/steinbergmedia/vst3sdk)
(MIT licensed), pinned to v3.8.1; the build scripts fetch it into
`vst3sdk/`.

## Windows

```powershell
.\vsthost\build.ps1    # needs git and Visual Studio 2022 (C++ workload)
```

The host lands in `vsthost\build\x64\Release\`. The installer build
(`packaging\windows\build-installer.ps1`) runs this and puts the host next
to `gleem-crossfade.exe`, where the app looks for it; set
`CROSSFADE_VSTHOST` to point a development build elsewhere.

## Linux (tests only)

The host's core is portable, and the Linux build exists to test it (it
has no editor windows):

```sh
make -C vsthost test PLUGIN=/usr/lib64/vst3/lsp-plugins.vst3
```

`test/test_host.cpp` plays the engine's part (POSIX shared memory and
semaphores standing in for the Windows ones) and checks loading, processing,
parameter changes, bypass, block sizes, saving and restoring state, and what
happens when the host dies. Its defaults fit LSP's bundle; pass other class
names as the third and fourth arguments of `build/linux/test-host`.
