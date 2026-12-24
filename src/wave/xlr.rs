//! Settings the original Elgato Wave XLR (`0fd9:007d`) only takes over its
//! own USB protocol: mute, Clipguard, 48V phantom power, the headphone
//! jack's mic/PC mix and the low impedance mode. Gain and headphone volume
//! are ordinary device volumes and go through the audio server.
//!
//! The settings live in one 34-byte block, read and written whole with class
//! requests. They are addressed to the vendor interface no driver binds, so
//! audio keeps running. Every write starts from a fresh read and carries all
//! bytes this module doesn't know. See `microphone-usb.md` for the layout and
//! where it comes from; other Wave models use other layouts and are never
//! touched.
//!
//! Requests can block on a stuck device, so `Session` runs them on a worker
//! thread that lives as long as the settings dialog.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use super::probe::{self, ELGATO_VID};
use super::usb::{CtrlTransfer, USBDEVFS_CLAIMINTERFACE, USBDEVFS_CONTROL, UsbFs};

/// The only model with this block layout that Crossfade drives.
const PRODUCT_ID: u16 = 0x007d;
/// The vendor-specific interface ("Elgato Wave XLR Controls").
const INTERFACE: u8 = 3;
const CLASS_VENDOR: u8 = 0xff;

const REQUEST_TYPE_READ: u8 = 0xa1;
const REQUEST_TYPE_WRITE: u8 = 0x21;
const REQUEST_READ: u8 = 0x85;
const REQUEST_WRITE: u8 = 0x05;
const BLOCK_CONFIG: u16 = 0;
/// Entity 0x33, addressed through `INTERFACE`.
const INDEX: u16 = 0x3300 | INTERFACE as u16;
const TIMEOUT_MS: u32 = 500;

const BLOCK_LEN: usize = 34;
const OFF_MUTE: usize = 4;
const OFF_CLIPGUARD: usize = 5;
const OFF_PHANTOM: usize = 6;
/// Percent of microphone in the headphones, little-endian, 1/256 steps.
const OFF_MIX: usize = 12;
const OFF_LOW_IMPEDANCE: usize = 33;

type Block = [u8; BLOCK_LEN];

/// How often an open session picks up changes made on the device.
const POLL: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub muted: bool,
    pub clipguard: bool,
    pub phantom: bool,
    /// Headphone jack: 0 = computer only, 100 = microphone only.
    pub mic_mix: f64,
    pub low_impedance: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    Muted(bool),
    Clipguard(bool),
    Phantom(bool),
    MicMix(f64),
    LowImpedance(bool),
}

fn decode(b: &Block) -> Settings {
    Settings {
        muted: b[OFF_MUTE] != 0,
        clipguard: b[OFF_CLIPGUARD] != 0,
        phantom: b[OFF_PHANTOM] != 0,
        mic_mix: f64::from(u16::from_le_bytes([b[OFF_MIX], b[OFF_MIX + 1]])) / 256.0,
        low_impedance: b[OFF_LOW_IMPEDANCE] != 0,
    }
}

fn patch(b: &mut Block, change: Change) {
    match change {
        Change::Muted(on) => b[OFF_MUTE] = on.into(),
        Change::Clipguard(on) => b[OFF_CLIPGUARD] = on.into(),
        Change::Phantom(on) => b[OFF_PHANTOM] = on.into(),
        Change::MicMix(percent) => {
            let raw = (percent.clamp(0.0, 100.0) * 256.0).round() as u16;
            b[OFF_MIX..OFF_MIX + 2].copy_from_slice(&raw.to_le_bytes());
        }
        Change::LowImpedance(on) => b[OFF_LOW_IMPEDANCE] = on.into(),
    }
}

/// The two transfers this module needs, so it can be tested without a device.
trait Transport {
    /// Read the settings block into `buf`; returns the length answered.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn write(&mut self, block: &Block) -> io::Result<()>;
}

/// Read the block. Firmware that answers another length has another layout.
fn read_block(t: &mut impl Transport) -> io::Result<Block> {
    // One byte more than expected, so a longer block doesn't pass as ours.
    let mut buf = [0u8; BLOCK_LEN + 1];
    let n = t.read(&mut buf)?;
    if n != BLOCK_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected settings block of {n} bytes"),
        ));
    }
    let mut block = [0u8; BLOCK_LEN];
    block.copy_from_slice(&buf[..BLOCK_LEN]);
    Ok(block)
}

/// Apply `changes` (may be empty) and return what the device then reports.
fn exchange(t: &mut impl Transport, changes: &[Change]) -> io::Result<Settings> {
    let before = read_block(t)?;
    let mut block = before;
    for c in changes {
        patch(&mut block, *c);
    }
    if block == before {
        return Ok(decode(&before));
    }
    t.write(&block)?;
    Ok(decode(&read_block(t)?))
}

/// usbfs node of the first connected Wave XLR. Only reads sysfs.
fn find_in(sys_root: &Path) -> Option<PathBuf> {
    let mut ports: Vec<String> = fs::read_dir(sys_root)
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| probe::is_port_name(n))
        .collect();
    ports.sort();
    ports.into_iter().find_map(|port| {
        let dev = probe::read_usb_device(sys_root, &port)?;
        (dev.vendor_id == ELGATO_VID
            && dev.product_id == PRODUCT_ID
            && dev
                .interfaces
                .iter()
                .any(|i| i.number == INTERFACE && i.class == CLASS_VENDOR))
        .then(|| dev.node())
    })
}

/// Is a Wave XLR with these settings connected?
pub fn connected() -> bool {
    find_in(Path::new(probe::SYS_USB_DEVICES)).is_some()
}

/// An open device with the settings interface claimed (until dropped).
struct Device(fs::File);

impl Device {
    fn open() -> io::Result<Self> {
        let node = find_in(Path::new(probe::SYS_USB_DEVICES))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "not connected"))?;
        let file = fs::OpenOptions::new().read(true).write(true).open(node)?;
        let mut iface = libc::c_uint::from(INTERFACE);
        UsbFs::ioctl(&file, USBDEVFS_CLAIMINTERFACE, (&raw mut iface).cast())?;
        Ok(Self(file))
    }

    fn control(&self, request_type: u8, request: u8, data: &mut [u8]) -> io::Result<usize> {
        let mut req = CtrlTransfer {
            request_type,
            request,
            value: BLOCK_CONFIG,
            index: INDEX,
            length: data.len() as u16,
            timeout: TIMEOUT_MS,
            data: data.as_mut_ptr().cast(),
        };
        UsbFs::ioctl(&self.0, USBDEVFS_CONTROL, (&raw mut req).cast())
    }
}

impl Transport for Device {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.control(REQUEST_TYPE_READ, REQUEST_READ, buf)
    }

    fn write(&mut self, block: &Block) -> io::Result<()> {
        let mut data = *block;
        let n = self.control(REQUEST_TYPE_WRITE, REQUEST_WRITE, &mut data)?;
        if n != BLOCK_LEN {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short write"));
        }
        Ok(())
    }
}

fn describe(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(libc::EBUSY) => "Another app is controlling the Wave XLR.".to_string(),
        Some(libc::EACCES | libc::EPERM) => {
            "Crossfade has no permission to access the Wave XLR over USB.".to_string()
        }
        _ if e.kind() == io::ErrorKind::NotFound => "The Wave XLR is not connected.".to_string(),
        _ => format!("The Wave XLR’s settings are not available: {e}"),
    }
}

/// Settings exchanged with the device on a worker thread, which ends when the
/// session is dropped.
pub struct Session {
    changes: Sender<(u64, Change)>,
    updates: Receiver<(u64, Result<Settings, String>)>,
    sent: u64,
}

impl Session {
    pub fn start() -> Self {
        let (changes, change_rx) = mpsc::channel();
        let (update_tx, updates) = mpsc::channel();
        std::thread::spawn(move || {
            // The device is opened per exchange: other tools get their turn,
            // and a replugged one is simply found again.
            run(&change_rx, &update_tx, POLL, |changes| {
                exchange(&mut Device::open()?, changes)
            });
        });
        Self {
            changes,
            updates,
            sent: 0,
        }
    }

    pub fn set(&mut self, change: Change) {
        self.sent += 1;
        let _ = self.changes.send((self.sent, change));
    }

    /// The newest state since the last call, or why there is none. States
    /// from before the last `set` are skipped: showing one would make the
    /// control the user just moved jump back.
    pub fn poll(&self) -> Option<Result<Settings, String>> {
        self.updates
            .try_iter()
            .filter(|(applied, _)| *applied == self.sent)
            .last()
            .map(|(_, r)| r)
    }
}

fn run(
    changes: &Receiver<(u64, Change)>,
    updates: &Sender<(u64, Result<Settings, String>)>,
    poll: Duration,
    mut exchange: impl FnMut(&[Change]) -> io::Result<Settings>,
) {
    let mut applied = 0;
    let mut pending = Vec::new();
    loop {
        let result = exchange(&pending).map_err(|e| describe(&e));
        pending.clear();
        if updates.send((applied, result)).is_err() {
            return;
        }
        match changes.recv_timeout(poll) {
            // Take everything queued (a dragged slider) in one write.
            Ok(first) => {
                for (seq, change) in std::iter::once(first).chain(changes.try_iter()) {
                    applied = seq;
                    pending.push(change);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::probe::tests::{FakeTree, add_device, add_interface};
    use super::*;

    struct Fake {
        block: Vec<u8>,
        writes: Vec<Block>,
    }

    impl Fake {
        /// Every byte distinct, so a lost one shows.
        fn new(len: usize) -> Self {
            let mut block: Vec<u8> = (0..len).map(|i| 0x80 + i as u8).collect();
            for off in [OFF_MUTE, OFF_CLIPGUARD, OFF_PHANTOM, OFF_LOW_IMPEDANCE] {
                if let Some(b) = block.get_mut(off) {
                    *b = 0;
                }
            }
            block[OFF_MIX] = 0;
            block[OFF_MIX + 1] = 0;
            Self {
                block,
                writes: Vec::new(),
            }
        }
    }

    impl Transport for Fake {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.block.len());
            buf[..n].copy_from_slice(&self.block[..n]);
            Ok(n)
        }

        fn write(&mut self, block: &Block) -> io::Result<()> {
            self.block = block.to_vec();
            self.writes.push(*block);
            Ok(())
        }
    }

    #[test]
    fn each_change_touches_only_its_own_bytes() {
        let cases: [(Change, &[(usize, u8)]); 5] = [
            (Change::Muted(true), &[(4, 1)]),
            (Change::Clipguard(true), &[(5, 1)]),
            (Change::Phantom(true), &[(6, 1)]),
            (Change::MicMix(50.5), &[(12, 0x80), (13, 50)]),
            (Change::LowImpedance(true), &[(33, 1)]),
        ];
        for (change, bytes) in cases {
            let mut dev = Fake::new(BLOCK_LEN);
            let mut want = dev.block.clone();
            for (off, value) in bytes {
                want[*off] = *value;
            }
            exchange(&mut dev, &[change]).unwrap();
            assert_eq!(dev.block, want, "{change:?}");
            assert_eq!(dev.writes.len(), 1);
        }
    }

    #[test]
    fn reports_what_the_device_holds() {
        let mut dev = Fake::new(BLOCK_LEN);
        let s = exchange(&mut dev, &[Change::MicMix(140.0), Change::Clipguard(true)]).unwrap();
        assert_eq!(
            s,
            Settings {
                muted: false,
                clipguard: true,
                phantom: false,
                mic_mix: 100.0,
                low_impedance: false,
            }
        );
    }

    #[test]
    fn polling_and_repeated_values_never_write() {
        let mut dev = Fake::new(BLOCK_LEN);
        exchange(&mut dev, &[]).unwrap();
        exchange(&mut dev, &[Change::Phantom(false)]).unwrap();
        assert!(dev.writes.is_empty());
    }

    #[test]
    fn a_block_of_another_length_is_never_written() {
        // 29 bytes: old firmware. 64: the XLR Dock.
        for len in [16, 29, 64] {
            let mut dev = Fake::new(len);
            assert!(exchange(&mut dev, &[Change::Muted(true)]).is_err());
            assert!(dev.writes.is_empty());
        }
    }

    #[test]
    fn finds_only_the_original_wave_xlr() {
        let t = FakeTree::new("xlr-find");
        let sys = t.0.join("sys");
        add_device(&t, "3-1", "0070", "Elgato Wave:3", 4);
        add_interface(&t, "3-1", 3, "ff", "f0", "00");
        add_device(&t, "3-2", "00b6", "Elgato Wave XLR MK.2", 5);
        add_interface(&t, "3-2", 3, "ff", "f0", "00");
        assert_eq!(find_in(&sys), None);
        add_device(&t, "3-4.1", "007d", "Elgato Wave XLR", 22);
        // Without the settings interface there is nothing to talk to.
        assert_eq!(find_in(&sys), None);
        add_interface(&t, "3-4.1", 3, "ff", "f0", "00");
        assert_eq!(find_in(&sys), Some(PathBuf::from("/dev/bus/usb/003/022")));
    }

    #[test]
    fn a_session_skips_states_older_than_the_last_change() {
        let (changes, change_rx) = mpsc::channel();
        let (update_tx, updates) = mpsc::channel();
        let mut session = Session {
            changes,
            updates,
            sent: 0,
        };
        let state = |muted| Settings {
            muted,
            clipguard: false,
            phantom: false,
            mic_mix: 0.0,
            low_impedance: false,
        };
        update_tx.send((0, Ok(state(false)))).unwrap();
        session.set(Change::Muted(true));
        assert_eq!(session.poll(), None);

        let worker = std::thread::spawn(move || {
            let mut dev = Fake::new(BLOCK_LEN);
            run(&change_rx, &update_tx, Duration::from_millis(1), |c| {
                exchange(&mut dev, c)
            });
            dev.writes.len()
        });
        let got = loop {
            if let Some(r) = session.poll() {
                break r.unwrap();
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(got.muted);
        // Closing the dialog ends the worker.
        drop(session);
        assert_eq!(worker.join().unwrap(), 1);
    }

    /// Read-only check against a connected Wave XLR:
    /// `cargo test reads_a_real_wave_xlr -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a Wave XLR"]
    fn reads_a_real_wave_xlr() {
        let settings = exchange(&mut Device::open().unwrap(), &[]).unwrap();
        println!("{settings:?}");
    }
}
