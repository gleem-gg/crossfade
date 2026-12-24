//! Firmware restart of a wedged Elgato Wave over plain usbfs ioctls (no
//! libusb): optionally a USB reset of the runtime device (revives a dead
//! control endpoint), then DFU_DETACH to its DFU runtime interface, which
//! reboots it into its bootloader, then a USB reset of the bootloader,
//! which boots the main firmware again. Nothing is ever written to the
//! device: no DFU download/upload, only DETACH and resets.
//!
//! The device nodes are covered by systemd's uaccess ACL (also in bootloader
//! mode), so this works as the logged-in user. Every call here blocks (a
//! reset can wait seconds behind a stuck control request), so it runs on a
//! worker thread.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::probe::{self, ELGATO_VID};

/// `wDetachTimeOut` sent with DFU_DETACH, and the control transfer timeout.
const DETACH_TIMEOUT_MS: u16 = 1000;
/// How long the runtime device may take to re-enumerate after a reset.
const RESET_WAIT: Duration = Duration::from_secs(5);
/// How long the bootloader may take to appear after DFU_DETACH.
const BOOTLOADER_WAIT: Duration = Duration::from_secs(5);
/// How long the runtime firmware may take to come back from the bootloader.
const RETURN_WAIT: Duration = Duration::from_secs(10);
/// How long a freshly enumerated device's node may stay inaccessible: udev
/// grants the logged-in user access only after the node exists (observed:
/// the bootloader's node was still root-only 0.4 s after it appeared).
const OPEN_WAIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(100);

/// The device currently enumerated on a port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbNode {
    pub vendor_id: u16,
    pub product_id: u16,
    pub node: PathBuf,
    pub dfu_runtime: Option<u8>,
    pub dfu_mode: bool,
}

/// The USB operations the restart needs, so the sequence can be tested
/// against a simulated device.
pub trait UsbBus {
    fn device_at(&mut self, port: &str) -> Option<UsbNode>;
    fn reset(&mut self, node: &Path) -> io::Result<()>;
    fn dfu_detach(&mut self, node: &Path, interface: u8) -> io::Result<()>;
    fn sleep(&mut self, d: Duration);
}

#[derive(Debug)]
pub enum RestartError {
    /// No Elgato device with the expected product id on the port.
    NotFound,
    /// The device has no DFU runtime interface.
    NoDfu,
    Io(&'static str, io::Error),
    /// DFU_DETACH was sent but no bootloader appeared.
    NoBootloader,
    /// The bootloader was reset but the device did not come back.
    NotBack { in_bootloader: bool },
}

impl std::fmt::Display for RestartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RestartError::NotFound => write!(f, "device not found"),
            RestartError::NoDfu => write!(f, "device has no DFU runtime interface"),
            RestartError::Io(step, e) => write!(f, "{step}: {e}"),
            RestartError::NoBootloader => write!(f, "the bootloader did not appear"),
            RestartError::NotBack { in_bootloader: true } => {
                write!(f, "the device stayed in its bootloader")
            }
            RestartError::NotBack { in_bootloader: false } => {
                write!(f, "the device did not come back")
            }
        }
    }
}

fn is_runtime(d: &UsbNode, pid: u16) -> bool {
    d.vendor_id == ELGATO_VID && d.product_id == pid && !d.dfu_mode
}

fn is_bootloader(d: &UsbNode) -> bool {
    d.vendor_id == ELGATO_VID && d.dfu_mode
}

/// Poll `port` until `want` matches the device on it or `timeout` passes.
fn wait_for(
    bus: &mut impl UsbBus,
    port: &str,
    timeout: Duration,
    want: impl Fn(&UsbNode) -> bool,
) -> Option<UsbNode> {
    let mut waited = Duration::ZERO;
    loop {
        if let Some(d) = bus.device_at(port).filter(|d| want(d)) {
            return Some(d);
        }
        if waited >= timeout {
            return None;
        }
        bus.sleep(POLL);
        waited += POLL;
    }
}

/// A reset that makes the device re-enumerate under another identity
/// (bootloader → runtime) reports ENODEV: that is success.
fn reset_ok(r: io::Result<()>) -> io::Result<()> {
    match r {
        Err(e) if e.raw_os_error() == Some(libc::ENODEV) => Ok(()),
        r => r,
    }
}

/// A "Will Detach" device may drop off the bus before acknowledging.
fn detach_ok(r: io::Result<()>) -> io::Result<()> {
    match r {
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::ENODEV | libc::EPIPE | libc::EPROTO | libc::ESHUTDOWN)
            ) =>
        {
            Ok(())
        }
        r => r,
    }
}

/// Reset the runtime device and wait for it to re-enumerate.
fn reset_runtime(
    bus: &mut impl UsbBus,
    port: &str,
    pid: u16,
    node: &Path,
    log: &mut dyn FnMut(&str),
) -> Result<UsbNode, RestartError> {
    reset_ok(bus.reset(node)).map_err(|e| RestartError::Io("USB reset", e))?;
    log("USB reset of the device done");
    wait_for(bus, port, RESET_WAIT, |d| is_runtime(d, pid)).ok_or(RestartError::NotFound)
}

/// Restart the firmware of the Elgato device with product id `pid` on
/// `port`. `reset_first` resets the device before DFU_DETACH (needed when
/// its control endpoint stopped answering); a detach that times out falls
/// back to that on its own. Returns once the device is back as `pid`.
pub fn restart_firmware(
    bus: &mut impl UsbBus,
    port: &str,
    pid: u16,
    reset_first: bool,
    log: &mut dyn FnMut(&str),
) -> Result<(), RestartError> {
    let mut dev = bus
        .device_at(port)
        .filter(|d| is_runtime(d, pid))
        .ok_or(RestartError::NotFound)?;
    if dev.dfu_runtime.is_none() {
        return Err(RestartError::NoDfu);
    }
    let mut was_reset = false;
    if reset_first {
        dev = reset_runtime(bus, port, pid, &dev.node.clone(), log)?;
        was_reset = true;
    }
    let interface = dev.dfu_runtime.ok_or(RestartError::NoDfu)?;
    match detach_ok(bus.dfu_detach(&dev.node, interface)) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::ETIMEDOUT) && !was_reset => {
            log("DFU_DETACH timed out; resetting the device first");
            dev = reset_runtime(bus, port, pid, &dev.node.clone(), log)?;
            let interface = dev.dfu_runtime.ok_or(RestartError::NoDfu)?;
            detach_ok(bus.dfu_detach(&dev.node, interface))
                .map_err(|e| RestartError::Io("DFU_DETACH", e))?;
        }
        Err(e) => return Err(RestartError::Io("DFU_DETACH", e)),
    }
    log("DFU_DETACH sent");
    let boot = wait_for(bus, port, BOOTLOADER_WAIT, is_bootloader).ok_or(RestartError::NoBootloader)?;
    log("bootloader appeared");
    reset_ok(bus.reset(&boot.node)).map_err(|e| RestartError::Io("bootloader reset", e))?;
    log("USB reset of the bootloader done");
    match wait_for(bus, port, RETURN_WAIT, |d| is_runtime(d, pid)) {
        Some(_) => {
            log("device is back");
            Ok(())
        }
        None => Err(RestartError::NotBack {
            in_bootloader: bus.device_at(port).is_some_and(|d| is_bootloader(&d)),
        }),
    }
}

// ---- The real thing: usbfs ioctls ------------------------------------------

/// `struct usbdevfs_ctrltransfer` from <linux/usbdevice_fs.h>.
#[repr(C)]
pub(super) struct CtrlTransfer {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
    pub timeout: u32,
    pub data: *mut libc::c_void,
}

const fn ioc(dir: u32, nr: u32, size: usize) -> u32 {
    (dir << 30) | ((size as u32) << 16) | ((b'U' as u32) << 8) | nr
}

/// `_IO('U', 20)`
const USBDEVFS_RESET: u32 = ioc(0, 20, 0);
/// `_IOWR('U', 0, struct usbdevfs_ctrltransfer)`
pub(super) const USBDEVFS_CONTROL: u32 = ioc(3, 0, std::mem::size_of::<CtrlTransfer>());
/// `_IOR('U', 15, unsigned int)`
pub(super) const USBDEVFS_CLAIMINTERFACE: u32 = ioc(2, 15, std::mem::size_of::<libc::c_uint>());

/// DFU class request DETACH, host-to-device, class, recipient interface.
const DFU_DETACH: u8 = 0x00;
const REQ_CLASS_INTERFACE_OUT: u8 = 0x21;

/// The system's usbfs, found through sysfs.
pub struct UsbFs;

impl UsbFs {
    /// Open a device node, waiting out udev: right after enumeration the
    /// node can exist before the user has been granted access to it.
    fn open(node: &Path) -> io::Result<std::fs::File> {
        let start = std::time::Instant::now();
        loop {
            match std::fs::OpenOptions::new().read(true).write(true).open(node) {
                Err(e)
                    if e.kind() == io::ErrorKind::PermissionDenied
                        && start.elapsed() < OPEN_WAIT =>
                {
                    std::thread::sleep(POLL);
                }
                r => return r,
            }
        }
    }

    /// Returns the ioctl's result: for CONTROL, the bytes transferred.
    pub(super) fn ioctl(
        file: &std::fs::File,
        request: u32,
        arg: *mut libc::c_void,
    ) -> io::Result<usize> {
        use std::os::fd::AsRawFd;
        // SAFETY: `request` is a usbfs ioctl whose argument is unused
        // (RESET), a live `CtrlTransfer` (CONTROL) or a live `c_uint`
        // interface number (CLAIMINTERFACE), each correctly laid out.
        let r = unsafe { libc::ioctl(file.as_raw_fd(), request as _, arg) };
        usize::try_from(r).map_err(|_| io::Error::last_os_error())
    }
}

impl UsbBus for UsbFs {
    fn device_at(&mut self, port: &str) -> Option<UsbNode> {
        let id = probe::read_usb_device(Path::new(probe::SYS_USB_DEVICES), port)?;
        let node = id.node();
        node.exists().then(|| UsbNode {
            vendor_id: id.vendor_id,
            product_id: id.product_id,
            dfu_runtime: id.dfu_runtime_interface(),
            dfu_mode: id.in_dfu_mode(),
            node,
        })
    }

    fn reset(&mut self, node: &Path) -> io::Result<()> {
        let file = Self::open(node)?;
        Self::ioctl(&file, USBDEVFS_RESET, std::ptr::null_mut()).map(|_| ())
    }

    fn dfu_detach(&mut self, node: &Path, interface: u8) -> io::Result<()> {
        let file = Self::open(node)?;
        // Claim the DFU interface for the request (released when the file
        // closes). No driver binds it, so this normally succeeds; if it
        // doesn't, send the request anyway, as the kernel still allows it.
        let mut iface = libc::c_uint::from(interface);
        let _ = Self::ioctl(&file, USBDEVFS_CLAIMINTERFACE, (&raw mut iface).cast());
        let mut req = CtrlTransfer {
            request_type: REQ_CLASS_INTERFACE_OUT,
            request: DFU_DETACH,
            value: DETACH_TIMEOUT_MS,
            index: u16::from(interface),
            length: 0,
            timeout: u32::from(DETACH_TIMEOUT_MS),
            data: std::ptr::null_mut(),
        };
        Self::ioctl(&file, USBDEVFS_CONTROL, (&raw mut req).cast()).map(|_| ())
    }

    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNTIME: u16 = 0x007d;
    const BOOTLOADER: u16 = 0x007e;

    /// What the simulated device does.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Behavior {
        /// Detaches and comes back like the Wave XLR does.
        Healthy,
        /// Control endpoint dead: DETACH times out until a USB reset.
        DeadEp0,
        /// Ignores DETACH.
        NoDetach,
        /// Stays in the bootloader after its reset.
        StuckInBootloader,
    }

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Mode {
        Runtime,
        Bootloader,
        Gone,
    }

    struct FakeBus {
        behavior: Behavior,
        mode: Mode,
        ep0_alive: bool,
        devnum: u32,
        /// Simulated time; a mode change lands when it is reached.
        now: Duration,
        pending: Option<(Duration, Mode)>,
        ops: Vec<String>,
    }

    impl FakeBus {
        fn new(behavior: Behavior) -> Self {
            Self {
                behavior,
                mode: Mode::Runtime,
                ep0_alive: behavior != Behavior::DeadEp0,
                devnum: 2,
                now: Duration::ZERO,
                pending: None,
                ops: Vec::new(),
            }
        }

        fn node(&self) -> PathBuf {
            PathBuf::from(format!("/dev/bus/usb/003/{:03}", self.devnum))
        }

        /// Drop off the bus now, re-enumerate as `mode` after `after`.
        fn reenumerate(&mut self, mode: Mode, after: Duration) {
            self.mode = Mode::Gone;
            self.pending = Some((self.now + after, mode));
        }

        fn check_node(&self, node: &Path) -> io::Result<()> {
            if self.mode == Mode::Gone || node != self.node() {
                return Err(io::Error::from_raw_os_error(libc::ENODEV));
            }
            Ok(())
        }
    }

    impl UsbBus for FakeBus {
        fn device_at(&mut self, port: &str) -> Option<UsbNode> {
            assert_eq!(port, "3-1");
            match self.mode {
                Mode::Gone => None,
                Mode::Runtime => Some(UsbNode {
                    vendor_id: ELGATO_VID,
                    product_id: RUNTIME,
                    node: self.node(),
                    dfu_runtime: Some(4),
                    dfu_mode: false,
                }),
                Mode::Bootloader => Some(UsbNode {
                    vendor_id: ELGATO_VID,
                    product_id: BOOTLOADER,
                    node: self.node(),
                    dfu_runtime: None,
                    dfu_mode: true,
                }),
            }
        }

        fn reset(&mut self, node: &Path) -> io::Result<()> {
            self.check_node(node)?;
            self.ops.push(format!("reset {:?}", self.mode));
            self.devnum += 1;
            match self.mode {
                Mode::Runtime => {
                    self.ep0_alive = true;
                    self.reenumerate(Mode::Runtime, Duration::from_millis(300));
                    Ok(())
                }
                Mode::Bootloader if self.behavior == Behavior::StuckInBootloader => {
                    self.reenumerate(Mode::Bootloader, Duration::from_millis(300));
                    Err(io::Error::from_raw_os_error(libc::ENODEV))
                }
                Mode::Bootloader => {
                    self.reenumerate(Mode::Runtime, Duration::from_millis(300));
                    Err(io::Error::from_raw_os_error(libc::ENODEV))
                }
                Mode::Gone => unreachable!(),
            }
        }

        fn dfu_detach(&mut self, node: &Path, interface: u8) -> io::Result<()> {
            self.check_node(node)?;
            assert_eq!(interface, 4, "DETACH must go to the DFU interface");
            assert_eq!(self.mode, Mode::Runtime, "DETACH only to the runtime device");
            self.ops.push("detach".to_string());
            if !self.ep0_alive {
                return Err(io::Error::from_raw_os_error(libc::ETIMEDOUT));
            }
            if self.behavior == Behavior::NoDetach {
                return Ok(());
            }
            self.devnum += 1;
            self.reenumerate(Mode::Bootloader, Duration::from_millis(500));
            // Detaches before acknowledging.
            Err(io::Error::from_raw_os_error(libc::EPROTO))
        }

        fn sleep(&mut self, d: Duration) {
            self.now += d;
            if let Some((at, mode)) = self.pending
                && self.now >= at
            {
                self.mode = mode;
                self.pending = None;
            }
        }
    }

    fn run(bus: &mut FakeBus, reset_first: bool) -> Result<(), RestartError> {
        let mut lines = Vec::new();
        let r = restart_firmware(bus, "3-1", RUNTIME, reset_first, &mut |l| {
            lines.push(l.to_string())
        });
        assert!(!lines.is_empty() || r.is_err());
        r
    }

    #[test]
    fn soft_wedge_detach_then_bootloader_reset() {
        let mut bus = FakeBus::new(Behavior::Healthy);
        run(&mut bus, false).unwrap();
        assert_eq!(bus.ops, ["detach", "reset Bootloader"]);
        assert_eq!(bus.mode, Mode::Runtime);
    }

    #[test]
    fn hard_wedge_resets_first() {
        let mut bus = FakeBus::new(Behavior::DeadEp0);
        run(&mut bus, true).unwrap();
        assert_eq!(bus.ops, ["reset Runtime", "detach", "reset Bootloader"]);
        assert_eq!(bus.mode, Mode::Runtime);
    }

    #[test]
    fn detach_timeout_falls_back_to_a_reset() {
        let mut bus = FakeBus::new(Behavior::DeadEp0);
        run(&mut bus, false).unwrap();
        assert_eq!(
            bus.ops,
            ["detach", "reset Runtime", "detach", "reset Bootloader"]
        );
    }

    #[test]
    fn missing_bootloader_is_reported() {
        let mut bus = FakeBus::new(Behavior::NoDetach);
        assert!(matches!(run(&mut bus, false), Err(RestartError::NoBootloader)));
        // Nothing beyond the one DETACH was sent.
        assert_eq!(bus.ops, ["detach"]);
    }

    #[test]
    fn device_stuck_in_bootloader_is_reported() {
        let mut bus = FakeBus::new(Behavior::StuckInBootloader);
        assert!(matches!(
            run(&mut bus, false),
            Err(RestartError::NotBack {
                in_bootloader: true
            })
        ));
    }

    #[test]
    fn refuses_other_devices() {
        let mut bus = FakeBus::new(Behavior::Healthy);
        let r = restart_firmware(&mut bus, "3-1", 0x0070, false, &mut |_| {});
        assert!(matches!(r, Err(RestartError::NotFound)));
        assert!(bus.ops.is_empty());
    }

    #[test]
    fn ioctl_numbers_match_the_kernel_headers() {
        assert_eq!(USBDEVFS_RESET, 0x5514);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(USBDEVFS_CONTROL, 0xc018_5500);
        assert_eq!(USBDEVFS_CLAIMINTERFACE, 0x8004_550f);
    }

    #[test]
    fn real_bus_never_touches_absent_devices() {
        // Exercises the real usbfs path only against a port that doesn't
        // exist: nothing is opened, nothing is sent.
        let mut bus = UsbFs;
        assert!(bus.device_at("99-99").is_none());
        let r = restart_firmware(&mut bus, "99-99", RUNTIME, false, &mut |_| {});
        assert!(matches!(r, Err(RestartError::NotFound)));
        assert!(bus.reset(Path::new("/nonexistent/usb/node")).is_err());
    }
}
