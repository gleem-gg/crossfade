# Gleem Crossfade

A multi-mix virtual audio mixer for Linux, built with GTK4/libadwaita on top of
PipeWire, with a Windows preview (see [Windows](#windows-preview)). Crossfade routes your microphone, applications, and virtual devices
into independent mixes — no special hardware required. Part of the
[Gleem](https://gleem.gg/crossfade?mtm_campaign=github-readme&mtm_source=github&mtm_medium=repo&mtm_content=crossfade-intro&mtm_kwd=crossfade)
streaming tools.

![Gleem Crossfade](img.png)

## Mixes

Every input channel has **one fader per mix**. Two mixes are always there:

- **Monitor Mix** — what *you* hear. Routed to a hardware output of your
  choice (headphones, speakers).
- **Stream Mix** — what *your audience* hears. Exposed as a virtual
  microphone called **“Crossfade Stream Mix”** that you select as the input
  device in OBS, Discord, Zoom, or any other application.

This lets you, for example, listen to music loudly while streaming it
quietly, or hear a voice chat that never reaches your stream at all.

Need more? **Add Mix…** in the main menu creates further mixes (up
to eight in total), each either another virtual microphone or another
hardware output. A **VOD Mix** microphone, for example, gives OBS a second
track: assign *Crossfade Stream Mix* to your live track and *Crossfade VOD
Mix* to the recording track, then pull the Music channel to zero in the VOD
Mix — your live audience hears the music, while your VOD/recording stays
free of DMCA-problematic audio. A **Discord Mix** microphone lets your
friends hear your game without hearing themselves (*Echo protection* mutes
the Discord channel in it for you), and a hardware-output mix can feed a
second pair of headphones.

The header switches between two views. **Simple** (above) shows one fader
per mix for up to three mixes. **Advanced** lists every mix beside the
mixer: pick one to give each channel a large fader for it (the other mixes'
levels stay visible underneath), or switch to the **Matrix** to see and set
every channel's level in every mix at once.

![The Advanced view, focused on the Stream Mix](img-advanced.png)

![The matrix: every channel's level in every mix](img-matrix.png)

## Features

- **Dynamic input channels** (up to 8): starts with *Microphone* and
  *System*; add more (Game, Music, Voice Chat, Browser, SFX, Aux, or custom
  names) with the **+** card, remove them again anytime.
- **Four kinds of channel inputs:**
  - *Capture sources* — microphones, line-ins, or monitors of other devices.
  - *Applications* — tick as many running apps as you like per channel, or
    add a pattern such as `Firefox*`, and their playback streams are moved
    into the channel automatically. One fader can hold a game, its launcher
    and its voice chat.
  - *Other Apps* — a catch-all channel that picks up every app no other
    channel claims, so nothing slips past the mixer unnoticed.
  - *Virtual devices* — the channel appears as a selectable output device
    named `Crossfade: <channel>`. Point Discord's output at
    `Crossfade: Voice Chat`, or set `Crossfade: System` as your system
    default output; OBS can also capture these devices directly ("Audio
    Output Capture (PulseAudio)"). Application channels are virtual devices
    too, so both routes work at once.
- **Per-channel effects**: insert **VST2/VST3 and LV2 plugins** (noise
  suppression, gates, compressors, EQs, …) on any input — browsed, ordered,
  bypassed, and tweaked with live parameter sliders entirely inside
  Crossfade's own UI. Effects are applied before the monitor/stream split,
  so both mixes hear the processed signal.
- **Per-channel, per-mix volume and mute**, with optional fader linking.
- **Channel settings** (the gear button on each strip): input gain,
  balance, mono/stereo mapping (e.g. a mic on the left input only), phase
  invert, where the level meter taps the signal (input, after effects or
  after the monitor fader), and a **lip-sync delay** that holds a
  microphone back until it matches your webcam on stream.
- **Latency control**: set the latency of every virtual connection in
  *Preferences*, or switch on *Low-Latency Monitoring* to hear your own
  voice with as little delay as your hardware allows.
- **Channel colors**: mark each input with a color (Microphone green,
  Browser rose, …) via the color bar above the input selector — and
  right-click it to bind a pad on an RGB pad controller that lights up in
  that color, so the right fader is always easy to find.
- **Any number of mixes** (up to eight): virtual microphones for OBS tracks,
  Discord or recordings, or hardware outputs, with a Simple and an Advanced
  (focus and matrix) view.
- **Master volume and mute** for every mix, plus live level meters
  everywhere.
- **MIDI controllers**: right-click any fader or mute button and move a
  knob, fader, or pad to bind it (MIDI learn). Binding *profiles* turn a
  pad controller into a bank switcher, LED feedback mirrors mute and
  profile state on the hardware, and fader pickup prevents volume jumps
  after switching profiles. Controllers are hotplugged automatically.
- **D-Bus control API** on the session bus: set volumes, toggle mutes, and
  switch MIDI profiles from scripts, hotkey daemons, stream-deck software,
  or desktop widgets — no plugins required.
- **Self-healing routing**: Crossfade re-applies volumes and re-attaches
  streams if the session manager moves them, and cleans up stale devices
  from crashed sessions on startup. A channel whose microphone is unplugged
  stays silent instead of falling back to another microphone, and picks
  its device up again when it returns.
- **Elgato Wave care**: Wave devices are wired capture-first, which keeps
  their firmware from wedging on hotplug, and a Wave that stalls anyway
  (silent microphone, frozen clock) is detected and restarted without
  replugging — automatically, or after asking, as set in *Preferences*.
- **Blue Yeti controls** (Linux; *Blue Yeti…* in the main menu): gain,
  mute, headphone volume and the sidetone — hearing yourself in the mic's
  headphone jack — which is applied again whenever the mic is connected. The
  polar pattern and the mute button with its light stay on the mic itself.
- **Wave XLR controls** (Linux; *Wave XLR…* in the main menu, original
  `0fd9:007d` model): mute, Clipguard, the headphone jack's mic/computer mix,
  low impedance mode and 48V phantom power, set on the device itself.
- **Background operation**: closing the window keeps the virtual devices
  running; enable *Start at Login* in *Preferences* and Crossfade launches
  hidden on login, so your audio setup is always ready.
- **Tray indicator**: a status icon shows at a glance whether your
  microphone is muted, toggles it, brings the window back and quits. Needs a
  StatusNotifierItem host — native on KDE, Cinnamon, Xfce and bars like
  Waybar; on GNOME install the AppIndicator extension.
- Configuration persists across restarts at
  `~/.config/gleem-crossfade/config.json`.

## Requirements

- Linux with **PipeWire** and its PulseAudio compatibility layer
  (`pipewire-pulse`) — the default on Fedora, Ubuntu 22.10+, and most
  current distributions.
- **GTK 4.18+** and **libadwaita 1.8+**.
- WirePlumber (or another PipeWire session manager).

Optional, for effects (not available in the [Flatpak](#flatpak-flathub)):

- **LV2 chains** need PipeWire's filter-chain LV2 support and the lilv
  library — on Fedora: `sudo dnf install pipewire-module-filter-chain-lv2
  lilv` — plus some LV2 plugins (`lsp-plugins-lv2` is a great start; the
  RNNoise-based `noise-suppression-for-voice` is popular for microphones).
  On Debian/Ubuntu the LV2 loader ships with PipeWire itself; install
  `liblilv-0-0` and e.g. `lsp-plugins-lv2`.
- **VST plugins** need **Carla** (`sudo dnf install Carla` / `sudo apt
  install carla`) and Python 3: Crossfade hosts VSTs headlessly through
  Carla's engine library — you never see or use Carla itself. Plugins are
  discovered in `~/vst`, `~/.vst`, `~/.lxvst`, `~/.vst3`, the system
  `vst`/`vst3` folders, and `$VST_PATH`/`$VST3_PATH`.

## Installing

### Fedora (COPR)

```sh
sudo dnf copr enable gleem/crossfade
sudo dnf install gleem-crossfade
```

### Bazzite, Bluefin, Silverblue and other Fedora Atomic desktops

If you don't need effects, use the [Flatpak](#flatpak-flathub). Effects need
the COPR package, layered together with LV2 support and the LSP plugins:

```sh
flatpak uninstall gg.gleem.Crossfade   # if you have the Flatpak
sudo curl -fLo /etc/yum.repos.d/gleem-crossfade.repo "https://copr.fedorainfracloud.org/coprs/gleem/crossfade/repo/fedora-$(rpm -E %fedora)/gleem-crossfade-fedora-$(rpm -E %fedora).repo"
rpm-ostree install gleem-crossfade pipewire-module-filter-chain-lv2 lilv lsp-plugins-lv2
systemctl reboot
```

Add `Carla` to the `rpm-ostree` command only if you want VST plugins; it pulls
in about 100 more packages.

Layered packages make system updates slower and can hold them back: the LV2
module, for one, must match the installed PipeWire version exactly. Read
[Bazzite's caveats](https://docs.bazzite.gg/Installing_and_Managing_Software/rpm-ostree/#major-caveats-using-rpm-ostree)
first. To undo it, run the same command with `uninstall` instead of `install`,
delete `/etc/yum.repos.d/gleem-crossfade.repo` and restart.

### Flatpak (Flathub)

```sh
flatpak install flathub gg.gleem.Crossfade
```

This is also the version that app stores such as Bazaar install. **VST and LV2
effects don't work in it**: the sandbox can't see lilv, Carla or PipeWire's LV2
module on your system, whether they come from your distribution or from
Homebrew, and the Flatpak doesn't include them yet. Use one of the other
packages if you need effects.

### Arch Linux (AUR)

```sh
yay -S gleem-crossfade        # or paru -S gleem-crossfade, or build manually:
git clone https://aur.archlinux.org/gleem-crossfade.git && cd gleem-crossfade && makepkg -si
```

### From source

Build dependencies (Fedora):

```sh
sudo dnf install gtk4-devel libadwaita-devel pulseaudio-libs-devel alsa-lib-devel
```

Build dependencies (Debian/Ubuntu):

```sh
sudo apt install libgtk-4-dev libadwaita-1-dev libpulse-dev libasound2-dev
```

Then:

```sh
make            # cargo build --release
make install    # installs to ~/.local by default
```

`make install` places the binary, the desktop entry, and the app icon under
`$(PREFIX)` (default `~/.local`); pass `PREFIX=/usr/local` for a system-wide
install. Make sure `~/.local/bin` is on your `PATH`, then launch **Gleem
Crossfade** from your app grid, or run `gleem-crossfade` directly.
`make uninstall` removes everything again.

### Windows (preview)

Crossfade also runs on Windows 10 (2004 or later) and Windows 11. The
virtual devices come from Crossfade's own audio driver, which provides six
microphones — **“Crossfade Stream Mix”** and one for each further
microphone mix — plus eight outputs, one per mixer channel. A small helper
service installed with the driver names them after your mixes and channels
(**“Crossfade VOD Mix”**, **“Crossfade: Game”**).
Application channels move apps onto their channel's output automatically,
the same way Windows' *App volume and device preferences* does.

The driver is not Microsoft-signed yet. Until it is, it only installs on
machines in test-signing mode; see [driver/README.md](driver/README.md) for
build and install steps. Untested nightly installers built from `main` are
published as the [`nightly` prerelease](https://github.com/gleem-gg/crossfade/releases/tag/nightly)
([direct download](https://github.com/gleem-gg/crossfade/releases/download/nightly/GleemCrossfade-nightly-setup.exe))
and have the same limitation. Effects on Windows are VST3 plugins, found in
`Common Files\VST3`, your own `AppData\Local\Programs\Common\VST3` and
`%VST3_PATH%`; LV2 and VST2 plugins are Linux-only. The D-Bus API works on
GLib's own session bus, which it starts automatically.

Installed copies look for new versions, download them in the background and
install them when you choose *Restart to Update* (in the window or the tray
menu); *Updates…* in the main menu has the settings, including nightly builds.
How releases are signed and published is in
[packaging/windows/README.md](packaging/windows/README.md).

Building the app needs Rust and the [gvsbuild](https://github.com/wingtk/gvsbuild)
GTK4 bundle unpacked to `C:\gtk`:

```powershell
$env:PKG_CONFIG_PATH = 'C:\gtk\lib\pkgconfig'
$env:Path = "C:\gtk\bin;$env:Path"
$env:LIB = "C:\gtk\lib;$env:LIB"
cargo build --release
```

To build the installer (`GleemCrossfade-<version>-setup.exe`), which bundles
the GTK runtime, the driver and the naming service, install
[Inno Setup 6](https://jrsoftware.org/isinfo.php) and run:

```powershell
.\packaging\windows\build-installer.ps1
```

The installer puts Crossfade in `C:\Program Files\Gleem Crossfade`, sets up
the driver, and adds a Start menu entry and an uninstaller under
*Settings → Apps*. Uninstalling quits a running Crossfade and removes the
driver, the naming service and the Start-at-login entry; your settings in
`%LOCALAPPDATA%\gleem-crossfade` are kept.

### Upgrading from OpenWave

Crossfade was previously published as **OpenWave**. Your configuration
(channels, volumes, effects, MIDI profiles) and the autostart setting are
migrated automatically on first start; the old `~/.config/openwave`
directory is left untouched. Two things must be re-picked once, because the
device names changed: select **“Crossfade Stream Mix”** again in OBS/Discord,
and if a `OpenWave: <channel>` device was your system default output, choose
its `Crossfade: <channel>` replacement (the setup assistant offers this fix
automatically). D-Bus scripts must switch to the new
`gg.gleem.Crossfade.Mixer1` interface.

## Quick start

1. Start Crossfade. It creates the virtual devices automatically.
2. Assign your microphone to the *Microphone* channel.
3. Set `Crossfade: System` as your default output in system sound settings
   so desktop audio flows through the *System* channel.
4. In OBS/Discord, select **“Crossfade Stream Mix”** as the microphone.
5. Pick your headphones as the *Monitor Mix* output device in the Outputs
   section — and mix away.

### Effects

Click the puzzle-piece button on a channel strip to open its effects.
*Add VST Plugin…* lists the VST2/VST3 plugins found in your plugin folders;
*Add Effect…* lists your installed LV2 plugins. Every plugin can be
reordered, bypassed, and tweaked with live parameter sliders right in the
dialog. VST plugins with their own editor also get a window button that
opens the plugin's native UI — edits made there are synced back and the
full plugin state is saved when the window closes. The VST rack processes
first, then the LV2 chain; everything is restored automatically on the
next start.

### MIDI controllers

Connect any class-compliant MIDI surface (fader banks, pad controllers,
keyboards with knobs) and **right-click a fader or mute button** — then
move the physical control to bind it. Bindings live in *profiles*
(**Main Menu → MIDI Controllers…**): bind pads to profiles and one small
pad controller can switch between, say, a *Monitor* layer, a *Stream*
layer, and a per-channel layer for its faders. Pads bound to mutes and
profiles light up to mirror the current state (the lit/dark velocities
are configurable, which selects the color on many pad controllers), and
*fader pickup* keeps a fader inert after a profile switch until it
crosses the current level. On RGB pad controllers (APC mini mk2,
Launchpads, …), right-click a channel's color bar to bind a *color pad*:
it lights up in the channel's color as a locator next to that channel's
hardware fader. Everything is stored per controller name, so bindings
survive replugging.

### Scripting via D-Bus

Crossfade exports `gg.gleem.Crossfade.Mixer1` at
`/gg/gleem/Crossfade/Mixer` on the session bus while it runs —
usable from GNOME/KDE custom shortcuts, stream-deck tools, status-bar
widgets, or plain shell scripts:

```sh
# What channels exist?
gdbus call --session --dest gg.gleem.Crossfade \
  --object-path /gg/gleem/Crossfade/Mixer \
  --method gg.gleem.Crossfade.Mixer1.ListChannels

# Cough button: toggle the microphone in the stream mix (channel id 1)
gdbus call --session --dest gg.gleem.Crossfade \
  --object-path /gg/gleem/Crossfade/Mixer \
  --method gg.gleem.Crossfade.Mixer1.ToggleChannelMute 1 stream

# Set the monitor master volume to 50%
gdbus call --session --dest gg.gleem.Crossfade \
  --object-path /gg/gleem/Crossfade/Mixer \
  --method gg.gleem.Crossfade.Mixer1.SetMasterVolume monitor 0.5

# Which mixes exist? (key, name, kind)
gdbus call --session --dest gg.gleem.Crossfade \
  --object-path /gg/gleem/Crossfade/Mixer \
  --method gg.gleem.Crossfade.Mixer1.ListMixes
```

Mixes are addressed by key: `monitor`, `stream` and `vod` for the built-in
ones, the number `ListMixes` reports for mixes you added.

`GetVolumes` returns the whole mixer state as JSON (the mixes; per channel:
id, name, color, input kind, fader linking, and volume/mute for every mix,
keyed by mix), and the `StateChanged` signal fires within about 50 ms of any
change — subscribe and re-query to keep an external display in sync.
`GetLevels` returns the latest meter peaks as JSON (`{"channels": {"<id>":
[l, r]}, "monitor": […], "stream": […], "vod": […], "<mix key>": […]}`,
linear 0..1, one value per audio channel); poll it while you draw a level
meter. Crossfade's own meters show these peaks on a −60..0 dBFS scale.

## How it works

Crossfade talks to PipeWire through the PulseAudio client API on the GTK
main loop. It creates one null-sink bus per mix (`Crossfade_Monitor`,
`Crossfade_Stream`, `Crossfade_Vod`, `Crossfade_Mix3`, …), routes every
channel through one loopback stream per mix (each carrying its own volume
and mute), exposes microphone mixes as real capture devices via remap
sources, plays hardware-output mixes through one more loopback, and drives the level meters with low-rate peak-detect
streams. All streams carry unique names and opt out of
session-manager volume/target restoring, so the routing stays exactly as
configured.

Effect chains run out-of-process: each channel with effects gets a small
`pipewire -c` child hosting a `filter-chain` module (sink in, source out),
generated from your chain at `~/.config/gleem-crossfade/fx/`. LV2 parameter
changes are applied live via `pw-cli set-param`. VST plugins are hosted by
another helper child (`vsthost.py`, driving Carla's engine library headlessly
over a JSON pipe) that appears as a JACK client and is wired in with
`pw-link`; plugins are probed once with `carla-discovery-native` and cached
in `~/.cache/gleem-crossfade/vst-scan-v2.json`. A crashing plugin can't take
Crossfade down — the channel falls back to its direct wiring.

On Windows, Crossfade mixes in-process (a WASAPI engine on a real-time
thread) and hosts each channel's VST3 plugins in a `crossfade-vsthost.exe`
of its own ([vsthost/](vsthost/README.md)). Every 5 ms tick, the engine
hands each channel's audio to its host through shared memory and collects
the result before mixing; the hosts of all channels work in parallel. A
crashing or hanging plugin only costs its channel's effects: the channel
plays dry and the host is restarted.

## License

Copyright 2026 Anikeen UG (haftungsbeschränkt) & Co. KG
<support@anikeen.com>

Licensed under the [Apache License, Version 2.0](LICENSE).
