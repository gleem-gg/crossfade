//! Blue Yeti microphones (Linux): finding one and driving the controls only
//! its ALSA mixer has — the sidetone (the mic's own zero-latency loopback to
//! its headphone jack) and the mute of its USB audio chip.
//!
//! That is not the mute button on the mic (checked on a `046d:0ab7`): the
//! button and its light are a second mute before the chip. Pressing it changes
//! no mixer element and sends no HID report, so it can't be read or set. Both
//! have to be off for sound to get through.
//!
//! Gain and headphone volume are ordinary device volumes, so those go through
//! the audio server, which also remembers them. The classic Yeti's polar
//! pattern isn't reachable over USB: its HID interface only reports keys. The
//! Yeti X and Yeti GX take more settings over Logitech's HID++ (on the Yeti X
//! that includes the pattern), which isn't implemented; `microphone-usb.md`
//! has what is known.
//!
//! The meaning of the mixer elements and some of the device ids come from
//! https://github.com/JackRozells/blueyeti-linux (MIT).

use std::fs;
use std::path::Path;

use alsa::Round;
use alsa::mixer::{MilliBel, Mixer, Selem, SelemChannelId, SelemId};

/// (vendor, product) of the known models. Ones missing here are still found
/// by the "Yeti" in their product name.
const KNOWN_IDS: &[(u16, u16)] = &[
    (0xb58e, 0x9e84), // Yeti
    (0xb58e, 0x0005), // Yeti Nano
    (0x046d, 0x0ab7), // Yeti (Logitech; calls itself just "Blue Microphones")
    (0x046d, 0x0ab1), // Yeti Nano (Logitech)
    (0x046d, 0x0aaf), // Yeti X (Logitech)
    (0x046d, 0x0afc), // Yeti GX (Logitech)
    // Listed by blueyeti-linux, which could not confirm them.
    (0xb58e, 0x9e82), // Yeti Nano
    (0xb58e, 0x9e8b), // Yeti X
    (0xb58e, 0x9e8c), // Yeti X
    (0x046d, 0x0abe), // Yeti X (Logitech)
];

/// Simple mixer elements whose playback side is the sidetone.
const SIDETONE_ELEMENTS: &[&str] = &["Mic", "Sidetone"];

/// A connected Yeti.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Yeti {
    /// ALSA card index.
    pub card: u32,
    /// USB bus/device number ("003/018"); a replug changes it.
    pub usb_address: String,
    /// "usb-<vendor>_<product>", as it appears in the server's device names.
    stem: String,
}

impl Yeti {
    /// Does this PipeWire device name ("alsa_input.usb-Generic_Blue_…")
    /// belong to this mic?
    pub fn owns(&self, device: &str) -> bool {
        device
            .split_once('.')
            .is_some_and(|(_, rest)| rest.starts_with(&self.stem))
    }
}

fn parse_usb_id(text: &str) -> Option<(u16, u16)> {
    let (vid, pid) = text.trim().split_once(':')?;
    Some((
        u16::from_str_radix(vid, 16).ok()?,
        u16::from_str_radix(pid, 16).ok()?,
    ))
}

/// udev's spelling of a USB string inside a device name.
fn udev_name(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join("_")
}

fn is_yeti(id: (u16, u16), product: &str) -> bool {
    KNOWN_IDS.contains(&id) || product.to_ascii_lowercase().contains("yeti")
}

/// The first connected Yeti. Only reads procfs and sysfs, never the device.
pub fn find() -> Option<Yeti> {
    find_in(Path::new("/proc/asound"), Path::new("/sys/class/sound"))
}

fn find_in(proc_root: &Path, sys_root: &Path) -> Option<Yeti> {
    let mut cards: Vec<u32> = fs::read_dir(proc_root)
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_prefix("card")?.parse().ok())
        .collect();
    cards.sort_unstable();
    cards.into_iter().find_map(|card| {
        let dir = proc_root.join(format!("card{card}"));
        // Only USB cards have these two.
        let id = parse_usb_id(&fs::read_to_string(dir.join("usbid")).ok()?)?;
        let usb_address = fs::read_to_string(dir.join("usbbus")).ok()?.trim().to_string();
        // The card hangs off a USB interface; the strings are on the device.
        let usb = fs::canonicalize(sys_root.join(format!("card{card}/device"))).ok()?;
        let usb = usb.parent()?;
        let product = fs::read_to_string(usb.join("product")).unwrap_or_default();
        if !is_yeti(id, &product) {
            return None;
        }
        let vendor = fs::read_to_string(usb.join("manufacturer")).unwrap_or_default();
        Some(Yeti {
            card,
            usb_address,
            stem: format!("usb-{}_{}", udev_name(&vendor), udev_name(&product)),
        })
    })
}

/// What the mic's own mixer currently says. `None` = the model lacks it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct State {
    pub sidetone: Option<bool>,
    pub sidetone_db: Option<f64>,
    pub muted: Option<bool>,
}

/// An open mixer on a Yeti's card.
pub struct Controls {
    mixer: Mixer,
}

const CH: SelemChannelId = SelemChannelId::FrontLeft;

impl Controls {
    pub fn open(yeti: &Yeti) -> alsa::Result<Self> {
        Ok(Self {
            mixer: Mixer::new(&format!("hw:{}", yeti.card), true)?,
        })
    }

    /// Pick up changes made elsewhere (the mic's buttons, alsamixer). Fails
    /// once the mic is gone.
    pub fn refresh(&self) -> alsa::Result<()> {
        self.mixer.handle_events().map(|_| ())
    }

    fn sidetone(&self) -> Option<Selem<'_>> {
        SIDETONE_ELEMENTS
            .iter()
            .filter_map(|n| self.mixer.find_selem(&SelemId::new(n, 0)))
            .find(|e| e.has_playback_switch() || e.has_playback_volume())
    }

    fn capture(&self) -> Option<Selem<'_>> {
        self.mixer
            .find_selem(&SelemId::new("Mic", 0))
            .filter(|e| e.has_capture_switch() || e.has_capture_volume())
    }

    pub fn state(&self) -> State {
        let sidetone = self.sidetone();
        let sidetone = sidetone.as_ref();
        State {
            sidetone: sidetone
                .filter(|e| e.has_playback_switch())
                .and_then(|e| e.get_playback_switch(CH).ok())
                .map(|v| v != 0),
            sidetone_db: sidetone
                .filter(|e| e.has_playback_volume())
                .and_then(|e| e.get_playback_vol_db(CH).ok())
                .map(|v| f64::from(v.to_db())),
            muted: self
                .capture()
                .filter(|e| e.has_capture_switch())
                .and_then(|e| e.get_capture_switch(CH).ok())
                .map(|v| v == 0),
        }
    }

    /// Lowest and highest sidetone level, in dB.
    pub fn sidetone_range(&self) -> Option<(f64, f64)> {
        let (min, max) = self
            .sidetone()
            .filter(|e| e.has_playback_volume())?
            .get_playback_db_range();
        (min.0 < max.0).then(|| (f64::from(min.to_db()), f64::from(max.to_db())))
    }

    /// The hardware's highest recording gain in dB: what the audio server
    /// calls 100 %.
    pub fn max_gain_db(&self) -> Option<f64> {
        let (min, max) = self
            .capture()
            .filter(|e| e.has_capture_volume())?
            .get_capture_db_range();
        (min.0 < max.0).then(|| f64::from(max.to_db()))
    }

    pub fn set_sidetone(&self, on: bool) -> alsa::Result<()> {
        match self.sidetone().filter(|e| e.has_playback_switch()) {
            Some(e) => e.set_playback_switch_all(i32::from(on)),
            None => Ok(()),
        }
    }

    /// Set the sidetone level; the mic only has steps, so it lands on the one
    /// at or below `db`.
    pub fn set_sidetone_db(&self, db: f64) -> alsa::Result<()> {
        match self.sidetone().filter(|e| e.has_playback_volume()) {
            Some(e) => e.set_playback_db_all(MilliBel((db * 100.0).round() as i64), Round::Floor),
            None => Ok(()),
        }
    }

    /// The USB audio chip's mute, not the button on the mic.
    pub fn set_muted(&self, muted: bool) -> alsa::Result<()> {
        match self.capture().filter(|e| e.has_capture_switch()) {
            Some(e) => e.set_capture_switch_all(i32::from(!muted)),
            None => Ok(()),
        }
    }
}

/// Write the stored sidetone settings to a mic that just appeared, on a
/// short-lived thread: a USB control request to a stuck device can block for
/// seconds. The level goes first so switching on never blasts the old one.
pub fn restore(yeti: Yeti, sidetone: Option<bool>, sidetone_db: Option<f64>) {
    if sidetone.is_none() && sidetone_db.is_none() {
        return;
    }
    std::thread::spawn(move || {
        let r = Controls::open(&yeti).and_then(|c| {
            if let Some(db) = sidetone_db {
                c.set_sidetone_db(db)?;
            }
            sidetone.map_or(Ok(()), |on| c.set_sidetone(on))
        });
        if let Err(e) = r {
            eprintln!("gleem-crossfade: could not restore the Blue Yeti's sidetone: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_models() {
        assert_eq!(parse_usb_id("046d:0ab7\n"), Some((0x046d, 0x0ab7)));
        assert_eq!(parse_usb_id("nonsense"), None);
        assert!(is_yeti((0x046d, 0x0ab7), "Blue Microphones"));
        assert!(is_yeti((0x046d, 0x0aaf), ""));
        assert!(is_yeti((0xb58e, 0x0001), "Yeti Stereo Microphone"));
        // Logitech's G733 headset and Blue's Snowball are not Yetis.
        assert!(!is_yeti((0x046d, 0x0ab5), "G733 Gaming Headset"));
        assert!(!is_yeti((0x0d8c, 0x0005), "Blue Snowball"));
    }

    #[test]
    fn finds_the_card_and_its_devices() {
        let tmp = tempfile::tempdir().unwrap();
        let (proc_root, sys_root) = (tmp.path().join("asound"), tmp.path().join("class"));
        let card = |n: u32, id: &str, vendor: &str, product: &str| {
            let p = proc_root.join(format!("card{n}"));
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("usbid"), id).unwrap();
            fs::write(p.join("usbbus"), format!("003/01{n}\n")).unwrap();
            let usb = tmp.path().join(format!("usb{n}"));
            fs::create_dir_all(usb.join("if0")).unwrap();
            fs::write(usb.join("manufacturer"), vendor).unwrap();
            fs::write(usb.join("product"), product).unwrap();
            let s = sys_root.join(format!("card{n}"));
            fs::create_dir_all(&s).unwrap();
            std::os::unix::fs::symlink(usb.join("if0"), s.join("device")).unwrap();
        };
        // An onboard card has no USB id.
        fs::create_dir_all(proc_root.join("card0")).unwrap();
        card(1, "0fd9:007d", "Elgato Systems\n", "Elgato Wave XLR\n");
        assert_eq!(find_in(&proc_root, &sys_root), None);

        card(2, "046d:0ab7", "Generic\n", "Blue Microphones\n");
        let yeti = find_in(&proc_root, &sys_root).unwrap();
        assert_eq!((yeti.card, yeti.usb_address.as_str()), (2, "003/012"));
        assert!(yeti.owns("alsa_input.usb-Generic_Blue_Microphones_LT_1-00.analog-stereo"));
        assert!(yeti.owns("alsa_output.usb-Generic_Blue_Microphones_LT_1-00.analog-stereo"));
        assert!(!yeti.owns("alsa_input.usb-Elgato_Systems_Elgato_Wave_XLR_D-00.mono-fallback"));
    }
}
