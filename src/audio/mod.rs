//! Audio routing. The platform backend is chosen at compile time; both
//! expose the same `AudioManager` API to the UI:
//!
//! - Linux (`pulse.rs`): PipeWire through the PulseAudio client API, running
//!   entirely on the GTK main loop.
//! - Windows (`wasapi/`): a WASAPI mixing engine on a real-time thread,
//!   feeding the Crossfade virtual audio driver (`driver/`).

#[cfg(target_os = "linux")]
mod pulse;
#[cfg(target_os = "linux")]
pub use pulse::PulseManager as AudioManager;

#[cfg(windows)]
mod wasapi;
#[cfg(windows)]
pub use wasapi::WasapiManager as AudioManager;
#[cfg(windows)]
pub use wasapi::probe_vst;

/// Stable identifier of one mix bus. The three mixes Crossfade always had
/// keep fixed ids — Monitor 0, Stream 1, VOD 2 — so configs, MIDI bindings
/// and D-Bus clients written before mixes became user-defined keep working:
/// those ids also (de)serialize as their old names "monitor" / "stream" /
/// "vod"; every other mix as its number.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct MixId(pub u32);

impl MixId {
    pub const MONITOR: MixId = MixId(0);
    pub const STREAM: MixId = MixId(1);
    pub const VOD: MixId = MixId(2);

    /// The serde/D-Bus key: "monitor" | "stream" | "vod" for the built-in
    /// ids, the decimal id otherwise.
    pub fn key(self) -> String {
        match self {
            MixId::MONITOR => "monitor".to_string(),
            MixId::STREAM => "stream".to_string(),
            MixId::VOD => "vod".to_string(),
            MixId(n) => n.to_string(),
        }
    }

    /// Parse a key as produced by [`MixId::key`].
    pub fn from_key(key: &str) -> Option<MixId> {
        match key {
            "monitor" => Some(MixId::MONITOR),
            "stream" => Some(MixId::STREAM),
            "vod" => Some(MixId::VOD),
            _ => key.parse().ok().map(MixId),
        }
    }
}

impl serde::Serialize for MixId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match *self {
            MixId::MONITOR | MixId::STREAM | MixId::VOD => s.serialize_str(&self.key()),
            MixId(n) => s.serialize_u32(n),
        }
    }
}

impl<'de> serde::Deserialize<'de> for MixId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = MixId;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a mix name or id")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<MixId, E> {
                MixId::from_key(v).ok_or_else(|| E::custom(format!("unknown mix {v:?}")))
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<MixId, E> {
                u32::try_from(v)
                    .map(MixId)
                    .map_err(|_| E::custom("mix id out of range"))
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<MixId, E> {
                u32::try_from(v)
                    .map(MixId)
                    .map_err(|_| E::custom("mix id out of range"))
            }
        }
        d.deserialize_any(Visitor)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum LevelTarget {
    Channel(u64),
    /// A mix bus (what it delivers, before the output's master level on
    /// hardware-output mixes).
    Mix(MixId),
}

#[derive(Clone, Debug)]
pub enum AudioEvent {
    /// Connected and the mix buses exist.
    Ready,
    Failed(String),
    DevicesChanged,
    /// Peak levels per channel (one entry for mono, two for stereo).
    Level(LevelTarget, Vec<f64>),
    /// A channel's VST rack finished (re)loading; parameter info changed.
    VstChanged(u64),
    /// VST parameters were edited from a plugin's own window and written
    /// into the config: (channel, [(plugin cfg_id, param index, value)]).
    /// The config should be persisted and open dialog sliders updated.
    VstParams(u64, Vec<(u64, u32, f64)>),
}

#[derive(Clone, Debug)]
pub struct SourceEntry {
    pub name: String,
    pub description: String,
    pub is_monitor: bool,
    /// Current device volume in percent (avg across channels).
    pub volume: f64,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub channels: u8,
    /// Server-side index, for matching capture streams to their device.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub index: u32,
    /// Owning sound card, for same-card checks against sinks.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub card: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct SinkEntry {
    pub name: String,
    pub description: String,
    /// Current device volume in percent (avg across channels).
    pub volume: f64,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub channels: u8,
    /// Owning sound card, for same-card checks against sources.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub card: Option<u32>,
    /// `volume` is the device's own. False when it is only computed in
    /// software, as in a card's "Digital Stereo (IEC958)" profile: the
    /// device's own level is something else then.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub hw_volume: bool,
}

/// Does this device name/description belong to an Elgato Wave XLR?
pub(crate) fn is_wave_xlr(name: &str, description: &str) -> bool {
    let n = name.to_ascii_lowercase();
    description.contains("Wave XLR") || n.contains("wave_xlr") || n.contains("wave-xlr")
}

/// Does this device belong to any Elgato Wave USB interface (Wave XLR,
/// Wave:1, Wave:3, Wave Neo)? Descriptions read "Elgato Wave 3 Mono", names
/// "alsa_input.usb-Elgato_Systems_Elgato_Wave_3_…".
pub(crate) fn is_elgato_wave(name: &str, description: &str) -> bool {
    let n = name.to_ascii_lowercase();
    description.contains("Elgato Wave") || n.contains("elgato_wave") || n.contains("elgato-wave")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wave_device_matching() {
        let wave3 = (
            "alsa_input.usb-Elgato_Systems_Elgato_Wave_3_0000000000-00.mono-fallback",
            "Elgato Wave 3 Mono",
        );
        let xlr = (
            "alsa_output.usb-Elgato_Systems_Elgato_Wave_XLR_0000000000-00.analog-stereo",
            "Elgato Wave XLR Analog Stereo",
        );
        let other = ("alsa_output.pci-0000_00_1f.3.analog-stereo", "Built-in Audio");

        assert!(is_elgato_wave(wave3.0, wave3.1));
        assert!(is_elgato_wave(xlr.0, xlr.1));
        assert!(!is_elgato_wave(other.0, other.1));

        assert!(is_wave_xlr(xlr.0, xlr.1));
        assert!(!is_wave_xlr(wave3.0, wave3.1));
    }
}
