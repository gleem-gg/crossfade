Name:           gleem-crossfade
Version:        0.13.1
Release:        1%{?dist}
Summary:        Multi-mix virtual audio mixer for PipeWire
License:        Apache-2.0
URL:            https://gleem.gg/crossfade
Source0:        https://github.com/gleem-gg/crossfade/archive/v%{version}/%{name}-%{version}.tar.gz
# Created with `cargo vendor` (see .copr/Makefile in the repository)
Source1:        %{name}-%{version}-vendor.tar.xz

BuildRequires:  cargo
BuildRequires:  rust >= 1.85
BuildRequires:  gcc
BuildRequires:  gtk4-devel >= 4.18
BuildRequires:  libadwaita-devel >= 1.8
BuildRequires:  pulseaudio-libs-devel
# MIDI controller support (ALSA sequencer)
BuildRequires:  alsa-lib-devel
BuildRequires:  desktop-file-utils

# The PulseAudio compatibility layer of PipeWire is the API Crossfade talks to
Requires:       pipewire-pulseaudio
# pw-cli / pw-link, used to wire and control effect chains
Recommends:     pipewire-utils
# LV2 effect browser (chains still load without it)
Recommends:     lilv
# VST2/VST3 effect hosting
Suggests:       Carla

# The app was called "openwave" before 0.8.0
Obsoletes:      openwave < 0.8.0
Provides:       openwave = %{version}-%{release}

%description
Gleem Crossfade is a multi-mix virtual audio mixer for Linux. Every input
channel has one fader per mix: a Monitor Mix (what you hear), a Stream
Mix, exposed as a virtual microphone "Crossfade Stream Mix" for OBS,
Discord, or any other application, and up to six more mixes of your own,
each a virtual microphone or a hardware output. Channels can capture
microphones, application playback streams, or act as virtual output
devices, with optional per-channel LV2 and VST2/VST3 effect chains, MIDI
controller support with MIDI learn, and a D-Bus control API for scripting.

%prep
%autosetup
tar -xf %{SOURCE1}
mkdir -p .cargo
cat > .cargo/config.toml <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"

[net]
offline = true
EOF

%build
cargo build --release --locked

%install
install -Dm755 target/release/gleem-crossfade %{buildroot}%{_bindir}/gleem-crossfade
install -Dm644 data/gg.gleem.Crossfade.desktop \
    %{buildroot}%{_datadir}/applications/gg.gleem.Crossfade.desktop
install -Dm644 data/icons/hicolor/scalable/apps/gg.gleem.Crossfade.svg \
    %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/gg.gleem.Crossfade.svg

%check
desktop-file-validate %{buildroot}%{_datadir}/applications/gg.gleem.Crossfade.desktop

%files
%license LICENSE
%doc README.md
%{_bindir}/gleem-crossfade
%{_datadir}/applications/gg.gleem.Crossfade.desktop
%{_datadir}/icons/hicolor/scalable/apps/gg.gleem.Crossfade.svg

%changelog
* Fri Jan 01 2027 René Preuß <hello@ghostzero.de> - 0.13.1-1
- An output mix on System Default follows the system's output instead of
  staying on the device it started with
- Connected Bluetooth headphones are used automatically while a Crossfade
  device is the system default
- Wait three seconds before playing to newly connected Bluetooth headphones,
  which could stay silent otherwise

* Wed Dec 30 2026 René Preuß <hello@ghostzero.de> - 0.13.0-1
- Blue Yeti dialog: gain, mute, sidetone and headphone volume
- Wave XLR dialog: mute, Clipguard, headphone mix, low impedance mode and
  48V phantom power, with sliders that show the device's real levels
- Audio Setup accepts any connected microphone
- An output mix whose device disconnects no longer goes silent while a
  Crossfade device is the system default
- Start at Login and Restart Stuck Wave Automatically are in Preferences
- About dialog lists third-party licenses
- New blue app icon, and the window fits in 1000x700

* Thu Dec 17 2026 René Preuß <hello@ghostzero.de> - 0.12.0-1
- New app icon
- make uninstall refreshes the icon cache
- Windows preview: automatic updates, and an installer that no longer stops
  a session bus other apps still use

* Sat Dec 12 2026 René Preuß <hello@ghostzero.de> - 0.11.0-1
- Any number of mixes (up to eight), each a virtual microphone or a
  hardware output, with a Simple and an Advanced (focus and matrix) view
- Channel settings: input gain, mono/stereo mapping, balance, phase
  invert, meter tap and a lip-sync delay for webcam audio
- Configurable loopback latency and a low-latency monitoring mode
- VST racks are edited live without restarting their host, host restarts
  are reliable, multi-plugin VST3 bundles load the right plugin and plugin
  state is saved atomically
- Capture channels stay on their device when it disconnects; Elgato Wave
  devices open their capture side first on hotplug, and a stuck Wave is
  detected and restarted without replugging
- D-Bus API: GetLevels, ListMixes and faster StateChanged signals for
  Stream Deck clients
- Windows preview: VST3 plugins, up to six virtual microphones, driver
  updates keep the audio endpoint IDs

* Wed Nov 11 2026 René Preuß <hello@ghostzero.de> - 0.10.0-1
- The setup assistant checks the routing of every Elgato Wave interface
  (Wave:1, Wave:3, Wave Neo), not only the Wave XLR
- Windows preview: WASAPI backend with Crossfade's own virtual audio
  driver and an installer
- Relicensed from MIT to the Apache License 2.0

* Fri Aug 07 2026 René Preuß <hello@ghostzero.de> - 0.9.0-1
- Application channels can capture several apps at once, by name or by
  pattern (e.g. Firefox*), and are selectable output devices at the same time
- New "Other Apps" channel kind: a catch-all for every playback stream no
  other channel claims
- Tray indicator (StatusNotifierItem) with microphone mute state and
  toggle, show window and quit

* Wed Jul 29 2026 René Preuß <hello@ghostzero.de> - 0.8.0-1
- Renamed to Gleem Crossfade: new binary gleem-crossfade, app id
  gg.gleem.Crossfade, D-Bus API gg.gleem.Crossfade.Mixer1, virtual
  microphones "Crossfade Stream Mix" / "Crossfade VOD Mix"
- Existing OpenWave configuration is migrated automatically on first start

* Wed Jul 22 2026 René Preuß <hello@ghostzero.de> - 0.7.0-1
- MIDI controller support: MIDI learn on every fader and mute, binding
  profiles switchable from pads, LED feedback, fader pickup, hotplug
- D-Bus control API (de.ghostzero.OpenWave.Mixer1) for scripting,
  hotkeys and external controllers
- New build dependency: alsa-lib-devel

* Tue Jul 21 2026 René Preuß <hello@ghostzero.de> - 0.6.0-1
- Optional VOD Mix: third bus and "Virtual VOD Mix" microphone for a
  VOD-safe second recording track

* Mon Jul 20 2026 René Preuß <hello@ghostzero.de> - 0.5.0-1
- Initial package
