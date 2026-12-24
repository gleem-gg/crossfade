//! Read-only view of connected Elgato Wave interfaces: their USB identity
//! from sysfs and their ALSA position counters from procfs.
//!
//! Runs on a worker thread (see `ui::wave_watchdog`): reading a PCM's
//! status file takes locks inside the sound driver, which a wedged device
//! can hold for a long time. Every path is taken relative to a root so the
//! tests can point it at a fake tree.

use std::fs;
use std::path::{Path, PathBuf};

pub const SYS_USB_DEVICES: &str = "/sys/bus/usb/devices";
pub const PROC_ASOUND: &str = "/proc/asound";

/// Elgato's USB vendor id (shared with Stream Decks, capture cards, …).
pub const ELGATO_VID: u16 = 0x0fd9;

/// USB interface class "application specific", subclass "firmware upgrade"
/// (DFU 1.1). Protocol 1 is the runtime interface a working device exposes,
/// protocol 2 the interface of a device sitting in its bootloader.
const CLASS_APP_SPECIFIC: u8 = 0xfe;
const SUBCLASS_DFU: u8 = 0x01;
const PROTOCOL_DFU_RUNTIME: u8 = 0x01;
const PROTOCOL_DFU_MODE: u8 = 0x02;
const CLASS_AUDIO: u8 = 0x01;

/// ALSA PCM runtime state, as printed in `/proc/asound/cardN/pcmXY/sub0/status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcmState {
    Open,
    Setup,
    Prepared,
    Running,
    Xrun,
    Draining,
    Paused,
    Suspended,
    Disconnected,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcmStatus {
    /// The card has no PCM of this direction (or it could not be read).
    Absent,
    /// Nobody has the PCM open.
    Closed,
    Open { state: PcmState, hw_ptr: u64 },
}

/// One connected Elgato Wave and the state of its first capture and
/// playback PCM.
#[derive(Clone, Debug, PartialEq)]
pub struct WaveDevice {
    /// sysfs name of the USB port ("3-1"); stays the same across the
    /// re-enumerations of a firmware restart.
    pub port: String,
    pub product_id: u16,
    /// Product string ("Elgato Wave XLR"), for messages.
    pub name: String,
    /// Number of the DFU runtime interface, if the device has one: only
    /// then can its firmware be restarted without a replug.
    pub dfu_interface: Option<u8>,
    /// ALSA card index.
    pub card: Option<u32>,
    pub capture: PcmStatus,
    pub playback: PcmStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interface {
    pub number: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    /// ALSA card bound to this interface (`<iface>/sound/cardN`).
    pub card: Option<u32>,
}

/// What sysfs says about the USB device on one port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbIdentity {
    pub vendor_id: u16,
    pub product_id: u16,
    pub product: String,
    pub busnum: u32,
    pub devnum: u32,
    pub interfaces: Vec<Interface>,
}

impl UsbIdentity {
    /// usbfs node of the device.
    pub fn node(&self) -> PathBuf {
        PathBuf::from(format!(
            "/dev/bus/usb/{:03}/{:03}",
            self.busnum, self.devnum
        ))
    }

    pub fn dfu_runtime_interface(&self) -> Option<u8> {
        self.interfaces
            .iter()
            .find(|i| {
                i.class == CLASS_APP_SPECIFIC
                    && i.subclass == SUBCLASS_DFU
                    && i.protocol == PROTOCOL_DFU_RUNTIME
            })
            .map(|i| i.number)
    }

    /// The device is in its DFU bootloader.
    pub fn in_dfu_mode(&self) -> bool {
        self.interfaces.iter().any(|i| {
            i.class == CLASS_APP_SPECIFIC
                && i.subclass == SUBCLASS_DFU
                && i.protocol == PROTOCOL_DFU_MODE
        })
    }

    /// An Elgato Wave audio interface (Wave XLR, Wave:1, Wave:3, Wave Neo):
    /// Elgato's vendor id, "Wave" in the product string and an audio
    /// interface. The product check keeps Elgato's other audio devices
    /// (capture cards) out.
    pub fn is_wave(&self) -> bool {
        self.vendor_id == ELGATO_VID
            && self.product.contains("Wave")
            && self.interfaces.iter().any(|i| i.class == CLASS_AUDIO)
    }

    fn card(&self) -> Option<u32> {
        self.interfaces.iter().find_map(|i| i.card)
    }
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn read_hex<T: TryFrom<u32>>(path: &Path) -> Option<T> {
    u32::from_str_radix(&read_trimmed(path)?, 16)
        .ok()
        .and_then(|v| T::try_from(v).ok())
}

fn read_dec(path: &Path) -> Option<u32> {
    read_trimmed(path)?.parse().ok()
}

/// A USB device's port names in sysfs ("3-1", "1-4.2"): everything that is
/// neither a root hub ("usb3") nor an interface ("3-1:1.0").
pub(super) fn is_port_name(name: &str) -> bool {
    !name.contains(':') && !name.starts_with("usb") && name.contains('-')
}

/// The device on `port`, read from `sys_root` (normally `SYS_USB_DEVICES`).
pub fn read_usb_device(sys_root: &Path, port: &str) -> Option<UsbIdentity> {
    let dir = sys_root.join(port);
    let vendor_id = read_hex(&dir.join("idVendor"))?;
    let product_id = read_hex(&dir.join("idProduct"))?;
    let busnum = read_dec(&dir.join("busnum"))?;
    let devnum = read_dec(&dir.join("devnum"))?;
    let product = read_trimmed(&dir.join("product")).unwrap_or_default();
    let mut interfaces = Vec::new();
    let prefix = format!("{port}:");
    if let Ok(entries) = fs::read_dir(sys_root) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with(&prefix) {
                continue;
            }
            let idir = sys_root.join(&name);
            let (Some(number), Some(class), Some(subclass), Some(protocol)) = (
                read_hex(&idir.join("bInterfaceNumber")),
                read_hex(&idir.join("bInterfaceClass")),
                read_hex(&idir.join("bInterfaceSubClass")),
                read_hex(&idir.join("bInterfaceProtocol")),
            ) else {
                continue;
            };
            let card = fs::read_dir(idir.join("sound")).ok().and_then(|it| {
                it.flatten().find_map(|c| {
                    c.file_name()
                        .to_str()
                        .and_then(|n| n.strip_prefix("card"))
                        .and_then(|n| n.parse().ok())
                })
            });
            interfaces.push(Interface {
                number,
                class,
                subclass,
                protocol,
                card,
            });
        }
    }
    interfaces.sort_by_key(|i| i.number);
    Some(UsbIdentity {
        vendor_id,
        product_id,
        product,
        busnum,
        devnum,
        interfaces,
    })
}

/// Parse a PCM substream's status file.
pub fn parse_status(text: &str) -> PcmStatus {
    let text = text.trim();
    if text.is_empty() {
        return PcmStatus::Absent;
    }
    if text == "closed" {
        return PcmStatus::Closed;
    }
    let mut state = None;
    let mut hw_ptr = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "state" => state = Some(parse_state(value.trim())),
            "hw_ptr" => hw_ptr = value.trim().parse().ok(),
            _ => {}
        }
    }
    match state {
        Some(state) => PcmStatus::Open {
            state,
            hw_ptr: hw_ptr.unwrap_or(0),
        },
        None => PcmStatus::Absent,
    }
}

fn parse_state(s: &str) -> PcmState {
    match s {
        "OPEN" => PcmState::Open,
        "SETUP" => PcmState::Setup,
        "PREPARED" => PcmState::Prepared,
        "RUNNING" => PcmState::Running,
        "XRUN" => PcmState::Xrun,
        "DRAINING" => PcmState::Draining,
        "PAUSED" => PcmState::Paused,
        "SUSPENDED" => PcmState::Suspended,
        "DISCONNECTED" => PcmState::Disconnected,
        _ => PcmState::Unknown,
    }
}

/// Status of the card's lowest-numbered PCM of one direction (`'c'` for
/// capture, `'p'` for playback).
fn read_pcm(proc_root: &Path, card: u32, dir: char) -> PcmStatus {
    let card_dir = proc_root.join(format!("card{card}"));
    let Ok(entries) = fs::read_dir(&card_dir) else {
        return PcmStatus::Absent;
    };
    let device = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_prefix("pcm")?
                .strip_suffix(dir)?
                .parse::<u32>()
                .ok()
        })
        .min();
    let Some(device) = device else {
        return PcmStatus::Absent;
    };
    match fs::read_to_string(card_dir.join(format!("pcm{device}{dir}/sub0/status"))) {
        Ok(text) => parse_status(&text),
        Err(_) => PcmStatus::Absent,
    }
}

/// Every connected Elgato Wave with its PCM states.
pub fn scan(sys_root: &Path, proc_root: &Path) -> Vec<WaveDevice> {
    let Ok(entries) = fs::read_dir(sys_root) else {
        return Vec::new();
    };
    let mut ports: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| is_port_name(n))
        .collect();
    ports.sort();
    let mut out = Vec::new();
    for port in ports {
        // Cheap pre-filter before reading the interfaces.
        if read_hex::<u16>(&sys_root.join(&port).join("idVendor")) != Some(ELGATO_VID) {
            continue;
        }
        let Some(dev) = read_usb_device(sys_root, &port) else {
            continue;
        };
        if !dev.is_wave() {
            continue;
        }
        let card = dev.card();
        let (capture, playback) = match card {
            Some(c) => (read_pcm(proc_root, c, 'c'), read_pcm(proc_root, c, 'p')),
            None => (PcmStatus::Absent, PcmStatus::Absent),
        };
        out.push(WaveDevice {
            dfu_interface: dev.dfu_runtime_interface(),
            name: if dev.product.is_empty() {
                "Elgato Wave".to_string()
            } else {
                dev.product.clone()
            },
            product_id: dev.product_id,
            port,
            card,
            capture,
            playback,
        });
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A throwaway directory tree under the system temp dir.
    pub struct FakeTree(pub PathBuf);

    impl FakeTree {
        pub fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "crossfade-wave-test-{tag}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        pub fn write(&self, rel: &str, content: &str) {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }

        pub fn mkdir(&self, rel: &str) {
            fs::create_dir_all(self.0.join(rel)).unwrap();
        }
    }

    impl Drop for FakeTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub fn add_device(t: &FakeTree, port: &str, pid: &str, product: &str, dev: u32) {
        t.write(&format!("sys/{port}/idVendor"), "0fd9\n");
        t.write(&format!("sys/{port}/idProduct"), &format!("{pid}\n"));
        t.write(&format!("sys/{port}/busnum"), "3\n");
        t.write(&format!("sys/{port}/devnum"), &format!("{dev}\n"));
        t.write(&format!("sys/{port}/product"), &format!("{product}\n"));
    }

    pub fn add_interface(t: &FakeTree, port: &str, n: u8, class: &str, sub: &str, proto: &str) {
        let base = format!("sys/{port}:1.{n}");
        t.write(&format!("{base}/bInterfaceNumber"), &format!("{n:02x}\n"));
        t.write(&format!("{base}/bInterfaceClass"), &format!("{class}\n"));
        t.write(&format!("{base}/bInterfaceSubClass"), &format!("{sub}\n"));
        t.write(&format!("{base}/bInterfaceProtocol"), &format!("{proto}\n"));
    }

    const RUNNING: &str = "state: RUNNING\nowner_pid   : 8084\ntrigger_time: 23164.6\n\
                           tstamp      : 44466.0\ndelay       : 151\navail       : 151\n\
                           avail_max   : 791\n-----\nhw_ptr      : 1022452887\n\
                           appl_ptr    : 1022452736\n";

    #[test]
    fn parses_pcm_status_files() {
        assert_eq!(parse_status("closed\n"), PcmStatus::Closed);
        assert_eq!(
            parse_status(RUNNING),
            PcmStatus::Open {
                state: PcmState::Running,
                hw_ptr: 1022452887
            }
        );
        assert_eq!(
            parse_status("state: XRUN\nowner_pid   : 1\n-----\nhw_ptr      : 27408\n"),
            PcmStatus::Open {
                state: PcmState::Xrun,
                hw_ptr: 27408
            }
        );
        // SETUP has no position block at all.
        assert_eq!(
            parse_status("state: SETUP\nowner_pid   : 1\n"),
            PcmStatus::Open {
                state: PcmState::Setup,
                hw_ptr: 0
            }
        );
        assert_eq!(parse_status(""), PcmStatus::Absent);
    }

    #[test]
    fn scan_finds_waves_with_their_card_and_dfu_interface() {
        let t = FakeTree::new("scan");
        // The Wave XLR: audio interfaces 0-3, DFU runtime interface 4.
        add_device(&t, "3-1", "007d", "Elgato Wave XLR", 2);
        add_interface(&t, "3-1", 0, "01", "01", "20");
        add_interface(&t, "3-1", 1, "01", "02", "20");
        add_interface(&t, "3-1", 4, "fe", "01", "01");
        t.mkdir("sys/3-1:1.0/sound/card5");
        t.write("proc/card5/pcm0c/sub0/status", RUNNING);
        t.write("proc/card5/pcm0p/sub0/status", "closed\n");
        // A Stream Deck: Elgato, but no audio.
        add_device(&t, "3-4.2", "0084", "Stream Deck Plus", 6);
        add_interface(&t, "3-4.2", 0, "03", "00", "00");
        // Something else entirely.
        t.write("sys/1-5/idVendor", "046d\n");
        t.mkdir("sys/usb3");

        let found = scan(&t.0.join("sys"), &t.0.join("proc"));
        assert_eq!(found.len(), 1);
        let w = &found[0];
        assert_eq!(w.port, "3-1");
        assert_eq!(w.product_id, 0x007d);
        assert_eq!(w.name, "Elgato Wave XLR");
        assert_eq!(w.dfu_interface, Some(4));
        assert_eq!(w.card, Some(5));
        assert_eq!(
            w.capture,
            PcmStatus::Open {
                state: PcmState::Running,
                hw_ptr: 1022452887
            }
        );
        assert_eq!(w.playback, PcmStatus::Closed);

        let id = read_usb_device(&t.0.join("sys"), "3-1").unwrap();
        assert_eq!(id.node(), PathBuf::from("/dev/bus/usb/003/002"));
        assert!(!id.in_dfu_mode());
    }

    #[test]
    fn recognizes_the_bootloader() {
        let t = FakeTree::new("bootloader");
        add_device(&t, "3-1", "007e", "Elgato USB Bootloader", 10);
        add_interface(&t, "3-1", 0, "fe", "01", "02");
        let id = read_usb_device(&t.0.join("sys"), "3-1").unwrap();
        assert!(id.in_dfu_mode());
        assert!(!id.is_wave());
        assert_eq!(id.dfu_runtime_interface(), None);
        assert!(scan(&t.0.join("sys"), &t.0.join("proc")).is_empty());
    }
}
