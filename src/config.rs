use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::PathBuf;

use gtk::glib;
use serde::{Deserialize, Serialize};

use crate::audio::MixId;

pub const MAX_CHANNELS: usize = 8;
/// Mix buses, the Monitor and Stream mixes included.
pub const MAX_MIXES: usize = 8;
/// Mixes Simple view shows: Monitor, Stream and at most one more.
pub const MAX_SIMPLE_MIXES: usize = 3;

/// Default mix colors (GNOME palette, light variants so the faders read on
/// both themes); new mixes take the first one not in use.
pub const MIX_COLORS: [&str; 8] = [
    "#62a0ea", "#f66151", "#c061cb", "#57e389", "#f8e45c", "#ffa348", "#5bc8af", "#dc8add",
];

/// Latency of Crossfade's PipeWire loopbacks: default and allowed range (ms).
pub const DEFAULT_LOOPBACK_LATENCY_MS: u32 = 30;
pub const MIN_LOOPBACK_LATENCY_MS: u32 = 1;
pub const MAX_LOOPBACK_LATENCY_MS: u32 = 200;
/// Loopback latency on the monitoring path in low-latency monitoring mode.
pub const LOW_LATENCY_MS: u32 = 10;
/// Longest per-channel lip-sync delay (ms).
pub const MAX_DELAY_MS: u32 = 500;
/// Input gain range (dB).
pub const MAX_GAIN_DB: f64 = 24.0;

/// Default names offered when adding channels via "+".
pub const TEMPLATE_NAMES: [&str; 6] = ["Game", "Music", "Voice Chat", "Browser", "SFX", "Aux"];

/// What feeds an input channel: a capture source (hardware input or a monitor
/// of another device), a group of applications whose playback streams are
/// matched by `application.name`, every application no other channel claims,
/// or a standalone virtual device ("Crossfade: <name>") that other software
/// can select as an output.
///
/// The last three all expose that virtual device — an `App` channel is a
/// `Virtual` channel that additionally pulls matching streams in, so apps can
/// be routed into it either by Crossfade or from their own output picker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Assignment {
    Source {
        name: String,
    },
    App {
        /// Match rules against `application.name`: plain names, or globs with
        /// `*`/`?` (see [`app_matches`]). Never empty — a channel left
        /// without rules is stored as `Virtual`.
        #[serde(default, alias = "name", deserialize_with = "names")]
        apps: Vec<String>,
    },
    /// Picks up every playback stream not claimed by an `App` channel and not
    /// deliberately pointed at one of Crossfade's own devices.
    CatchAll,
    Virtual,
}

impl Assignment {
    /// Whether this kind exposes a "Crossfade: <name>" output device of its
    /// own (and therefore needs a per-channel null sink).
    pub fn provides_device(&self) -> bool {
        matches!(
            self,
            Assignment::App { .. } | Assignment::CatchAll | Assignment::Virtual
        )
    }

    /// The channel's app match rules; empty for every other kind.
    pub fn apps(&self) -> &[String] {
        match self {
            Assignment::App { apps } => apps,
            _ => &[],
        }
    }
}

/// Deserializes an app rule list, also accepting the pre-0.9 single-app form
/// (`"kind": "app", "name": "Spotify"`) as a one-element list.
fn names<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an application name or a list of names")
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(vec![v.to_string()])
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(s) = seq.next_element::<String>()? {
                out.push(s);
            }
            Ok(out)
        }
    }
    d.deserialize_any(Visitor)
}

/// Does an app match rule contain wildcards?
pub fn is_pattern(rule: &str) -> bool {
    rule.contains(['*', '?'])
}

/// Match one app rule against an `application.name`. Rules are matched
/// case-insensitively; `*` stands for any sequence of characters and `?` for
/// exactly one, so "Firefox*" catches both "Firefox" and "Firefox Nightly".
pub fn app_matches(rule: &str, app: &str) -> bool {
    let rule: Vec<char> = rule.to_lowercase().chars().collect();
    let app: Vec<char> = app.to_lowercase().chars().collect();
    let (mut r, mut a) = (0, 0);
    // Backtracking point: the last '*' seen and how much of `app` it had
    // already swallowed when we walked past it.
    let (mut star, mut swallowed) = (None, 0);
    while a < app.len() {
        if r < rule.len() && (rule[r] == '?' || rule[r] == app[a]) {
            r += 1;
            a += 1;
        } else if r < rule.len() && rule[r] == '*' {
            star = Some(r);
            swallowed = a;
            r += 1;
        } else if let Some(s) = star {
            swallowed += 1;
            a = swallowed;
            r = s + 1;
        } else {
            return false;
        }
    }
    rule[r..].iter().all(|c| *c == '*')
}

/// One LV2 plugin instance in a channel's effect chain.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EffectConfig {
    /// Stable identifier, unique within the channel; used as the node label
    /// in the generated filter-chain graph, so it must survive reordering.
    pub id: u64,
    /// LV2 plugin URI.
    pub uri: String,
    /// Display name (cached from the plugin so the UI works even when the
    /// plugin is uninstalled later).
    pub name: String,
    pub enabled: bool,
    /// Control-port values by port symbol; ports not listed here keep the
    /// plugin's default.
    pub controls: BTreeMap<String, f64>,
}

impl Default for EffectConfig {
    fn default() -> Self {
        Self {
            id: 0,
            uri: String::new(),
            name: String::new(),
            enabled: true,
            controls: BTreeMap::new(),
        }
    }
}

/// One VST2/VST3 plugin in a channel's rack, hosted by the helper process.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VstPluginConfig {
    /// Stable identifier, unique within the channel.
    pub id: u64,
    /// Path to the .so / .vst3 binary.
    pub path: String,
    pub format: crate::vst::VstFormat,
    /// Sub-plugin label inside a multi-plugin bundle (VST3); empty otherwise.
    pub label: String,
    /// Sub-plugin selector for multi-plugin binaries (0 = whole file).
    pub unique_id: i64,
    /// Display name (cached from discovery).
    pub name: String,
    pub enabled: bool,
    /// Parameter values by parameter index (as decimal string keys, since
    /// JSON object keys are strings).
    pub params: BTreeMap<String, f64>,
}

impl Default for VstPluginConfig {
    fn default() -> Self {
        Self {
            id: 0,
            path: String::new(),
            format: crate::vst::VstFormat::Vst2,
            label: String::new(),
            unique_id: 0,
            name: String::new(),
            enabled: true,
            params: BTreeMap::new(),
        }
    }
}

/// Which side of the channel's input feeds it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputMap {
    #[default]
    Stereo,
    /// Only the left input channel, on both sides (a mono microphone on
    /// input 1 of a two-channel interface).
    Left,
    /// Only the right input channel, on both sides.
    Right,
}

/// Where a channel's level meter measures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeterTap {
    /// The raw input, before gain and effects.
    Input,
    /// After input conditioning and effects.
    #[default]
    PostEffects,
    /// What the channel sends into the Monitor mix (after its fader).
    PostFader,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelConfig {
    /// Stable identifier; never reused, survives reordering and removal.
    pub id: u64,
    pub name: String,
    pub assignment: Option<Assignment>,
    /// The channel's send into each mix. Every mix has an entry (repaired
    /// on load, filled in by `add_mix`/`add_channel`).
    pub sends: BTreeMap<MixId, SendConfig>,
    /// Pre-0.11 per-mix levels. Read once to migrate into `sends`, and still
    /// written (mirrored from the Monitor/Stream/VOD sends) so a downgrade
    /// keeps the levels.
    #[serde(rename = "monitor_volume")]
    pub legacy_monitor_volume: f64,
    #[serde(rename = "stream_volume")]
    pub legacy_stream_volume: f64,
    #[serde(rename = "vod_volume")]
    pub legacy_vod_volume: f64,
    #[serde(rename = "monitor_muted")]
    pub legacy_monitor_muted: bool,
    #[serde(rename = "stream_muted")]
    pub legacy_stream_muted: bool,
    #[serde(rename = "vod_muted")]
    pub legacy_vod_muted: bool,
    /// Links all of the channel's sends: moving one moves them all.
    pub linked: bool,
    /// Accent color ("#rrggbb") marking the channel: shown on the strip's
    /// color button and on any MIDI pad bound as the channel's color pad.
    /// `None` = no color assigned.
    pub color: Option<String>,
    /// Built-in channels (Microphone, System) that cannot be removed.
    pub permanent: bool,
    /// LV2 effect chain applied to this channel's input before it reaches
    /// the monitor/stream mixes.
    pub effects: Vec<EffectConfig>,
    /// Next effect/VST id for this channel; never reused, shared by both
    /// lists.
    pub next_effect_id: u64,
    /// VST rack processed in front of the LV2 chain.
    pub vst_plugins: Vec<VstPluginConfig>,
    /// Windows: which of the virtual driver's fixed "Crossfade Channel N"
    /// output endpoints (0-based) backs this channel's device. Kept stable
    /// so the system default output survives restarts. Unused on Linux,
    /// where each channel's sink is created on demand.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_slot: Option<u8>,
    /// Lip-sync delay (ms, 0–`MAX_DELAY_MS`) in microphone mixes, e.g. to
    /// line a microphone up with a webcam's video latency.
    pub delay_ms: u32,
    /// Also delay the channel in hardware-output mixes (normally they stay
    /// instant: monitoring yourself with a delay is unusable).
    pub delay_output_mixes: bool,
    /// Input conditioning, applied before the effects: which input side
    /// feeds the channel, gain (dB), balance (-1 left … 1 right) and
    /// polarity.
    pub input_map: InputMap,
    pub gain_db: f64,
    pub balance: f64,
    pub invert_phase: bool,
    /// Pass audio around every effect without touching their settings.
    pub effects_bypassed: bool,
    pub meter_tap: MeterTap,
}

impl Default for ChannelConfig {
    fn default() -> Self {
        Self {
            id: 0,
            name: String::new(),
            assignment: None,
            sends: BTreeMap::new(),
            legacy_monitor_volume: 0.75,
            legacy_stream_volume: 0.75,
            legacy_vod_volume: 0.75,
            legacy_monitor_muted: false,
            legacy_stream_muted: false,
            legacy_vod_muted: false,
            linked: false,
            color: None,
            permanent: false,
            effects: Vec::new(),
            next_effect_id: 1,
            vst_plugins: Vec::new(),
            device_slot: None,
            delay_ms: 0,
            delay_output_mixes: false,
            input_map: InputMap::Stereo,
            gain_db: 0.0,
            balance: 0.0,
            invert_phase: false,
            effects_bypassed: false,
            meter_tap: MeterTap::PostEffects,
        }
    }
}

/// Parse "#rrggbb" into 8-bit RGB components.
pub fn parse_color(hex: Option<&str>) -> Option<(u8, u8, u8)> {
    let hex = hex?.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let n = u32::from_str_radix(hex, 16).ok()?;
    Some(((n >> 16) as u8, (n >> 8) as u8, n as u8))
}

/// One channel's send into one mix.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SendConfig {
    pub volume: f64,
    pub muted: bool,
}

impl Default for SendConfig {
    fn default() -> Self {
        Self {
            volume: 0.75,
            muted: false,
        }
    }
}

impl SendConfig {
    /// A send into a mix other people hear starts muted, so a new channel
    /// or mix never leaks audio into a stream or recording by surprise.
    pub fn fresh(mix: MixId) -> Self {
        Self {
            volume: 0.75,
            muted: mix != MixId::MONITOR,
        }
    }
}

impl ChannelConfig {
    /// The channel color as 8-bit RGB components.
    pub fn color_rgb(&self) -> Option<(u8, u8, u8)> {
        parse_color(self.color.as_deref())
    }

    /// The channel's send into a mix (a fresh one if it has none yet).
    pub fn send(&self, mix: MixId) -> SendConfig {
        self.sends
            .get(&mix)
            .copied()
            .unwrap_or_else(|| SendConfig::fresh(mix))
    }

    pub fn send_mut(&mut self, mix: MixId) -> &mut SendConfig {
        self.sends
            .entry(mix)
            .or_insert_with(|| SendConfig::fresh(mix))
    }

    /// Effects that should actually be instantiated in the chain (none
    /// while the channel's effects are bypassed).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn enabled_effects(&self) -> Vec<&EffectConfig> {
        self.effects
            .iter()
            .filter(|e| e.enabled && !self.effects_bypassed)
            .collect()
    }

    /// VST plugins that should actually be loaded into the rack (none while
    /// the channel's effects are bypassed).
    pub fn enabled_vsts(&self) -> Vec<&VstPluginConfig> {
        self.vst_plugins
            .iter()
            .filter(|p| p.enabled && !self.effects_bypassed)
            .collect()
    }

    /// Whether any effect is switched on, bypassed or not (LV2 chains only
    /// exist on Linux).
    pub fn has_enabled_fx(&self) -> bool {
        (cfg!(target_os = "linux") && self.effects.iter().any(|e| e.enabled))
            || self.vst_plugins.iter().any(|p| p.enabled)
    }

    /// Whether this channel's audio runs through effects right now.
    pub fn fx_active(&self) -> bool {
        !self.effects_bypassed && self.has_enabled_fx()
    }

    /// Whether the input conditioning does anything (mapping, gain,
    /// balance or polarity differ from a plain stereo pass-through).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn conditioning_active(&self) -> bool {
        self.input_map != InputMap::Stereo
            || self.gain_db != 0.0
            || self.balance != 0.0
            || self.invert_phase
    }

    /// Linear gain of the left and right lane after mapping: input gain,
    /// balance (the far side is attenuated, the center stays at unity) and
    /// polarity.
    pub fn lane_gains(&self) -> [f64; 2] {
        let gain = 10f64.powf(self.gain_db.clamp(-MAX_GAIN_DB, MAX_GAIN_DB) / 20.0);
        let sign = if self.invert_phase { -1.0 } else { 1.0 };
        let b = self.balance.clamp(-1.0, 1.0);
        [sign * gain * (1.0 - b).min(1.0), sign * gain * (1.0 + b).min(1.0)]
    }

    /// Append an effect and return a reference to it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn add_effect(&mut self, uri: &str, name: &str) -> &EffectConfig {
        let id = self.next_effect_id;
        self.next_effect_id += 1;
        self.effects.push(EffectConfig {
            id,
            uri: uri.to_string(),
            name: name.to_string(),
            ..EffectConfig::default()
        });
        self.effects.last().unwrap()
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn effect_mut(&mut self, effect_id: u64) -> Option<&mut EffectConfig> {
        self.effects.iter_mut().find(|e| e.id == effect_id)
    }

    /// Append a VST plugin from a discovery entry.
    pub fn add_vst(&mut self, entry: &crate::vst::VstEntry) -> u64 {
        let id = self.next_effect_id;
        self.next_effect_id += 1;
        self.vst_plugins.push(VstPluginConfig {
            id,
            path: entry.path.clone(),
            format: entry.format,
            label: entry.label.clone(),
            unique_id: entry.unique_id,
            name: entry.name.clone(),
            ..VstPluginConfig::default()
        });
        id
    }

    pub fn vst_mut(&mut self, vst_id: u64) -> Option<&mut VstPluginConfig> {
        self.vst_plugins.iter_mut().find(|p| p.id == vst_id)
    }
}

/// Pre-0.11 master section. Migrated into `Config::mixes` on load and
/// still written (mirrored from the Monitor/Stream/VOD mixes) for downgrades.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct MasterConfig {
    /// Hardware sink the monitor mix is routed to; `None` = system default.
    pub monitor_device: Option<String>,
    pub monitor_volume: f64,
    pub stream_volume: f64,
    pub vod_volume: f64,
    pub monitor_muted: bool,
    pub stream_muted: bool,
    pub vod_muted: bool,
}

impl Default for MasterConfig {
    fn default() -> Self {
        Self {
            monitor_device: None,
            monitor_volume: 1.0,
            stream_volume: 1.0,
            vod_volume: 1.0,
            monitor_muted: false,
            stream_muted: false,
            vod_muted: false,
        }
    }
}

/// Where a mix goes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MixKind {
    /// Played on a hardware output; `None` = the system default output.
    Output {
        #[serde(default)]
        device: Option<String>,
    },
    /// Exposed as a microphone ("Crossfade Discord Mix") that OBS, Discord
    /// or a recorder can capture.
    VirtualMic,
}

/// One mix bus: a sum of every channel's send into it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct MixConfig {
    pub id: MixId,
    /// Display name, e.g. "Stream Mix" or "Discord Mix".
    pub name: String,
    /// Accent color ("#rrggbb") of the mix's faders and send bars.
    pub color: Option<String>,
    pub kind: MixKind,
    /// Master level and mute of the mix.
    pub volume: f64,
    pub muted: bool,
    /// Shown in Simple view (Monitor and Stream always are).
    pub show_in_simple: bool,
    /// Windows: which of the driver's fixed virtual microphone endpoints
    /// (0-based) carries this mix. Kept stable so apps keep finding their
    /// microphone across restarts. Unused on Linux.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mic_slot: Option<u8>,
}

impl Default for MixConfig {
    fn default() -> Self {
        Self {
            id: MixId(u32::MAX),
            name: String::new(),
            color: None,
            kind: MixKind::VirtualMic,
            volume: 1.0,
            muted: false,
            show_in_simple: false,
            mic_slot: None,
        }
    }
}

impl MixConfig {
    /// Monitor and Stream are the mixes Crossfade is built around: the
    /// setup assistant, the tray's mic mute and Simple view rely on them,
    /// so they can be neither removed nor turned into another kind.
    pub fn permanent(&self) -> bool {
        self.id == MixId::MONITOR || self.id == MixId::STREAM
    }

    pub fn is_output(&self) -> bool {
        matches!(self.kind, MixKind::Output { .. })
    }

    /// Short label for captions: the name without a trailing " Mix"
    /// ("Stream Mix" → "Stream").
    pub fn short_label(&self) -> &str {
        let name = self.name.trim();
        name.strip_suffix(" Mix")
            .or_else(|| name.strip_suffix(" mix"))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(name)
    }

    /// What other apps call the mix's microphone: "Crossfade Stream Mix".
    pub fn mic_description(&self) -> String {
        format!("Crossfade {} Mix", self.short_label())
    }

    pub fn color_rgb(&self) -> Option<(u8, u8, u8)> {
        parse_color(self.color.as_deref())
    }
}

/// UI state persisted across restarts.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Advanced view (any number of mixes) instead of Simple view.
    pub advanced: bool,
    /// The mix Advanced view's faders edit.
    pub focus_mix: MixId,
    /// Advanced view shows the routing matrix instead of the faders.
    pub matrix: bool,
    /// Matrix mode shows the mixes sidebar (it hides behind a toggle there).
    pub matrix_mixes: bool,
    /// The devices panel is open.
    pub show_devices: bool,
    /// The window's size when not maximized, and whether it is maximized;
    /// saved when the window closes and when the app quits.
    pub window_width: i32,
    pub window_height: i32,
    pub maximized: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            advanced: false,
            focus_mix: MixId::STREAM,
            matrix: false,
            matrix_mixes: false,
            show_devices: false,
            window_width: 1280,
            window_height: 720,
            maximized: false,
        }
    }
}

/// Linux (PipeWire) routing settings.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LinuxAudioConfig {
    /// Latency of every loopback Crossfade creates (ms). Lower means less
    /// delay; too low crackles on a loaded system.
    pub loopback_latency_ms: u32,
    /// Run the path to hardware-output mixes (what you hear) at
    /// `LOW_LATENCY_MS`, whatever the loopback latency is.
    pub low_latency_monitoring: bool,
}

impl Default for LinuxAudioConfig {
    fn default() -> Self {
        Self {
            loopback_latency_ms: DEFAULT_LOOPBACK_LATENCY_MS,
            low_latency_monitoring: false,
        }
    }
}

impl LinuxAudioConfig {
    /// Latency of the loopbacks leading to hardware outputs.
    pub fn monitoring_latency_ms(&self) -> u32 {
        if self.low_latency_monitoring {
            self.loopback_latency_ms.min(LOW_LATENCY_MS)
        } else {
            self.loopback_latency_ms
        }
    }
}

/// Volume levels re-applied to an Elgato Wave XLR every time Crossfade starts
/// (the device occasionally forgets its volume settings). Percentages 0–100;
/// `None` = leave that control alone.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WaveXlrConfig {
    pub mic_volume: Option<f64>,
    pub output_volume: Option<f64>,
    /// Level of the headphone jack in dB (-60 to 0), used instead of
    /// `output_volume` while the audio server's volume doesn't reach the
    /// device (Linux; see `SinkEntry::hw_volume`).
    pub headphone_db: Option<f64>,
}

/// Sidetone (hearing yourself in the mic's headphone jack) re-applied to a
/// Blue Yeti whenever it appears (Linux; see `yeti`). `None` = leave alone.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BlueYetiConfig {
    pub sidetone: Option<bool>,
    pub sidetone_db: Option<f64>,
}

/// What kind of MIDI message a binding listens for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MidiKind {
    Cc,
    Note,
}

/// One physical control, identified by controller name (the USB product
/// string — stable across replugs, unlike sequencer client ids) plus the
/// message's MIDI channel and CC/note number.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MidiSource {
    pub device: String,
    pub channel: u8,
    pub kind: MidiKind,
    pub number: u8,
}

impl MidiSource {
    /// Short human-readable form, e.g. "CC 48 · APC MINI mk2".
    pub fn label(&self) -> String {
        let what = match self.kind {
            MidiKind::Cc => "CC",
            MidiKind::Note => "Note",
        };
        format!("{what} {} · {}", self.number, self.device)
    }
}

/// What a bound control drives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "target", rename_all = "snake_case")]
pub enum MidiTarget {
    ChannelVolume { id: u64, mix: MixId },
    ChannelMute { id: u64, mix: MixId },
    /// A pad lit in the channel's color, as a locator on the controller;
    /// pressing it does nothing.
    ChannelColor { id: u64 },
    MasterVolume { mix: MixId },
    MasterMute { mix: MixId },
    /// Switches the active binding profile (by stable profile id). Stored
    /// in `MidiConfig::global_bindings` so profile pads work everywhere.
    SelectProfile { profile: u64 },
}

impl MidiTarget {
    /// Whether a pre-0.11 build can read this target: it knows only the
    /// Monitor, Stream and VOD mixes, and fails to load the whole config
    /// on any other mix id.
    fn legacy_readable(&self) -> bool {
        match self {
            MidiTarget::ChannelVolume { mix, .. }
            | MidiTarget::ChannelMute { mix, .. }
            | MidiTarget::MasterVolume { mix }
            | MidiTarget::MasterMute { mix } => *mix <= MixId::VOD,
            MidiTarget::ChannelColor { .. } | MidiTarget::SelectProfile { .. } => true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MidiBinding {
    pub source: MidiSource,
    pub target: MidiTarget,
}

/// A bank of bindings; pads bound to `SelectProfile` switch between them
/// (e.g. one profile per mix layer, or one per channel).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MidiProfile {
    /// Stable identifier; never reused, survives deletion of other profiles.
    pub id: u64,
    pub name: String,
    pub bindings: Vec<MidiBinding>,
    /// On disk only: the bindings a pre-0.11 build cannot read (see
    /// [`MidiTarget::legacy_readable`]), kept apart so a downgrade skips
    /// them instead of discarding the whole config. Merged back into
    /// `bindings` on load.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mix_bindings: Vec<MidiBinding>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct MidiConfig {
    /// Fader pickup: after a profile switch a hardware fader only takes
    /// effect once it crosses the target's current value, instead of
    /// jumping the volume to wherever the fader happens to sit.
    pub pickup: bool,
    pub next_profile_id: u64,
    pub profiles: Vec<MidiProfile>,
    /// Id of the profile whose bindings are live; persisted so a restart
    /// comes back in the same bank.
    pub active_profile: u64,
    /// Profile-select pads, active regardless of the current profile.
    pub global_bindings: Vec<MidiBinding>,
    /// On disk only, like [`MidiProfile::mix_bindings`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub global_mix_bindings: Vec<MidiBinding>,
    /// Light up note-bound pads (mute state, active profile) by sending
    /// note-ons back to the controller.
    pub led_feedback: bool,
    /// Velocity sent for a lit pad; selects the color on e.g. an APC mini.
    pub on_velocity: u8,
    /// Velocity sent for a dark pad.
    pub off_velocity: u8,
}

impl Default for MidiConfig {
    fn default() -> Self {
        Self {
            pickup: true,
            next_profile_id: 2,
            profiles: vec![MidiProfile {
                id: 1,
                name: "Default".to_string(),
                ..MidiProfile::default()
            }],
            active_profile: 1,
            global_bindings: Vec::new(),
            global_mix_bindings: Vec::new(),
            led_feedback: true,
            on_velocity: 127,
            off_velocity: 0,
        }
    }
}

impl MidiConfig {
    pub fn active(&self) -> &MidiProfile {
        self.profiles
            .iter()
            .find(|p| p.id == self.active_profile)
            .unwrap_or(&self.profiles[0])
    }

    pub fn profile(&self, id: u64) -> Option<&MidiProfile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    pub fn add_profile(&mut self) -> u64 {
        let id = self.next_profile_id;
        self.next_profile_id += 1;
        self.profiles.push(MidiProfile {
            id,
            name: format!("Profile {id}"),
            ..MidiProfile::default()
        });
        id
    }

    /// Remove a profile plus every pad bound to it; keeps at least one
    /// profile and repairs `active_profile` if it pointed at the removed one.
    pub fn remove_profile(&mut self, id: u64) {
        if self.profiles.len() <= 1 {
            return;
        }
        self.profiles.retain(|p| p.id != id);
        self.global_bindings
            .retain(|b| !matches!(b.target, MidiTarget::SelectProfile { profile } if profile == id));
        if self.profile(self.active_profile).is_none() {
            self.active_profile = self.profiles[0].id;
        }
    }

    /// Store a binding in the given profile (or in the global list for
    /// `SelectProfile` targets), evicting any binding there that already
    /// uses the same physical control or the same target — one control per
    /// target, one target per control.
    pub fn bind(&mut self, profile_id: u64, binding: MidiBinding) {
        let list = if matches!(binding.target, MidiTarget::SelectProfile { .. }) {
            &mut self.global_bindings
        } else {
            let Some(p) = self.profiles.iter_mut().find(|p| p.id == profile_id) else {
                return;
            };
            &mut p.bindings
        };
        list.retain(|b| b.source != binding.source && b.target != binding.target);
        list.push(binding);
    }

    /// Remove the binding for a target from the given profile (globals for
    /// `SelectProfile` targets).
    pub fn unbind(&mut self, profile_id: u64, target: &MidiTarget) {
        if matches!(target, MidiTarget::SelectProfile { .. }) {
            self.global_bindings.retain(|b| b.target != *target);
        } else if let Some(p) = self.profiles.iter_mut().find(|p| p.id == profile_id) {
            p.bindings.retain(|b| b.target != *target);
        }
    }

    /// Drop every binding that references a removed mix.
    pub fn remove_mix_bindings(&mut self, mix_id: MixId) {
        let refers = |t: &MidiTarget| {
            matches!(
                t,
                MidiTarget::ChannelVolume { mix, .. }
                    | MidiTarget::ChannelMute { mix, .. }
                    | MidiTarget::MasterVolume { mix }
                    | MidiTarget::MasterMute { mix }
                    if *mix == mix_id
            )
        };
        for p in &mut self.profiles {
            p.bindings.retain(|b| !refers(&b.target));
        }
        self.global_bindings.retain(|b| !refers(&b.target));
    }

    /// Drop every binding that references a removed channel.
    pub fn remove_channel_bindings(&mut self, channel_id: u64) {
        let refers = |t: &MidiTarget| {
            matches!(
                t,
                MidiTarget::ChannelVolume { id, .. }
                    | MidiTarget::ChannelMute { id, .. }
                    | MidiTarget::ChannelColor { id }
                    if *id == channel_id
            )
        };
        for p in &mut self.profiles {
            p.bindings.retain(|b| !refers(&b.target));
        }
        self.global_bindings.retain(|b| !refers(&b.target));
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
// Missing fields come from the un-normalized blank config: a pre-0.11 file
// has no `mixes`, and those must be migrated from its legacy fields rather
// than defaulted.
#[serde(default = "Config::blank")]
pub struct Config {
    pub next_channel_id: u64,
    pub channels: Vec<ChannelConfig>,
    /// Every mix bus, in display order; Monitor (id 0) and Stream (id 1)
    /// always exist.
    pub mixes: Vec<MixConfig>,
    /// Next mix id; never reused, so MIDI bindings and D-Bus clients can't
    /// silently end up on a different mix.
    pub next_mix_id: u32,
    pub ui: UiConfig,
    /// Pre-0.11 master levels; see [`MasterConfig`].
    #[serde(rename = "master")]
    pub legacy_master: MasterConfig,
    /// Pre-0.11 switch for the third (VOD) mix. Migrated into `mixes` and
    /// still written (true while the VOD mix exists) for downgrades.
    #[serde(rename = "vod_mix_enabled")]
    pub legacy_vod_mix_enabled: bool,
    /// The setup assistant was shown once; afterwards misconfigurations only
    /// produce a notice instead of the full dialog.
    pub setup_done: bool,
    pub wave_xlr: WaveXlrConfig,
    pub blue_yeti: BlueYetiConfig,
    /// Restart the firmware of an Elgato Wave that stopped passing audio
    /// without asking first (Linux; see `wave`). On by default: the
    /// alternative is unplugging the device.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub wave_auto_restart: bool,
    pub midi: MidiConfig,
    pub linux_audio: LinuxAudioConfig,
}

impl Default for Config {
    /// A fresh install: the two built-in channels and the Monitor and Stream
    /// mixes (filled in by the normalization every load runs).
    fn default() -> Self {
        Self::blank().normalized()
    }
}

impl Config {
    fn blank() -> Self {
        Self {
            next_channel_id: 3,
            channels: vec![
                ChannelConfig {
                    id: 1,
                    name: "Microphone".to_string(),
                    permanent: true,
                    ..ChannelConfig::default()
                },
                ChannelConfig {
                    id: 2,
                    name: "System".to_string(),
                    assignment: Some(Assignment::Virtual),
                    permanent: true,
                    ..ChannelConfig::default()
                },
            ],
            mixes: Vec::new(),
            next_mix_id: 0,
            ui: UiConfig::default(),
            legacy_master: MasterConfig::default(),
            legacy_vod_mix_enabled: false,
            setup_done: false,
            wave_xlr: WaveXlrConfig::default(),
            blue_yeti: BlueYetiConfig::default(),
            wave_auto_restart: true,
            midi: MidiConfig::default(),
            linux_audio: LinuxAudioConfig::default(),
        }
    }
}

/// One-time migration from the pre-rename OpenWave identity: copies the old
/// config directory (config.json, fx/, vst-state/) if the new one doesn't
/// exist yet. The old directory is left in place as a downgrade path.
/// Returns whether a legacy autostart entry existed (it is removed here; the
/// caller recreates it under the new app id).
pub fn migrate_from_openwave() -> bool {
    let config_root = glib::user_config_dir();
    let new_dir = config_root.join("gleem-crossfade");
    let old_dir = config_root.join("openwave");
    if !new_dir.exists()
        && old_dir.is_dir()
        && let Err(e) = copy_dir(&old_dir, &new_dir)
    {
        eprintln!("gleem-crossfade: could not migrate the OpenWave config: {e}");
    }
    let old_autostart = config_root
        .join("autostart")
        .join("de.ghostzero.OpenWave.desktop");
    if old_autostart.exists() {
        let _ = fs::remove_file(&old_autostart);
        return true;
    }
    false
}

fn copy_dir(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

impl Config {
    fn path() -> PathBuf {
        glib::user_config_dir().join("gleem-crossfade").join("config.json")
    }

    pub fn load() -> Self {
        let cfg: Config = fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        cfg.normalized()
    }

    /// Migrate older formats and repair hand-edited or inconsistent state.
    fn normalized(self) -> Self {
        let mut cfg = self;

        // Migration from the fixed-8-channel format (no ids): drop the
        // untouched filler channels, keep anything assigned plus the two
        // defaults.
        if cfg.channels.iter().any(|c| c.id == 0) {
            cfg.channels.retain(|c| {
                c.assignment.is_some() || c.name == "Microphone" || c.name == "System"
            });
        }

        let mut seen: HashSet<u64> = HashSet::new();
        let mut max_id = 0;
        // Only the first catch-all channel keeps that role; a second one
        // would silently never see a stream.
        let mut catch_all_taken = false;
        for ch in &mut cfg.channels {
            if ch.id == 0 || seen.contains(&ch.id) {
                ch.id = cfg.next_channel_id.max(max_id + 1);
            }
            seen.insert(ch.id);
            max_id = max_id.max(ch.id);
            if ch.name.trim().is_empty() {
                ch.name = format!("Channel {}", ch.id);
            }
            // Idempotent: also upgrades configs saved before the flag existed.
            if ch.name == "Microphone" || ch.name == "System" {
                ch.permanent = true;
            }
            // Hand-edited colors that are not "#rrggbb" are dropped.
            if ch.color.is_some() && ch.color_rgb().is_none() {
                ch.color = None;
            }
            match &mut ch.assignment {
                Some(Assignment::App { apps }) => {
                    for a in apps.iter_mut() {
                        *a = a.trim().to_string();
                    }
                    let mut seen_apps: HashSet<String> = HashSet::new();
                    apps.retain(|a| !a.is_empty() && seen_apps.insert(a.to_lowercase()));
                    // No rules left: that is exactly a virtual device.
                    if apps.is_empty() {
                        ch.assignment = Some(Assignment::Virtual);
                    }
                }
                Some(Assignment::CatchAll)
                    if std::mem::replace(&mut catch_all_taken, true) =>
                {
                    ch.assignment = Some(Assignment::Virtual);
                }
                _ => {}
            }
            // Repair effect/VST ids the same way as channel ids (they share
            // one id space per channel).
            let mut seen_fx: HashSet<u64> = HashSet::new();
            let mut max_fx = 0;
            for fx in &mut ch.effects {
                if fx.id == 0 || seen_fx.contains(&fx.id) {
                    fx.id = ch.next_effect_id.max(max_fx + 1);
                }
                seen_fx.insert(fx.id);
                max_fx = max_fx.max(fx.id);
            }
            for p in &mut ch.vst_plugins {
                if p.id == 0 || seen_fx.contains(&p.id) {
                    p.id = ch.next_effect_id.max(max_fx + 1);
                }
                seen_fx.insert(p.id);
                max_fx = max_fx.max(p.id);
            }
            ch.effects.retain(|fx| !fx.uri.is_empty());
            ch.vst_plugins.retain(|p| !p.path.is_empty());
            ch.next_effect_id = ch.next_effect_id.max(max_fx + 1);
            ch.delay_ms = ch.delay_ms.min(MAX_DELAY_MS);
            ch.gain_db = if ch.gain_db.is_finite() {
                ch.gain_db.clamp(-MAX_GAIN_DB, MAX_GAIN_DB)
            } else {
                0.0
            };
            ch.balance = if ch.balance.is_finite() {
                ch.balance.clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
        cfg.linux_audio.loopback_latency_ms = cfg
            .linux_audio
            .loopback_latency_ms
            .clamp(MIN_LOOPBACK_LATENCY_MS, MAX_LOOPBACK_LATENCY_MS);
        cfg.channels.truncate(MAX_CHANNELS);
        cfg.next_channel_id = cfg.next_channel_id.max(max_id + 1);
        cfg.normalize_mixes();
        cfg.wave_xlr.mic_volume = cfg.wave_xlr.mic_volume.map(|v| v.clamp(0.0, 100.0));
        cfg.wave_xlr.output_volume = cfg.wave_xlr.output_volume.map(|v| v.clamp(0.0, 100.0));
        cfg.wave_xlr.headphone_db = cfg.wave_xlr.headphone_db.map(|v| v.clamp(-60.0, 0.0));

        // MIDI: repair profile ids the same way as channel ids, then drop
        // bindings that reference channels or profiles that no longer exist
        // (hand-edited configs, channels removed by older builds).
        if cfg.midi.profiles.is_empty() {
            cfg.midi.profiles = MidiConfig::default().profiles;
        }
        // Bindings saved apart for older builds (see `mirror_legacy`).
        for p in &mut cfg.midi.profiles {
            let extra = std::mem::take(&mut p.mix_bindings);
            p.bindings.extend(extra);
        }
        let extra = std::mem::take(&mut cfg.midi.global_mix_bindings);
        cfg.midi.global_bindings.extend(extra);
        let mut seen_p: HashSet<u64> = HashSet::new();
        let mut max_p = 0;
        for p in &mut cfg.midi.profiles {
            if p.id == 0 || seen_p.contains(&p.id) {
                p.id = cfg.midi.next_profile_id.max(max_p + 1);
            }
            seen_p.insert(p.id);
            max_p = max_p.max(p.id);
            if p.name.trim().is_empty() {
                p.name = format!("Profile {}", p.id);
            }
        }
        cfg.midi.next_profile_id = cfg.midi.next_profile_id.max(max_p + 1);
        if cfg.midi.profile(cfg.midi.active_profile).is_none() {
            cfg.midi.active_profile = cfg.midi.profiles[0].id;
        }
        let channel_ids: HashSet<u64> = cfg.channels.iter().map(|c| c.id).collect();
        let mix_ids: HashSet<MixId> = cfg.mixes.iter().map(|m| m.id).collect();
        let valid = |t: &MidiTarget| match t {
            MidiTarget::ChannelVolume { id, mix } | MidiTarget::ChannelMute { id, mix } => {
                channel_ids.contains(id) && mix_ids.contains(mix)
            }
            MidiTarget::ChannelColor { id } => channel_ids.contains(id),
            MidiTarget::SelectProfile { profile } => seen_p.contains(profile),
            MidiTarget::MasterVolume { mix } | MidiTarget::MasterMute { mix } => {
                mix_ids.contains(mix)
            }
        };
        for p in &mut cfg.midi.profiles {
            p.bindings
                .retain(|b| valid(&b.target) && !matches!(b.target, MidiTarget::SelectProfile { .. }));
        }
        cfg.midi.global_bindings.retain(|b| valid(&b.target));
        cfg
    }

    pub fn save(&self) {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let mut out = self.clone();
        out.mirror_legacy();
        if let Ok(s) = serde_json::to_string_pretty(&out) {
            let _ = fs::write(path, s);
        }
    }

    /// Build the mix list from a pre-0.11 config (fixed Monitor/Stream and
    /// optional VOD mix), then repair whatever state a hand edit or an older
    /// build left behind.
    fn normalize_mixes(&mut self) {
        if self.mixes.is_empty() {
            let m = &self.legacy_master;
            self.mixes.push(MixConfig {
                id: MixId::MONITOR,
                kind: MixKind::Output {
                    device: m.monitor_device.clone(),
                },
                volume: m.monitor_volume,
                muted: m.monitor_muted,
                ..MixConfig::default()
            });
            self.mixes.push(MixConfig {
                id: MixId::STREAM,
                volume: m.stream_volume,
                muted: m.stream_muted,
                ..MixConfig::default()
            });
            if self.legacy_vod_mix_enabled {
                self.mixes.push(MixConfig {
                    id: MixId::VOD,
                    name: "VOD Mix".to_string(),
                    volume: m.vod_volume,
                    muted: m.vod_muted,
                    // It was on screen before; keep it there.
                    show_in_simple: true,
                    ..MixConfig::default()
                });
            }
            let vod = self.legacy_vod_mix_enabled;
            for ch in &mut self.channels {
                if !ch.sends.is_empty() {
                    continue;
                }
                let send = |volume: f64, muted: bool| SendConfig { volume, muted };
                ch.sends
                    .insert(MixId::MONITOR, send(ch.legacy_monitor_volume, ch.legacy_monitor_muted));
                ch.sends
                    .insert(MixId::STREAM, send(ch.legacy_stream_volume, ch.legacy_stream_muted));
                if vod {
                    ch.sends
                        .insert(MixId::VOD, send(ch.legacy_vod_volume, ch.legacy_vod_muted));
                }
            }
            self.next_mix_id = self.next_mix_id.max(3);
        }

        // Unique ids; the Monitor and Stream mixes must exist (and stay the
        // kind everything else relies on), first and second.
        let mut seen: HashSet<MixId> = HashSet::new();
        self.mixes.retain(|m| m.id.0 != u32::MAX && seen.insert(m.id));
        if !seen.contains(&MixId::MONITOR) {
            self.mixes.insert(
                0,
                MixConfig {
                    id: MixId::MONITOR,
                    kind: MixKind::Output { device: None },
                    ..MixConfig::default()
                },
            );
        }
        if !seen.contains(&MixId::STREAM) {
            self.mixes.insert(
                1,
                MixConfig {
                    id: MixId::STREAM,
                    ..MixConfig::default()
                },
            );
        }
        self.mixes.sort_by_key(|m| match m.id {
            MixId::MONITOR => 0,
            MixId::STREAM => 1,
            _ => 2,
        });
        self.mixes.truncate(MAX_MIXES);
        let max_id = self.mixes.iter().map(|m| m.id.0).max().unwrap_or(1);
        self.next_mix_id = self.next_mix_id.max(max_id + 1).max(3);

        let mut simple = 0;
        let mut used_colors: Vec<String> = Vec::new();
        for m in &mut self.mixes {
            match m.id {
                MixId::MONITOR => {
                    if !m.is_output() {
                        m.kind = MixKind::Output { device: None };
                    }
                    if m.name.trim().is_empty() {
                        m.name = "Monitor Mix".to_string();
                    }
                }
                MixId::STREAM => {
                    m.kind = MixKind::VirtualMic;
                    if m.name.trim().is_empty() {
                        m.name = "Stream Mix".to_string();
                    }
                }
                _ => {
                    if m.name.trim().is_empty() {
                        m.name = format!("Mix {}", m.id.0);
                    }
                }
            }
            if m.permanent() {
                m.show_in_simple = true;
            }
            if m.show_in_simple {
                simple += 1;
                if simple > MAX_SIMPLE_MIXES {
                    m.show_in_simple = false;
                }
            }
            m.volume = m.volume.clamp(0.0, 1.0);
            if m.color_rgb().is_none() {
                m.color = None;
            }
            if let Some(c) = &m.color {
                used_colors.push(c.clone());
            }
        }
        // Mixes without a color (migrated ones included) get the first
        // palette entry nobody uses yet; the built-in mixes their own.
        for m in &mut self.mixes {
            if m.color.is_some() {
                continue;
            }
            let preferred = match m.id {
                MixId::MONITOR => Some(MIX_COLORS[0]),
                MixId::STREAM => Some(MIX_COLORS[1]),
                MixId::VOD => Some(MIX_COLORS[2]),
                _ => None,
            }
            .filter(|c| !used_colors.iter().any(|u| u == c));
            let color = preferred
                .or_else(|| {
                    MIX_COLORS
                        .iter()
                        .copied()
                        .find(|c| !used_colors.iter().any(|u| u == c))
                })
                .unwrap_or(MIX_COLORS[0])
                .to_string();
            used_colors.push(color.clone());
            m.color = Some(color);
        }

        // Exactly one send per mix on every channel.
        let ids: Vec<MixId> = self.mixes.iter().map(|m| m.id).collect();
        for ch in &mut self.channels {
            ch.sends.retain(|mix, _| ids.contains(mix));
            for &mix in &ids {
                let s = ch.send_mut(mix);
                s.volume = s.volume.clamp(0.0, 1.0);
            }
        }
        if self.mix(self.ui.focus_mix).is_none() {
            self.ui.focus_mix = MixId::STREAM;
        }
    }

    /// Write the Monitor/Stream/VOD state into the pre-0.11 fields, so an
    /// older build reading this file keeps the levels, and move MIDI
    /// bindings it could not parse out of its way.
    fn mirror_legacy(&mut self) {
        let level = |mix: Option<&MixConfig>, fallback: (f64, bool)| {
            mix.map_or(fallback, |m| (m.volume, m.muted))
        };
        let (mv, mm) = level(self.mix(MixId::MONITOR), (1.0, false));
        let (sv, sm) = level(self.mix(MixId::STREAM), (1.0, false));
        let (vv, vm) = level(self.mix(MixId::VOD), (1.0, false));
        let device = match self.mix(MixId::MONITOR).map(|m| &m.kind) {
            Some(MixKind::Output { device }) => device.clone(),
            _ => None,
        };
        self.legacy_vod_mix_enabled = self.mix(MixId::VOD).is_some();
        self.legacy_master = MasterConfig {
            monitor_device: device,
            monitor_volume: mv,
            stream_volume: sv,
            vod_volume: vv,
            monitor_muted: mm,
            stream_muted: sm,
            vod_muted: vm,
        };
        for ch in &mut self.channels {
            let m = ch.send(MixId::MONITOR);
            let s = ch.send(MixId::STREAM);
            ch.legacy_monitor_volume = m.volume;
            ch.legacy_monitor_muted = m.muted;
            ch.legacy_stream_volume = s.volume;
            ch.legacy_stream_muted = s.muted;
            if let Some(v) = ch.sends.get(&MixId::VOD).copied() {
                ch.legacy_vod_volume = v.volume;
                ch.legacy_vod_muted = v.muted;
            }
        }
        // An older build cannot parse bindings to user-defined mixes; one
        // in `bindings` would make it drop the entire file for defaults.
        for p in &mut self.midi.profiles {
            let (keep, extra) = std::mem::take(&mut p.bindings)
                .into_iter()
                .partition(|b| b.target.legacy_readable());
            p.bindings = keep;
            p.mix_bindings = extra;
        }
        let (keep, extra) = std::mem::take(&mut self.midi.global_bindings)
            .into_iter()
            .partition(|b| b.target.legacy_readable());
        self.midi.global_bindings = keep;
        self.midi.global_mix_bindings = extra;
    }

    pub fn mix(&self, id: MixId) -> Option<&MixConfig> {
        self.mixes.iter().find(|m| m.id == id)
    }

    pub fn mix_mut(&mut self, id: MixId) -> Option<&mut MixConfig> {
        self.mixes.iter_mut().find(|m| m.id == id)
    }

    /// The mixes Simple view shows, in display order.
    pub fn simple_mixes(&self) -> Vec<&MixConfig> {
        self.mixes.iter().filter(|m| m.show_in_simple).collect()
    }

    /// Hardware sink the Monitor mix plays on (`None` = system default).
    pub fn monitor_device(&self) -> Option<String> {
        match self.mix(MixId::MONITOR).map(|m| &m.kind) {
            Some(MixKind::Output { device }) => device.clone(),
            _ => None,
        }
    }

    pub fn set_monitor_device(&mut self, device: Option<String>) {
        if let Some(m) = self.mix_mut(MixId::MONITOR) {
            m.kind = MixKind::Output { device };
        }
    }

    /// Effective volume and mute of one channel's send into a mix as the
    /// audio backend applies it. A microphone mix has no output stage of its
    /// own, so its master level is folded into every send; a hardware-output
    /// mix applies its master on the way to the device instead.
    pub fn send_levels(&self, channel: u64, mix: MixId) -> Option<(f64, bool)> {
        let c = self.channel(channel)?;
        let m = self.mix(mix)?;
        let s = c.send(mix);
        Some(if m.is_output() {
            (s.volume, s.muted)
        } else {
            (s.volume * m.volume, s.muted || m.muted)
        })
    }

    /// Whether a channel's lip-sync delay applies to its send into a mix:
    /// always for microphone mixes (what the audience gets), for
    /// hardware-output mixes only when the channel asks for it.
    pub fn delays_send(&self, channel: u64, mix: MixId) -> bool {
        let (Some(c), Some(m)) = (self.channel(channel), self.mix(mix)) else {
            return false;
        };
        c.delay_ms > 0 && (!m.is_output() || c.delay_output_mixes)
    }

    /// Latency (ms) of the PipeWire loopback carrying a channel's send into
    /// a mix: the base (or monitoring) latency plus its lip-sync delay.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn send_latency_ms(&self, channel: u64, mix: MixId) -> u32 {
        let base = if self.mix(mix).is_some_and(MixConfig::is_output) {
            self.linux_audio.monitoring_latency_ms()
        } else {
            self.linux_audio.loopback_latency_ms
        };
        let delay = if self.delays_send(channel, mix) {
            self.channel(channel).map_or(0, |c| c.delay_ms)
        } else {
            0
        };
        base + delay
    }

    /// Factor applied to a channel's measured peaks for its meter tap: the
    /// Monitor send's gain (on the cubic volume curve) for `PostFader`, 1
    /// otherwise.
    pub fn meter_gain(&self, channel: u64) -> f64 {
        match self.channel(channel).map(|c| c.meter_tap) {
            Some(MeterTap::PostFader) => match self.send_levels(channel, MixId::MONITOR) {
                Some((_, true)) | None => 0.0,
                Some((v, false)) => v.clamp(0.0, 1.0).powi(3),
            },
            _ => 1.0,
        }
    }

    /// Add a mix. Every channel's send into it starts as a copy of its send
    /// into `copy_from`, or muted when there is none. Returns the new id, or
    /// `None` at the mix limit.
    pub fn add_mix(
        &mut self,
        name: &str,
        kind: MixKind,
        color: Option<String>,
        copy_from: Option<MixId>,
    ) -> Option<MixId> {
        if self.mixes.len() >= MAX_MIXES {
            return None;
        }
        let id = MixId(self.next_mix_id);
        self.next_mix_id += 1;
        let color = color.filter(|c| parse_color(Some(c)).is_some()).or_else(|| {
            MIX_COLORS
                .iter()
                .find(|c| !self.mixes.iter().any(|m| m.color.as_deref() == Some(**c)))
                .map(|c| c.to_string())
        });
        let name = name.trim();
        self.mixes.push(MixConfig {
            id,
            name: if name.is_empty() {
                format!("Mix {}", id.0)
            } else {
                name.to_string()
            },
            color,
            kind,
            ..MixConfig::default()
        });
        let source = copy_from.filter(|m| self.mix(*m).is_some());
        for ch in &mut self.channels {
            let send = match source {
                Some(from) => ch.send(from),
                None => SendConfig {
                    volume: 0.75,
                    muted: true,
                },
            };
            ch.sends.insert(id, send);
        }
        Some(id)
    }

    /// Remove a mix (never Monitor or Stream) along with every send into it
    /// and every MIDI binding that drives it.
    pub fn remove_mix(&mut self, id: MixId) -> bool {
        if self.mix(id).is_none_or(MixConfig::permanent) {
            return false;
        }
        self.mixes.retain(|m| m.id != id);
        for ch in &mut self.channels {
            ch.sends.remove(&id);
        }
        self.midi.remove_mix_bindings(id);
        if self.ui.focus_mix == id {
            self.ui.focus_mix = MixId::STREAM;
        }
        true
    }

    /// Channels a new microphone mix called `name` should leave muted: the
    /// ones capturing an app whose name the mix is named after (a "Discord"
    /// mix is Discord's microphone — sending Discord's own audio back into
    /// it would echo everyone).
    pub fn echo_channels(&self, name: &str) -> Vec<u64> {
        let words: Vec<String> = name
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() >= 3 && !w.eq_ignore_ascii_case("mix"))
            .map(str::to_lowercase)
            .collect();
        if words.is_empty() {
            return Vec::new();
        }
        self.channels
            .iter()
            .filter(|c| {
                c.assignment.as_ref().is_some_and(|a| {
                    a.apps().iter().any(|rule| {
                        let rule = rule.to_lowercase();
                        words
                            .iter()
                            .any(|w| app_matches(&rule, w) || rule.contains(w.as_str()))
                    })
                })
            })
            .map(|c| c.id)
            .collect()
    }

    pub fn channel(&self, id: u64) -> Option<&ChannelConfig> {
        self.channels.iter().find(|c| c.id == id)
    }

    pub fn channel_mut(&mut self, id: u64) -> Option<&mut ChannelConfig> {
        self.channels.iter_mut().find(|c| c.id == id)
    }

    /// Template names not yet used by an existing channel.
    pub fn unused_template_names(&self) -> Vec<&'static str> {
        TEMPLATE_NAMES
            .iter()
            .copied()
            .filter(|t| !self.channels.iter().any(|c| c.name == *t))
            .collect()
    }

    /// The channel picking up everything no other channel claims, if any.
    pub fn catch_all_channel(&self) -> Option<&ChannelConfig> {
        self.channels
            .iter()
            .find(|c| matches!(c.assignment, Some(Assignment::CatchAll)))
    }

    /// Add a channel (as a virtual device by default). Returns its id, or
    /// `None` when the channel limit is reached.
    pub fn add_channel(&mut self, name: Option<&str>) -> Option<u64> {
        self.add_channel_with(name, Assignment::Virtual)
    }

    pub fn add_channel_with(
        &mut self,
        name: Option<&str>,
        assignment: Assignment,
    ) -> Option<u64> {
        if self.channels.len() >= MAX_CHANNELS {
            return None;
        }
        let id = self.next_channel_id;
        self.next_channel_id += 1;
        let name = name
            .map(str::to_string)
            .or_else(|| self.unused_template_names().first().map(|s| s.to_string()))
            .unwrap_or_else(|| format!("Channel {id}"));
        // Muted towards the audience/recording until deliberately unmuted,
        // so a fresh channel never leaks audio into a stream or recording.
        let sends = self
            .mixes
            .iter()
            .map(|m| (m.id, SendConfig::fresh(m.id)))
            .collect();
        self.channels.push(ChannelConfig {
            id,
            name,
            assignment: Some(assignment),
            sends,
            ..ChannelConfig::default()
        });
        Some(id)
    }

    pub fn remove_channel(&mut self, id: u64) {
        self.channels.retain(|c| c.id != id || c.permanent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_assignments_survive_the_single_app_format() {
        let legacy: Assignment =
            serde_json::from_str(r#"{"kind":"app","name":"Spotify"}"#).unwrap();
        assert_eq!(
            legacy,
            Assignment::App {
                apps: vec!["Spotify".to_string()]
            }
        );
        let current: Assignment =
            serde_json::from_str(r#"{"kind":"app","apps":["Spotify","Firefox*"]}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&current).unwrap(),
            r#"{"kind":"app","apps":["Spotify","Firefox*"]}"#
        );
        assert_eq!(
            serde_json::from_str::<Assignment>(r#"{"kind":"catch_all"}"#).unwrap(),
            Assignment::CatchAll
        );
    }

    #[test]
    fn pre_mix_list_configs_migrate_their_levels() {
        let legacy = r##"{
            "next_channel_id": 4,
            "channels": [
                {"id": 1, "name": "Microphone", "monitor_volume": 0.2, "monitor_muted": true,
                 "stream_volume": 0.9, "vod_volume": 0.4, "vod_muted": true},
                {"id": 3, "name": "Music", "assignment": {"kind": "app", "apps": ["Spotify"]},
                 "stream_volume": 0.3}
            ],
            "master": {"monitor_device": "alsa_output.usb", "monitor_volume": 0.8,
                       "stream_volume": 0.5, "vod_muted": true},
            "vod_mix_enabled": true,
            "midi": {"profiles": [{"id": 1, "name": "Default", "bindings": [
                {"source": {"device": "APC", "channel": 0, "kind": "cc", "number": 48},
                 "target": {"target": "channel_volume", "id": 3, "mix": "vod"}}
            ]}]}
        }"##;
        let cfg = serde_json::from_str::<Config>(legacy).unwrap().normalized();
        let ids: Vec<MixId> = cfg.mixes.iter().map(|m| m.id).collect();
        assert_eq!(ids, [MixId::MONITOR, MixId::STREAM, MixId::VOD]);
        assert_eq!(cfg.monitor_device().as_deref(), Some("alsa_output.usb"));
        assert_eq!(cfg.mix(MixId::MONITOR).unwrap().volume, 0.8);
        assert_eq!(cfg.mix(MixId::STREAM).unwrap().volume, 0.5);
        assert!(cfg.mix(MixId::VOD).unwrap().muted);
        assert!(cfg.mix(MixId::VOD).unwrap().show_in_simple);
        assert_eq!(cfg.next_mix_id, 3);

        let mic = cfg.channel(1).unwrap();
        assert_eq!(mic.send(MixId::MONITOR), SendConfig { volume: 0.2, muted: true });
        assert_eq!(mic.send(MixId::STREAM).volume, 0.9);
        assert_eq!(mic.send(MixId::VOD), SendConfig { volume: 0.4, muted: true });
        // The stream mix has no output stage: its master folds into sends.
        assert_eq!(cfg.send_levels(3, MixId::STREAM), Some((0.3 * 0.5, false)));
        // ... while the monitor's master is applied on the way out.
        assert_eq!(cfg.send_levels(1, MixId::MONITOR), Some((0.2, true)));
        // Bindings keep pointing at the same mix.
        assert_eq!(
            cfg.midi.profiles[0].bindings[0].target,
            MidiTarget::ChannelVolume { id: 3, mix: MixId::VOD }
        );

        // Written back, the legacy fields still carry the levels.
        let mut out = cfg.clone();
        out.mirror_legacy();
        let json = serde_json::to_value(&out).unwrap();
        assert_eq!(json["vod_mix_enabled"], true);
        assert_eq!(json["master"]["stream_volume"], 0.5);
        assert_eq!(json["channels"][0]["monitor_volume"], 0.2);
        assert_eq!(json["mixes"][2]["id"], "vod");
        // And reading it again changes nothing.
        let again = serde_json::from_value::<Config>(json).unwrap().normalized();
        assert_eq!(again.mixes.len(), 3);
        assert_eq!(again.channel(1).unwrap().send(MixId::VOD).volume, 0.4);
    }

    #[test]
    fn bindings_to_new_mixes_stay_out_of_older_builds_way() {
        let mut cfg = Config::default();
        let discord = cfg.add_mix("Discord Mix", MixKind::VirtualMic, None, None).unwrap();
        let source = |number| MidiSource {
            device: "APC".to_string(),
            channel: 0,
            kind: MidiKind::Cc,
            number,
        };
        cfg.midi.profiles[0].bindings = vec![
            MidiBinding {
                source: source(48),
                target: MidiTarget::ChannelVolume { id: 1, mix: MixId::STREAM },
            },
            MidiBinding {
                source: source(49),
                target: MidiTarget::MasterVolume { mix: discord },
            },
        ];
        let mut out = cfg.clone();
        out.mirror_legacy();
        let json = serde_json::to_value(&out).unwrap();
        // What a pre-0.11 build reads holds only mixes it knows.
        let legacy = &json["midi"]["profiles"][0]["bindings"];
        assert_eq!(legacy.as_array().unwrap().len(), 1);
        assert_eq!(legacy[0]["target"]["mix"], "stream");
        // This build gets both back.
        let again = serde_json::from_value::<Config>(json).unwrap().normalized();
        let targets: Vec<MidiTarget> =
            again.midi.profiles[0].bindings.iter().map(|b| b.target).collect();
        assert_eq!(
            targets,
            [
                MidiTarget::ChannelVolume { id: 1, mix: MixId::STREAM },
                MidiTarget::MasterVolume { mix: discord },
            ]
        );
        assert!(again.midi.profiles[0].mix_bindings.is_empty());
    }

    #[test]
    fn mixes_are_added_and_removed_with_their_sends() {
        let mut cfg = Config::default();
        assert_eq!(cfg.mixes.len(), 2);
        assert!(cfg.mix(MixId::VOD).is_none());
        cfg.channel_mut(1).unwrap().send_mut(MixId::STREAM).muted = false;
        let discord = cfg
            .add_mix("Discord Mix", MixKind::VirtualMic, None, Some(MixId::STREAM))
            .unwrap();
        assert_eq!(discord, MixId(3));
        let mix = cfg.mix(discord).unwrap();
        assert_eq!(mix.short_label(), "Discord");
        assert_eq!(mix.mic_description(), "Crossfade Discord Mix");
        assert!(mix.color.is_some());
        assert!(!cfg.channel(1).unwrap().send(discord).muted);
        let ch = cfg.add_channel(Some("Game")).unwrap();
        assert!(cfg.channel(ch).unwrap().send(discord).muted);
        assert!(!cfg.channel(ch).unwrap().send(MixId::MONITOR).muted);

        // Mix ids are never reused, and the built-in mixes stay.
        assert!(!cfg.remove_mix(MixId::STREAM));
        assert!(cfg.remove_mix(discord));
        assert!(!cfg.channel(1).unwrap().sends.contains_key(&discord));
        let next = cfg.add_mix("", MixKind::Output { device: None }, None, None).unwrap();
        assert_eq!(next, MixId(4));
        assert_eq!(cfg.mix(next).unwrap().name, "Mix 4");
    }

    #[test]
    fn mix_named_after_an_app_mutes_its_channel() {
        let mut cfg = Config::default();
        let voice = cfg
            .add_channel_with(
                Some("Voice Chat"),
                Assignment::App {
                    apps: vec!["discord*".to_string()],
                },
            )
            .unwrap();
        cfg.add_channel_with(
            Some("Music"),
            Assignment::App {
                apps: vec!["Spotify".to_string()],
            },
        );
        assert_eq!(cfg.echo_channels("Discord Mix"), vec![voice]);
        assert!(cfg.echo_channels("Recording").is_empty());
        assert!(cfg.echo_channels("Mix").is_empty());
    }

    #[test]
    fn mix_ids_keep_their_legacy_names() {
        assert_eq!(serde_json::to_string(&MixId::STREAM).unwrap(), r#""stream""#);
        assert_eq!(serde_json::to_string(&MixId(7)).unwrap(), "7");
        assert_eq!(serde_json::from_str::<MixId>(r#""vod""#).unwrap(), MixId::VOD);
        assert_eq!(serde_json::from_str::<MixId>("7").unwrap(), MixId(7));
        let mut sends = BTreeMap::new();
        sends.insert(MixId::MONITOR, SendConfig::default());
        sends.insert(MixId(5), SendConfig::default());
        let json = serde_json::to_string(&sends).unwrap();
        assert!(json.contains(r#""monitor""#) && json.contains(r#""5""#));
        let back: BTreeMap<MixId, SendConfig> = serde_json::from_str(&json).unwrap();
        assert_eq!(back.len(), 2);
    }

    #[test]
    fn configs_without_processing_settings_load_with_defaults() {
        // As written by 0.10/0.11: no latency section, no per-channel
        // conditioning, delay or meter tap.
        let old = r##"{
            "next_channel_id": 4,
            "channels": [
                {"id": 1, "name": "Microphone", "assignment": {"kind": "source", "name": "mic"},
                 "effects": [{"id": 1, "uri": "urn:x", "name": "X", "enabled": true}]},
                {"id": 3, "name": "Music", "assignment": {"kind": "app", "apps": ["Spotify"]}}
            ],
            "mixes": [{"id": "monitor", "kind": {"kind": "output"}},
                      {"id": "stream", "kind": {"kind": "virtual_mic"}}]
        }"##;
        let cfg = serde_json::from_str::<Config>(old).unwrap().normalized();
        assert_eq!(cfg.linux_audio.loopback_latency_ms, DEFAULT_LOOPBACK_LATENCY_MS);
        assert!(!cfg.linux_audio.low_latency_monitoring);
        let mic = cfg.channel(1).unwrap();
        assert_eq!(mic.delay_ms, 0);
        assert_eq!(mic.input_map, InputMap::Stereo);
        assert_eq!(mic.gain_db, 0.0);
        assert_eq!(mic.meter_tap, MeterTap::PostEffects);
        assert!(!mic.effects_bypassed && !mic.invert_phase && !mic.conditioning_active());
        // Its LV2 effect only runs where LV2 chains exist.
        assert_eq!(mic.fx_active(), cfg!(target_os = "linux"));
        // Every loopback keeps the latency it always had.
        assert_eq!(cfg.send_latency_ms(1, MixId::MONITOR), 30);
        assert_eq!(cfg.send_latency_ms(1, MixId::STREAM), 30);
        assert_eq!(cfg.meter_gain(1), 1.0);

        // Written back and read again, the new settings round-trip.
        let mut cfg = cfg;
        {
            let mic = cfg.channel_mut(1).unwrap();
            mic.delay_ms = 9000;
            mic.input_map = InputMap::Left;
            mic.gain_db = 40.0;
            mic.effects_bypassed = true;
            mic.meter_tap = MeterTap::PostFader;
        }
        cfg.linux_audio.loopback_latency_ms = 0;
        let json = serde_json::to_string(&cfg).unwrap();
        let back = serde_json::from_str::<Config>(&json).unwrap().normalized();
        let mic = back.channel(1).unwrap();
        assert_eq!(mic.delay_ms, MAX_DELAY_MS);
        assert_eq!(mic.input_map, InputMap::Left);
        assert_eq!(mic.gain_db, MAX_GAIN_DB);
        assert!(mic.effects_bypassed && !mic.fx_active() && mic.enabled_effects().is_empty());
        assert_eq!(mic.meter_tap, MeterTap::PostFader);
        assert_eq!(back.linux_audio.loopback_latency_ms, MIN_LOOPBACK_LATENCY_MS);
    }

    #[test]
    fn delay_applies_to_microphone_mixes_on_top_of_the_base_latency() {
        let mut cfg = Config::default();
        cfg.linux_audio.loopback_latency_ms = 40;
        cfg.channel_mut(1).unwrap().delay_ms = 200;
        assert_eq!(cfg.send_latency_ms(1, MixId::STREAM), 240);
        assert_eq!(cfg.send_latency_ms(1, MixId::MONITOR), 40);
        assert_eq!(cfg.send_latency_ms(2, MixId::STREAM), 40);
        cfg.channel_mut(1).unwrap().delay_output_mixes = true;
        assert_eq!(cfg.send_latency_ms(1, MixId::MONITOR), 240);
        // Low-latency monitoring only lowers the path to hardware outputs.
        cfg.channel_mut(1).unwrap().delay_output_mixes = false;
        cfg.linux_audio.low_latency_monitoring = true;
        assert_eq!(cfg.send_latency_ms(1, MixId::MONITOR), LOW_LATENCY_MS);
        assert_eq!(cfg.send_latency_ms(1, MixId::STREAM), 240);
        cfg.linux_audio.loopback_latency_ms = 5;
        assert_eq!(cfg.linux_audio.monitoring_latency_ms(), 5);
    }

    #[test]
    fn lane_gains_combine_gain_balance_and_polarity() {
        let mut ch = ChannelConfig::default();
        assert_eq!(ch.lane_gains(), [1.0, 1.0]);
        ch.balance = 0.5;
        assert_eq!(ch.lane_gains(), [0.5, 1.0]);
        ch.balance = -1.0;
        assert_eq!(ch.lane_gains(), [1.0, 0.0]);
        ch.balance = 0.0;
        ch.gain_db = 20.0;
        ch.invert_phase = true;
        let [l, r] = ch.lane_gains();
        assert!((l + 10.0).abs() < 1e-9 && (r + 10.0).abs() < 1e-9);
        assert!(ch.conditioning_active());

        let mut cfg = Config::default();
        cfg.channel_mut(1).unwrap().meter_tap = MeterTap::PostFader;
        cfg.channel_mut(1).unwrap().send_mut(MixId::MONITOR).volume = 0.5;
        assert_eq!(cfg.meter_gain(1), 0.125);
        cfg.channel_mut(1).unwrap().send_mut(MixId::MONITOR).muted = true;
        assert_eq!(cfg.meter_gain(1), 0.0);
    }

    #[test]
    fn rules_match_case_insensitively_with_wildcards() {
        assert!(app_matches("Firefox", "firefox"));
        assert!(app_matches("Firefox*", "Firefox Nightly"));
        assert!(app_matches("*chrom*", "Google Chrome"));
        assert!(app_matches("a?c", "ABC"));
        assert!(app_matches("*", "anything"));
        assert!(!app_matches("Firefox", "Firefox Nightly"));
        assert!(!app_matches("*fox", "Firefox Nightly"));
        assert!(!app_matches("a?c", "ac"));
    }
}
