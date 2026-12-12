//! Per-channel VST3 effects on Windows.
//!
//! Each channel with enabled plugins gets a `crossfade-vsthost.exe` of its
//! own (`vsthost/`), so a crashing plugin takes down only that process:
//! the channel then plays dry, and the host is restarted once.
//!
//! * Control: the JSON-lines protocol of `crate::rack` over the host's
//!   stdin/stdout, the same one the Linux helper speaks. A reader thread per
//!   host forwards its lines; the manager's poll drains them.
//! * Audio: a shared-memory block (`ShmBlock`, the layout of
//!   `vsthost/include/cfvst.h`) plus two auto-reset events per host. The
//!   engine hands each channel's block to its host (`FxLink::submit`)
//!   before mixing and collects the result with a deadline
//!   (`FxLink::collect`), so every host of a tick works in parallel. A
//!   block the host misses is played as silence; a host that stops
//!   answering for a second is reported (`EngineEvent::FxStalled`) and
//!   restarted.
//!
//! Hosts belong to a job object that kills them when Crossfade exits, even
//! by crashing.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use gtk::glib;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW,
    CreateWaitableTimerExW, INFINITE, SetEvent, SetWaitableTimer, TIMER_ALL_ACCESS,
    WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
use windows::core::{HSTRING, PCWSTR};

use super::engine::{Frame, RATE};
use crate::config::ChannelConfig;
use crate::rack::{self, VstReplyOutcome, VstRuntime, VstState};

/// Frames per block the shared memory holds (the engine's largest block).
pub const MAX_FRAMES: usize = 4800;
const MAGIC: u32 = 0x5356_4643; // "CFVS"
const VERSION: u32 = 1;
/// Hosts that die within this long after starting count as failing to
/// load; after two such deaths in a row the plugin set is not retried.
const QUICK_DEATH: Duration = Duration::from_secs(5);
/// How long quitting hosts get to save their plugins' state.
const QUIT_GRACE: Duration = Duration::from_secs(2);
/// How long one plugin binary may take to be probed during discovery.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// The shared-memory block: `CfVstShm` of `vsthost/include/cfvst.h`.
#[repr(C)]
struct ShmBlock {
    magic: u32,
    version: u32,
    max_frames: u32,
    rate: u32,
    request_seq: AtomicU32,
    done_seq: AtomicU32,
    frames: u32,
    reserved: [u32; 9],
    input: [f32; MAX_FRAMES * 2],
    output: [f32; MAX_FRAMES * 2],
}

const _: () = assert!(std::mem::size_of::<ShmBlock>() == 64 + 2 * MAX_FRAMES * 2 * 4);

/// A handle closed on drop.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: we own the handle.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

// SAFETY: kernel handles may be used from any thread.
unsafe impl Send for Owned {}

/// The engine's end of one host's audio path.
pub struct FxLink {
    _mapping: Owned,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    block: *mut ShmBlock,
    request: Owned,
    done: Owned,
    /// Last request sent.
    seq: u32,
    /// A request is out and not answered yet.
    busy: bool,
}

// SAFETY: the mapping and the events are process-wide; the engine thread
// is the only user of a link once it has been handed over.
unsafe impl Send for FxLink {}

impl FxLink {
    fn create(name: &str) -> windows::core::Result<Self> {
        let size = std::mem::size_of::<ShmBlock>();
        // SAFETY: plain object creation; the view is checked before use and
        // the block is initialized before the host can see it.
        unsafe {
            let mapping = Owned(CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                size as u32,
                &HSTRING::from(name),
            )?);
            let request = Owned(CreateEventW(None, false, false, &HSTRING::from(format!("{name}-req")))?);
            let done = Owned(CreateEventW(None, false, false, &HSTRING::from(format!("{name}-done")))?);
            let view = MapViewOfFile(mapping.0, FILE_MAP_ALL_ACCESS, 0, 0, size);
            if view.Value.is_null() {
                return Err(windows::core::Error::from_thread());
            }
            let block = view.Value.cast::<ShmBlock>();
            std::ptr::write_bytes(block.cast::<u8>(), 0, 64);
            (*block).magic = MAGIC;
            (*block).version = VERSION;
            (*block).max_frames = MAX_FRAMES as u32;
            (*block).rate = RATE;
            Ok(Self {
                _mapping: mapping,
                view,
                block,
                request,
                done,
                seq: 0,
                busy: false,
            })
        }
    }

    fn shm(&self) -> &ShmBlock {
        // SAFETY: mapped for the link's lifetime; only the atomics are read
        // through this reference.
        unsafe { &*self.block }
    }

    /// Hand `frames` to the host. False when the host has not finished the
    /// previous block yet (it is late; this block is lost).
    pub fn submit(&mut self, frames: &[Frame]) -> bool {
        if self.busy {
            if self.shm().done_seq.load(Ordering::Acquire) != self.seq {
                return false;
            }
            self.busy = false;
        }
        let n = frames.len().min(MAX_FRAMES);
        // SAFETY: the host reads `input` and `frames` only after the
        // release store of `request_seq` below.
        unsafe {
            let input = std::ptr::addr_of_mut!((*self.block).input).cast::<f32>();
            std::ptr::copy_nonoverlapping(frames.as_ptr().cast::<f32>(), input, n * 2);
            std::ptr::addr_of_mut!((*self.block).frames).write(n as u32);
        }
        self.seq = self.seq.wrapping_add(1);
        self.shm().request_seq.store(self.seq, Ordering::Release);
        // SAFETY: valid event handle.
        unsafe {
            let _ = SetEvent(self.request.0);
        }
        self.busy = true;
        true
    }

    /// Wait (until `deadline`) for the block just submitted and write the
    /// processed audio over `frames`. False if the host did not make it.
    /// `timer` (from `deadline_timer`) makes the deadline precise; without
    /// one the wait rounds up to whole milliseconds.
    pub fn collect(&mut self, frames: &mut [Frame], timer: Option<HANDLE>, deadline: Instant) -> bool {
        loop {
            if self.shm().done_seq.load(Ordering::Acquire) == self.seq {
                let n = frames.len().min(MAX_FRAMES);
                // SAFETY: the host wrote `output` before its release store
                // of `done_seq`, and does not touch it until our next
                // request.
                unsafe {
                    let output = std::ptr::addr_of!((*self.block).output).cast::<f32>();
                    std::ptr::copy_nonoverlapping(output, frames.as_mut_ptr().cast::<f32>(), n * 2);
                }
                self.busy = false;
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let left = deadline - now;
            // SAFETY: valid handles; the timer bounds the wait, the event
            // ends it early.
            unsafe {
                match timer {
                    Some(timer) => {
                        // 100 ns units; negative = relative.
                        let due = -((left.as_nanos() / 100) as i64).max(1);
                        if SetWaitableTimer(timer, &due, 0, None, None, false).is_err() {
                            return false;
                        }
                        let _ = WaitForMultipleObjects(&[self.done.0, timer], false, INFINITE);
                    }
                    None => {
                        let ms = left.as_micros().div_ceil(1000) as u32;
                        let _ = WaitForSingleObject(self.done.0, ms);
                    }
                }
            }
        }
    }
}

impl Drop for FxLink {
    fn drop(&mut self) {
        // SAFETY: the view was mapped by `create`.
        unsafe {
            let _ = UnmapViewOfFile(self.view);
        }
    }
}

/// A waitable timer with sub-millisecond resolution for `FxLink::collect`
/// (plain timeouts round up to the system tick, up to 15.6 ms).
pub fn deadline_timer() -> Option<HANDLE> {
    // SAFETY: plain object creation.
    unsafe {
        CreateWaitableTimerExW(
            None,
            PCWSTR::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
        .or_else(|_| CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0))
        .ok()
    }
}

/// What the manager has to act on after a poll.
pub enum HostEvent {
    /// A host is up: hand its audio path to the engine.
    Ready(u64, FxLink),
    /// A protocol reply arrived.
    Reply(u64, VstReplyOutcome),
    /// A host exited without being asked to: the channel plays dry until
    /// `ensure` restarts it.
    Died(u64),
}

/// What `ensure` did.
#[derive(PartialEq, Eq)]
pub enum Ensure {
    /// The running host (or its absence) already fits the config.
    Unchanged,
    /// The old host (if any) was stopped and possibly a new one started:
    /// the engine must drop the channel's old audio path.
    Restarted,
}

struct Host {
    generation: u64,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    /// The plugin set (`rack::signature`) the host was started with.
    desc: String,
    runtime: Vec<VstRuntime>,
    started: Instant,
    /// Quick deaths and stalls with this plugin set; at 2 it is not
    /// restarted again (until the set changes).
    fails: u32,
    /// Until "ready": the engine's end of the audio path.
    link: Option<FxLink>,
}

impl Host {
    fn running(&self) -> bool {
        self.child.is_some()
    }

    fn send(&mut self, line: &str) {
        if let Some(stdin) = self.stdin.as_mut()
            && writeln!(stdin, "{line}").and_then(|()| stdin.flush()).is_err()
        {
            self.stdin = None;
        }
    }

    /// Ask the host to quit (it saves its plugins' state on the way out).
    fn quit(&mut self) -> Option<Child> {
        self.send(&rack::quit_command());
        self.stdin = None;
        self.link = None;
        self.child.take()
    }
}

pub struct FxHosts {
    hosts: HashMap<u64, Host>,
    lines_tx: Sender<(u64, u64, Option<String>)>,
    lines_rx: Receiver<(u64, u64, Option<String>)>,
    job: Option<Owned>,
    next_generation: u64,
}

/// Per-channel directory for the plugins' saved state (shared with the
/// Linux helper's layout).
fn state_dir(id: u64) -> PathBuf {
    glib::user_config_dir()
        .join("gleem-crossfade")
        .join("vst-state")
        .join(format!("ch{id}"))
}

/// A job object that kills every process in it when Crossfade exits.
fn kill_on_exit_job() -> Option<Owned> {
    // SAFETY: plain object creation and configuration.
    unsafe {
        let job = Owned(CreateJobObjectW(None, PCWSTR::null()).ok()?);
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            std::ptr::addr_of!(info).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .ok()?;
        Some(job)
    }
}

/// Wait up to `timeout` for `child` to exit, then kill it.
fn reap(mut child: Child, timeout: Duration) {
    let until = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) if Instant::now() >= until => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

impl FxHosts {
    pub fn new() -> Self {
        let (lines_tx, lines_rx) = mpsc::channel();
        Self {
            hosts: HashMap::new(),
            lines_tx,
            lines_rx,
            job: kill_on_exit_job(),
            next_generation: 1,
        }
    }

    /// Make sure a host runs exactly the channel's enabled plugins
    /// (restarting it when the set changed, stopping it when there is
    /// none).
    pub fn ensure(&mut self, id: u64, cfg: &ChannelConfig) -> Ensure {
        let entries = rack::entries(cfg);
        let desc = rack::signature(&entries);
        let mut fails = 0;
        if let Some(host) = self.hosts.get(&id) {
            if host.desc == desc {
                if host.running() {
                    return Ensure::Unchanged;
                }
                // It died; the failure count decides whether to retry.
                fails = host.fails;
                if fails >= 2 {
                    return Ensure::Unchanged;
                }
            }
        } else if desc.is_empty() {
            return Ensure::Unchanged;
        }
        self.stop(id);
        if desc.is_empty() {
            return Ensure::Restarted;
        }
        let load = rack::load_command(&entries);
        let runtime = rack::loading_runtime(&entries);
        let generation = self.next_generation;
        self.next_generation += 1;
        let mut host = Host {
            generation,
            child: None,
            stdin: None,
            desc,
            runtime,
            started: Instant::now(),
            fails,
            link: None,
        };
        match self.spawn(id, generation) {
            Ok((child, stdin, link)) => {
                host.child = Some(child);
                host.stdin = Some(stdin);
                host.link = Some(link);
                host.send(&load);
            }
            Err(e) => {
                let msg = format!("The plugin host could not be started: {e}");
                eprintln!("gleem-crossfade: {msg}");
                for rt in &mut host.runtime {
                    rt.state = VstState::Failed(msg.clone());
                }
                host.fails = 2;
            }
        }
        self.hosts.insert(id, host);
        Ensure::Restarted
    }

    fn spawn(&self, id: u64, generation: u64) -> Result<(Child, ChildStdin, FxLink), String> {
        let exe = crate::vst::host_exe().ok_or("crossfade-vsthost.exe is missing")?;
        let name = format!(
            "Local\\CrossfadeVst-{}-{id}-{generation}",
            std::process::id()
        );
        let link = FxLink::create(&name).map_err(|e| e.to_string())?;
        let state = state_dir(id);
        let _ = fs::create_dir_all(&state);
        let log = glib::user_runtime_dir().join(format!("gleem-crossfade-vst-ch{id}.log"));
        let stderr = fs::File::create(log).map_or_else(|_| Stdio::null(), Stdio::from);
        let mut child = Command::new(exe)
            .arg("--shm")
            .arg(&name)
            .arg("--state")
            .arg(&state)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()
            .map_err(|e| e.to_string())?;
        if let Some(job) = &self.job {
            // SAFETY: both handles are valid; a failure only means the host
            // might outlive a crash of ours.
            unsafe {
                let _ = AssignProcessToJobObject(job.0, HANDLE(child.as_raw_handle()));
            }
        }
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let tx = self.lines_tx.clone();
        std::thread::Builder::new()
            .name(format!("crossfade-vsthost-{id}"))
            .spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    if tx.send((id, generation, Some(line))).is_err() {
                        return;
                    }
                }
                let _ = tx.send((id, generation, None));
            })
            .map_err(|e| e.to_string())?;
        Ok((child, stdin, link))
    }

    /// Stop a channel's host and forget it.
    pub fn stop(&mut self, id: u64) {
        if let Some(mut host) = self.hosts.remove(&id)
            && let Some(child) = host.quit()
        {
            // Its state file must be written before a successor reads it.
            reap(child, QUIT_GRACE);
        }
    }

    /// A host the engine gave up on: kill it and count it as a failure.
    pub fn kill(&mut self, id: u64) {
        if let Some(host) = self.hosts.get_mut(&id) {
            host.link = None;
            host.stdin = None;
            if let Some(mut child) = host.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            host.fails += 1;
        }
    }

    /// Drain replies and notice hosts that exited.
    pub fn poll(&mut self) -> Vec<HostEvent> {
        let mut events = Vec::new();
        while let Ok((id, generation, line)) = self.lines_rx.try_recv() {
            let Some(host) = self.hosts.get_mut(&id).filter(|h| h.generation == generation) else {
                continue;
            };
            let Some(line) = line else {
                continue; // end of output; the exit check below reports it
            };
            if rack::is_ready(&line) {
                if let Some(link) = host.link.take() {
                    events.push(HostEvent::Ready(id, link));
                }
                continue;
            }
            let outcome = rack::handle_reply(id, &mut host.runtime, &line);
            if outcome.structure_changed || !outcome.params.is_empty() {
                events.push(HostEvent::Reply(id, outcome));
            }
        }
        for (id, host) in &mut self.hosts {
            let exited = host
                .child
                .as_mut()
                .is_some_and(|c| !matches!(c.try_wait(), Ok(None)));
            if !exited {
                continue;
            }
            host.child = None;
            host.stdin = None;
            host.link = None;
            if host.started.elapsed() < QUICK_DEATH {
                host.fails += 1;
            }
            let msg = if host.fails >= 2 {
                rack::RACK_CRASHING
            } else {
                "The plugin host crashed; restarting it"
            };
            for rt in &mut host.runtime {
                rt.state = VstState::Failed(msg.to_string());
            }
            events.push(HostEvent::Died(*id));
        }
        events
    }

    pub fn runtime(&self, id: u64) -> Vec<VstRuntime> {
        self.hosts.get(&id).map(|h| h.runtime.clone()).unwrap_or_default()
    }

    pub fn set_param(&mut self, id: u64, cfg_id: u64, index: u32, value: f64) {
        if let Some(host) = self.hosts.get_mut(&id) {
            host.send(&rack::set_command(cfg_id, index, value));
            rack::mirror_param(&mut host.runtime, cfg_id, index, value);
        }
    }

    pub fn show_ui(&mut self, id: u64, cfg_id: u64) {
        if let Some(host) = self.hosts.get_mut(&id) {
            if let Some(child) = &host.child {
                // Let the host bring the editor to the front: Windows only
                // grants that to the foreground process and whom it allows.
                // SAFETY: plain call.
                unsafe {
                    let _ = AllowSetForegroundWindow(child.id());
                }
            }
            host.send(&rack::show_ui_command(cfg_id, true));
        }
    }

    /// Quit every host, giving them together `QUIT_GRACE` to save state.
    pub fn shutdown_all(&mut self) {
        let children: Vec<Child> = self.hosts.values_mut().filter_map(Host::quit).collect();
        self.hosts.clear();
        let until = Instant::now() + QUIT_GRACE;
        for child in children {
            reap(child, until.saturating_duration_since(Instant::now()));
        }
    }

    /// Forget a removed channel's saved plugin state.
    pub fn forget_channel(&mut self, id: u64) {
        self.stop(id);
        let _ = fs::remove_dir_all(state_dir(id));
    }
}

/// Run `crossfade-vsthost.exe --probe <path>` and return its JSON lines;
/// a plugin that hangs while loading is killed after `PROBE_TIMEOUT`.
pub fn probe(exe: &std::path::Path, path: &str) -> Vec<String> {
    let Ok(mut child) = Command::new(exe)
        .arg("--probe")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
    else {
        return Vec::new();
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        return Vec::new();
    };
    let reader = std::thread::spawn(move || {
        BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
            .collect::<Vec<_>>()
    });
    reap(child, PROBE_TIMEOUT);
    reader.join().unwrap_or_default()
}

