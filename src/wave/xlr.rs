//! Settings the original Elgato Wave XLR (`0fd9:007d`) only takes over its
//! own USB protocol: mute, Clipguard, 48V phantom power, the headphone
//! jack's mic/PC mix and the low impedance mode. It also has the real gain
//! and headphone level, dial included. Those are ordinary device volumes and
//! set through the audio server, except for the headphones while the card's
//! profile only gives them a software volume.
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
/// Starts with the API version (major, minor), which decides the layout.
const BLOCK_VERSION: u16 = 0x0a;
/// Entity 0x33, addressed through `INTERFACE`.
const INDEX: u16 = 0x3300 | INTERFACE as u16;
const TIMEOUT_MS: u32 = 500;

const BLOCK_LEN: usize = 34;
/// Little-endian, 1/256 dB.
const OFF_GAIN: usize = 0;
const OFF_MUTE: usize = 4;
const OFF_CLIPGUARD: usize = 5;
const OFF_PHANTOM: usize = 6;
/// Little-endian, signed, 1/256 dB.
const OFF_HEADPHONES: usize = 9;
/// Percent of microphone in the headphones, little-endian, 1/256 steps.
const OFF_MIX: usize = 12;
/// What the dial controls and the LED ring shows.
const OFF_DIAL: usize = 14;
const OFF_LOW_IMPEDANCE: usize = 33;

type Block = [u8; BLOCK_LEN];

/// Does this API version use the layout above? Known tables: 1.2 (29 bytes),
/// 1.3 and 1.4 (34 bytes, this one), 1.7 (split up differently). Wave Link
/// takes the newest table not above the device's version, so 1.5 and 1.6
/// count as 1.4.
fn known_api(major: u8, minor: u8) -> bool {
    major == 1 && (3..=6).contains(&minor)
}

pub const MAX_GAIN_DB: f64 = 75.0;
pub const MIN_HEADPHONE_DB: f64 = -60.0;

/// How often an open session picks up changes made on the device.
const POLL: Duration = Duration::from_millis(500);

/// What the dial controls; pressing it goes through them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dial {
    Gain,
    Headphones,
    /// The headphones' mic/computer mix, or something unknown.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub dial: Dial,
    /// Microphone gain, 0 to `MAX_GAIN_DB`.
    pub gain_db: f64,
    /// Level of the headphone jack, `MIN_HEADPHONE_DB` to 0; -128 when the
    /// dial is turned all the way down.
    pub headphone_db: f64,
    pub muted: bool,
    pub clipguard: bool,
    pub phantom: bool,
    /// Headphone jack: 0 = computer only, 100 = microphone only.
    pub mic_mix: f64,
    pub low_impedance: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    HeadphoneDb(f64),
    Muted(bool),
    Clipguard(bool),
    Phantom(bool),
    MicMix(f64),
    LowImpedance(bool),
}

fn decode(b: &Block) -> Settings {
    Settings {
        gain_db: f64::from(u16::from_le_bytes([b[OFF_GAIN], b[OFF_GAIN + 1]])) / 256.0,
        headphone_db: f64::from(i16::from_le_bytes([b[OFF_HEADPHONES], b[OFF_HEADPHONES + 1]]))
            / 256.0,
        muted: b[OFF_MUTE] != 0,
        clipguard: b[OFF_CLIPGUARD] != 0,
        phantom: b[OFF_PHANTOM] != 0,
        mic_mix: f64::from(u16::from_le_bytes([b[OFF_MIX], b[OFF_MIX + 1]])) / 256.0,
        low_impedance: b[OFF_LOW_IMPEDANCE] != 0,
        dial: match b[OFF_DIAL] {
            1 => Dial::Gain,
            2 => Dial::Headphones,
            _ => Dial::Other,
        },
    }
}

fn patch(b: &mut Block, change: Change) {
    match change {
        Change::HeadphoneDb(db) => {
            // In the driver's steps of 0.5 dB; the bottom is off, as on the dial.
            let raw = match db {
                db if db <= MIN_HEADPHONE_DB => i16::MIN,
                db => ((db.min(0.0) * 2.0).round() * 128.0) as i16,
            };
            b[OFF_HEADPHONES..OFF_HEADPHONES + 2].copy_from_slice(&raw.to_le_bytes());
        }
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
    /// Read the start of `block` into `buf`; returns the length answered.
    fn read(&mut self, block: u16, buf: &mut [u8]) -> io::Result<usize>;
    fn write(&mut self, block: &Block) -> io::Result<()>;
}

fn read_full(t: &mut impl Transport, block: u16, buf: &mut [u8]) -> io::Result<()> {
    let n = t.read(block, buf)?;
    if n != buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("short answer of {n} bytes"),
        ));
    }
    Ok(())
}

/// The device's API version. The block's length can't stand in for it: the
/// firmware answers as many bytes as it is asked for.
fn read_api(t: &mut impl Transport) -> io::Result<(u8, u8)> {
    let mut v = [0u8; 2];
    read_full(t, BLOCK_VERSION, &mut v)?;
    Ok((v[0], v[1]))
}

/// Read the settings block, if the firmware uses the known layout.
fn read_block(t: &mut impl Transport) -> io::Result<Block> {
    let (major, minor) = read_api(t)?;
    if !known_api(major, minor) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("its firmware uses an unknown version ({major}.{minor})"),
        ));
    }
    let mut block = [0u8; BLOCK_LEN];
    read_full(t, BLOCK_CONFIG, &mut block)?;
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

/// The connected Wave XLR's usbfs node; a replug or restart changes it.
pub fn find() -> Option<PathBuf> {
    find_in(Path::new(probe::SYS_USB_DEVICES))
}

/// Write the stored headphone level to a device that just appeared: the
/// kernel's driver sets its own whenever it binds.
pub fn restore_headphones(db: f64) {
    std::thread::spawn(move || {
        let r = Device::open().and_then(|mut d| exchange(&mut d, &[Change::HeadphoneDb(db)]));
        if let Err(e) = r {
            eprintln!("gleem-crossfade: could not restore the Wave XLR's headphone volume: {e}");
        }
    });
}

/// An open device with the settings interface claimed (until dropped).
struct Device(fs::File);

impl Device {
    fn open() -> io::Result<Self> {
        let node = find()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "not connected"))?;
        let file = fs::OpenOptions::new().read(true).write(true).open(node)?;
        let mut iface = libc::c_uint::from(INTERFACE);
        UsbFs::ioctl(&file, USBDEVFS_CLAIMINTERFACE, (&raw mut iface).cast())?;
        Ok(Self(file))
    }

    fn control(
        &self,
        request_type: u8,
        request: u8,
        block: u16,
        data: &mut [u8],
    ) -> io::Result<usize> {
        let mut req = CtrlTransfer {
            request_type,
            request,
            value: block,
            index: INDEX,
            length: data.len() as u16,
            timeout: TIMEOUT_MS,
            data: data.as_mut_ptr().cast(),
        };
        UsbFs::ioctl(&self.0, USBDEVFS_CONTROL, (&raw mut req).cast())
    }
}

impl Transport for Device {
    fn read(&mut self, block: u16, buf: &mut [u8]) -> io::Result<usize> {
        self.control(REQUEST_TYPE_READ, REQUEST_READ, block, buf)
    }

    fn write(&mut self, block: &Block) -> io::Result<()> {
        let mut data = *block;
        let n = self.control(REQUEST_TYPE_WRITE, REQUEST_WRITE, BLOCK_CONFIG, &mut data)?;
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
        api: [u8; 2],
        /// Bytes answered at most, for a device that cuts a reply short.
        limit: usize,
        block: Vec<u8>,
        writes: Vec<Block>,
    }

    impl Fake {
        /// Every byte distinct, so a lost one shows.
        fn new() -> Self {
            let mut block: Vec<u8> = (0..BLOCK_LEN).map(|i| 0x80 + i as u8).collect();
            for off in [OFF_MUTE, OFF_CLIPGUARD, OFF_PHANTOM, OFF_LOW_IMPEDANCE] {
                block[off] = 0;
            }
            block[OFF_MIX] = 0;
            block[OFF_MIX + 1] = 0;
            Self {
                api: [1, 4],
                limit: usize::MAX,
                block,
                writes: Vec::new(),
            }
        }
    }

    impl Transport for Fake {
        /// Like the real one, answers any length asked for.
        fn read(&mut self, block: u16, buf: &mut [u8]) -> io::Result<usize> {
            let data: &[u8] = match block {
                BLOCK_CONFIG => &self.block,
                BLOCK_VERSION => &self.api,
                other => panic!("read of block {other:#x}"),
            };
            for (i, b) in buf.iter_mut().enumerate() {
                *b = data.get(i).copied().unwrap_or(0);
            }
            Ok(buf.len().min(self.limit))
        }

        fn write(&mut self, block: &Block) -> io::Result<()> {
            self.block = block.to_vec();
            self.writes.push(*block);
            Ok(())
        }
    }

    #[test]
    fn each_change_touches_only_its_own_bytes() {
        let cases: [(Change, &[(usize, u8)]); 6] = [
            (Change::HeadphoneDb(-23.6), &[(9, 0x80), (10, 0xe8)]),
            (Change::Muted(true), &[(4, 1)]),
            (Change::Clipguard(true), &[(5, 1)]),
            (Change::Phantom(true), &[(6, 1)]),
            (Change::MicMix(50.5), &[(12, 0x80), (13, 50)]),
            (Change::LowImpedance(true), &[(33, 1)]),
        ];
        for (change, bytes) in cases {
            let mut dev = Fake::new();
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
        let mut dev = Fake::new();
        dev.block[OFF_DIAL] = 1;
        dev.block[..2].copy_from_slice(&[0x80, 0x37]);
        let changes = [
            Change::MicMix(140.0),
            Change::Clipguard(true),
            Change::HeadphoneDb(-90.0),
        ];
        let s = exchange(&mut dev, &changes).unwrap();
        assert_eq!(
            s,
            Settings {
                dial: Dial::Gain,
                gain_db: 55.5,
                headphone_db: -128.0,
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
        let mut dev = Fake::new();
        exchange(&mut dev, &[]).unwrap();
        exchange(&mut dev, &[Change::Phantom(false)]).unwrap();
        assert!(dev.writes.is_empty());
    }

    #[test]
    fn unknown_layouts_and_short_answers_are_never_written() {
        for (api, limit) in [
            ([1, 2], usize::MAX),
            ([1, 7], usize::MAX),
            ([5, 3], usize::MAX),
            ([1, 4], 16),
            ([1, 4], 0),
        ] {
            let mut dev = Fake { api, limit, ..Fake::new() };
            assert!(exchange(&mut dev, &[Change::Muted(true)]).is_err(), "{api:?}");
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
            dial: Dial::Gain,
            gain_db: 0.0,
            headphone_db: 0.0,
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
            let mut dev = Fake::new();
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
        let mut dev = Device::open().unwrap();
        println!("API version: {:?}", read_api(&mut dev).unwrap());
        println!("{:02x?}", read_block(&mut dev).unwrap());
        println!("{:?}", exchange(&mut dev, &[]).unwrap());
    }

    /// Changes every setting of a connected Wave XLR except phantom power
    /// (it can damage what is plugged in) and puts the old ones back. Mutes
    /// the microphone for a moment. Only run it on your own device:
    /// `cargo test writes_a_real_wave_xlr -- --ignored --nocapture`
    #[test]
    #[ignore = "changes the settings of a real Wave XLR"]
    fn writes_a_real_wave_xlr() {
        const SETTLE: Duration = Duration::from_millis(400);
        let mut dev = Device::open().unwrap();
        let before = read_block(&mut dev).unwrap();
        let old = decode(&before);
        let changes = [
            // Only ever quieter: someone may be listening.
            Change::HeadphoneDb(old.headphone_db - 6.0),
            Change::Clipguard(!old.clipguard),
            Change::MicMix(50.0),
            Change::MicMix(37.0),
            Change::MicMix(100.0),
            Change::LowImpedance(!old.low_impedance),
            Change::Muted(!old.muted),
        ];
        // Failures are collected, so the settings are always put back.
        let mut failures = Vec::new();
        for change in changes {
            let mut want = before;
            patch(&mut want, change);
            let result = exchange(&mut dev, &[change]).and_then(|_| {
                std::thread::sleep(SETTLE);
                read_block(&mut dev)
            });
            match result {
                Ok(got) if got == want => println!("{change:?}: ok"),
                Ok(got) => failures.push(format!("{change:?}: {got:02x?}, want {want:02x?}")),
                Err(e) => failures.push(format!("{change:?}: {e}")),
            }
            if let Err(e) = dev.write(&before) {
                failures.push(format!("restoring after {change:?}: {e}"));
            }
            std::thread::sleep(SETTLE);
        }
        let after = read_block(&mut dev).unwrap();
        println!("restored: {}", after == before);
        assert!(failures.is_empty(), "{failures:#?}");
        assert_eq!(after, before);

        // The same through the worker the dialog uses.
        drop(dev);
        let mut session = Session::start();
        for on in [!old.clipguard, old.clipguard] {
            session.set(Change::Clipguard(on));
            let start = std::time::Instant::now();
            let got = loop {
                if let Some(r) = session.poll() {
                    break r.unwrap();
                }
                assert!(start.elapsed() < Duration::from_secs(5), "no answer");
                std::thread::sleep(Duration::from_millis(10));
            };
            println!("session clipguard {on}: {:?} after {:?}", got.clipguard, start.elapsed());
            assert_eq!(got.clipguard, on);
        }
    }
}
