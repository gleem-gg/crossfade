//! Per-channel effect processing outside the PulseAudio API.
//!
//! Two kinds of helper processes are managed here, both children of the app
//! (and tied to its lifetime via PR_SET_PDEATHSIG):
//!
//! * The LV2 chain: a `pipewire -c <generated conf>` process hosting
//!   `libpipewire-module-filter-chain`. It exposes a sink
//!   (`Crossfade_Ch<id>_FX`) and a source (`Crossfade_Ch<id>_FXOut`) that the
//!   regular loopback plumbing in `audio.rs` routes through. Control-port
//!   changes are applied live with `pw-cli set-param <node> Props …`.
//!   Every chain starts with the channel's input conditioning (input
//!   mapping, gain, balance, polarity) built from builtin nodes; a channel
//!   with conditioning but no active effects gets a chain of just that.
//!
//! * The VST rack: a headless helper (`data/vsthost.py`, embedded and run
//!   with python3) hosting VST2/VST3 plugins through Carla's engine
//!   library — no Carla UI anywhere; Crossfade's own dialog edits the
//!   parameters over a JSON-lines pipe. The helper registers as a JACK
//!   client named `Crossfade_Ch<id>_VST_<app pid>_<n>` (unique per spawn, so
//!   a replacement can never be confused with a predecessor that is still
//!   shutting down) and is wired in front of the chain sink with `pw-link`
//!   against a dedicated null sink's monitor, because JACK clients are
//!   invisible to the PulseAudio API. Rack edits (add/remove/reorder/enable)
//!   and parameter changes are applied to the running helper live; it is
//!   only respawned after a crash.
//!
//! Stopping a helper sends SIGTERM to its process group, gives it
//! `EXIT_GRACE` to save plugin state and close the engine, then SIGKILLs the
//! group. A replacement VST host is only launched once its predecessor is
//! gone, so it loads the state the old one saved on its way out.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::fd::IntoRawFd;
use std::path::PathBuf;
use std::process::{ChildStdin, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::{gio, glib};

use crate::config::{ChannelConfig, InputMap};
use crate::lv2::Catalog;

const VSTHOST_SCRIPT: &str = include_str!("../data/vsthost.py");

pub fn chain_sink_name(id: u64) -> String {
    format!("Crossfade_Ch{id}_FX")
}

pub fn chain_source_name(id: u64) -> String {
    format!("Crossfade_Ch{id}_FXOut")
}

pub fn vstin_sink_name(id: u64) -> String {
    format!("Crossfade_Ch{id}_VSTIn")
}

/// JACK client name of one spawn of a channel's VST host. Unique per spawn
/// (and per app instance), so `pw-link` can never resolve it to a previous
/// host of the same channel that has not exited yet.
pub fn vst_node_name(id: u64, seq: u64) -> String {
    format!("Crossfade_Ch{id}_VST_{}_{seq}", std::process::id())
}

/// How long a helper may take to exit after SIGTERM (saving plugin state,
/// closing the engine) before its process group is SIGKILLed.
const EXIT_GRACE: Duration = Duration::from_secs(5);

thread_local! {
    /// Process groups of all helpers that have not been seen exiting, for
    /// the last-resort cleanup in `kill_survivors`.
    static LIVE: RefCell<HashSet<i32>> = RefCell::new(HashSet::new());
}

/// SIGKILL every helper still running. Called once the main loop has
/// finished (it can no longer reap or time anything), so no helper outlives
/// the app even when the graceful shutdown ran out of time.
pub fn kill_survivors() {
    LIVE.with(|live| {
        for pid in live.borrow_mut().drain() {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    });
}

/// Node labels inside the filter graph for one effect ("fx<id>", or one per
/// stereo lane when the plugin is mono and instantiated twice).
pub fn effect_labels(effect_id: u64, mono: bool) -> Vec<String> {
    if mono {
        vec![format!("fx{effect_id}_l"), format!("fx{effect_id}_r")]
    } else {
        vec![format!("fx{effect_id}")]
    }
}

#[derive(Clone, Debug)]
pub enum FxEvent {
    /// The chain process for a channel exited without being asked to.
    ChainDied(u64),
    /// The VST host helper for a channel exited (crash) or never became
    /// linkable.
    VstHostDied(u64),
    /// A VST host that was asked to exit is gone; a replacement waiting
    /// for it can launch now (`FxManager::launch_pending_vst`).
    VstHostExited(u64),
    /// A protocol line arrived from a channel's VST host helper; route it
    /// back into `FxManager::handle_vst_reply`.
    VstReply(u64, String),
}

/// One parameter of a loaded VST plugin, as reported by the helper.
#[derive(Clone, Debug)]
pub struct VstParamInfo {
    pub index: u32,
    pub name: String,
    pub min: f64,
    pub max: f64,
    pub value: f64,
    pub toggled: bool,
    pub integer: bool,
}

/// Shown on every row of a rack whose host crashed twice in a row with the
/// same plugins; any change to the set of enabled plugins starts a new host.
const RACK_CRASHING: &str =
    "The plugin host keeps crashing, so the rack is off. Turn a plugin off to find the one that crashes.";

#[derive(Clone, Debug)]
pub enum VstState {
    Loading,
    Loaded,
    Failed(String),
}

/// Processing latency a plugin reports.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Latency {
    pub frames: u32,
    pub sample_rate: f64,
}

impl Latency {
    pub fn millis(self) -> f64 {
        if self.sample_rate > 0.0 {
            f64::from(self.frames) * 1000.0 / self.sample_rate
        } else {
            0.0
        }
    }
}

/// Runtime info for one configured VST plugin (UI reads this to render
/// parameter rows).
#[derive(Clone, Debug)]
pub struct VstRuntime {
    pub cfg_id: u64,
    pub state: VstState,
    /// The plugin ships its own editor window (openable via show_vst_ui).
    pub has_ui: bool,
    pub params: Vec<VstParamInfo>,
    /// Reported processing latency (None until the host reports it, or
    /// when the host cannot).
    pub latency: Option<Latency>,
}

impl VstRuntime {
    fn loading(cfg_id: u64) -> Self {
        Self {
            cfg_id,
            state: VstState::Loading,
            has_ui: false,
            params: Vec::new(),
            latency: None,
        }
    }
}

/// What a helper protocol line amounted to.
#[derive(Default)]
pub struct VstReplyOutcome {
    /// Plugin load results (or latencies) arrived; the effects dialog
    /// should refresh.
    pub structure_changed: bool,
    /// Parameter edits made in a plugin's native UI: (cfg_id, index, value).
    /// The caller persists these into the channel config.
    pub params: Vec<(u64, u32, f64)>,
}

struct Slot {
    /// 0 until the process is launched (a VST host waiting for its
    /// predecessor to exit).
    pid: i32,
    /// True from creation until the process has been reaped.
    alive: Rc<Cell<bool>>,
    expect_exit: Rc<Cell<bool>>,
    /// Set when the process died shortly after spawning (bad plugin, bad
    /// conf) so callers stop waiting for its nodes.
    failed: Rc<Cell<bool>>,
}

impl Slot {
    fn new() -> Self {
        Self {
            pid: 0,
            alive: Rc::new(Cell::new(true)),
            expect_exit: Rc::new(Cell::new(false)),
            failed: Rc::new(Cell::new(false)),
        }
    }

    fn running(&self) -> bool {
        self.alive.get() && !self.failed.get()
    }

    /// Ask the process group to exit (SIGTERM: plugin state is saved on the
    /// way out) and SIGKILL it if it is still around after `EXIT_GRACE`.
    /// Returns the flag that turns false once the process is gone, or None
    /// when there was nothing to stop.
    fn kill(&self) -> Option<Rc<Cell<bool>>> {
        self.expect_exit.set(true);
        if self.pid <= 0 {
            // Never launched: nothing to signal (and kill(-0) would hit
            // our own process group).
            self.alive.set(false);
            return None;
        }
        if !self.alive.get() {
            return None;
        }
        let pid = self.pid;
        unsafe {
            // Negative pid: the whole process group (Carla forks).
            libc::kill(-pid, libc::SIGTERM);
        }
        let alive = self.alive.clone();
        glib::timeout_add_local_once(EXIT_GRACE, move || {
            // Only while unreaped: the pid cannot have been reused yet.
            if alive.get() {
                eprintln!(
                    "gleem-crossfade: effect helper {pid} did not exit in time; killing it"
                );
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
        });
        Some(self.alive.clone())
    }
}

struct ChainSlot {
    slot: Slot,
    conf: String,
    /// Consecutive quick deaths with this exact conf; at 2 we stop
    /// respawning so a plugin that crashes on load can't cause a loop.
    fails: u32,
}

/// One plugin as the VST host was told to load it.
#[derive(Clone, PartialEq)]
struct RackEntry {
    cfg_id: u64,
    /// Everything that requires a reload when it changes.
    sig: String,
    /// The `load`/`add` payload.
    json: serde_json::Value,
}

fn rack_entries(cfg: &ChannelConfig) -> Vec<RackEntry> {
    cfg.enabled_vsts()
        .iter()
        .map(|p| RackEntry {
            cfg_id: p.id,
            sig: format!(
                "{}\x1f{}\x1f{}\x1f{}",
                p.path,
                p.label,
                p.unique_id,
                p.format.as_str()
            ),
            json: serde_json::json!({
                "cfg_id": p.id,
                "path": p.path,
                "format": p.format.as_str(),
                "name": p.name,
                "label": p.label,
                "unique_id": p.unique_id,
                "active": true,
                "params": p.params,
            }),
        })
        .collect()
}

/// The protocol commands that turn a rack running `old` into `new`
/// without reloading the plugins both have in common.
fn rack_edit_commands(old: &[RackEntry], new: &[RackEntry]) -> Vec<serde_json::Value> {
    let mut cmds = Vec::new();
    let mut order: Vec<u64> = Vec::new();
    for o in old {
        if new.iter().any(|n| n.cfg_id == o.cfg_id && n.sig == o.sig) {
            order.push(o.cfg_id);
        } else {
            cmds.push(serde_json::json!({ "cmd": "remove", "cfg_id": o.cfg_id }));
        }
    }
    for n in new {
        if !order.contains(&n.cfg_id) {
            cmds.push(serde_json::json!({ "cmd": "add", "plugin": n.json }));
            order.push(n.cfg_id);
        }
    }
    let wanted: Vec<u64> = new.iter().map(|n| n.cfg_id).collect();
    if order != wanted {
        cmds.push(serde_json::json!({ "cmd": "reorder", "cfg_ids": wanted }));
    }
    cmds
}

struct VstSlot {
    slot: Slot,
    /// JACK client name of this spawn.
    node: String,
    stdin: Option<ChildStdin>,
    /// The plugins the helper has been told to host (or will load once
    /// launched), in order.
    plugins: Vec<RackEntry>,
    /// Capabilities from the helper's `ready` reply; None until it arrives.
    caps: Option<Vec<String>>,
    runtime: Vec<VstRuntime>,
    /// Consecutive quick deaths with this plugin set; at 2 we stop
    /// respawning so a crashing plugin can't cause a loop.
    fails: u32,
    /// Cancellation flag for the link-poll timeout. The poll source removes
    /// itself (returns Break) when this is set — never remove a stored
    /// SourceId here, a source that already broke would panic on remove.
    link_cancel: Option<Rc<Cell<bool>>>,
    /// Same pattern for the stdout-reader poll.
    reader_cancel: Rc<Cell<bool>>,
}

impl VstSlot {
    /// Whether rack edits can be sent to the running helper. Until its
    /// `ready` reply arrives this assumes the embedded script, which
    /// supports them; a helper that reports caps without "edit" is
    /// respawned instead.
    fn can_edit(&self) -> bool {
        self.slot.running()
            && self
                .caps
                .as_ref()
                .is_none_or(|c| c.iter().any(|x| x == "edit"))
    }

    fn send(&mut self, msg: &str) {
        if let Some(stdin) = self.stdin.as_mut() {
            let _ = writeln!(stdin, "{msg}");
        }
    }
}

impl Drop for VstSlot {
    fn drop(&mut self) {
        if let Some(c) = self.link_cancel.take() {
            c.set(true);
        }
        self.reader_cancel.set(true);
    }
}

#[derive(Default)]
pub struct FxManager {
    chains: HashMap<u64, ChainSlot>,
    vsts: HashMap<u64, VstSlot>,
    /// VST hosts asked to exit that are still running, per channel. A
    /// replacement for the channel launches once they are all gone.
    retiring: HashMap<u64, Vec<Rc<Cell<bool>>>>,
    /// Per-spawn counter for unique JACK client names.
    spawn_seq: u64,
    handler: Option<Rc<dyn Fn(FxEvent)>>,
}

fn fx_dir() -> PathBuf {
    glib::user_config_dir().join("gleem-crossfade").join("fx")
}

/// Per-channel directory for full VST plugin state (chunk data captured
/// when a plugin's own editor window is closed, restored on load).
fn vst_state_dir(id: u64) -> PathBuf {
    glib::user_config_dir()
        .join("gleem-crossfade")
        .join("vst-state")
        .join(format!("ch{id}"))
}

fn sanitize_token(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .collect()
}

fn sanitize_uri(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '\\'))
        .collect()
}

/// Spawn a child in its own process group that dies with us.
fn spawn_child(argv: &[String], envs: &[(String, String)], log: &str) -> Option<i32> {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = fs::File::create(glib::user_runtime_dir().join(log)).ok();
    cmd.stdin(Stdio::null());
    match out {
        Some(f) => {
            if let Ok(f2) = f.try_clone() {
                cmd.stdout(Stdio::from(f));
                cmd.stderr(Stdio::from(f2));
            } else {
                cmd.stdout(Stdio::from(f));
                cmd.stderr(Stdio::null());
            }
        }
        None => {
            cmd.stdout(Stdio::null());
            cmd.stderr(Stdio::null());
        }
    }
    cmd.process_group(0);
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    cmd.spawn().ok().map(|c| c.id() as i32)
}

/// Watch a helper process: `alive` turns false once it is reaped, then any
/// members of its process group still around (Carla's UI bridges) are
/// killed too. An unexpected exit reports `died`; an expected one (after
/// `Slot::kill`) reports `exited`, if given.
fn watch_child(
    handler: Option<Rc<dyn Fn(FxEvent)>>,
    slot: &Slot,
    died: FxEvent,
    exited: Option<FxEvent>,
    min_uptime_failed: bool,
) {
    let pid = slot.pid;
    LIVE.with(|live| live.borrow_mut().insert(pid));
    let alive = slot.alive.clone();
    let expect = slot.expect_exit.clone();
    let failed = slot.failed.clone();
    let started = Instant::now();
    glib::child_watch_add_local(glib::Pid(pid), move |_, _| {
        alive.set(false);
        LIVE.with(|live| live.borrow_mut().remove(&pid));
        unsafe {
            // The group id stays reserved while members remain, so this
            // can only reach leftovers of this helper.
            libc::kill(-pid, libc::SIGKILL);
        }
        if expect.get() {
            if let (Some(h), Some(ev)) = (&handler, &exited) {
                h(ev.clone());
            }
            return;
        }
        if min_uptime_failed && started.elapsed().as_secs() < 5 {
            failed.set(true);
        }
        if let Some(h) = &handler {
            h(died.clone());
        }
    });
}

/// Same plugins (ids, binaries, classes) in the same order.
fn same_rack(a: &[RackEntry], b: &[RackEntry]) -> bool {
    a.len() == b.len()
        && a
            .iter()
            .zip(b)
            .all(|(x, y)| x.cfg_id == y.cfg_id && x.sig == y.sig)
}

impl FxManager {
    pub fn set_event_handler(&mut self, f: impl Fn(FxEvent) + 'static) {
        self.handler = Some(Rc::new(f));
    }

    // ---- LV2 chain ---------------------------------------------------------

    /// Make sure the chain process for this channel runs `conf` (respawning
    /// on content changes), or kill it when `conf` is None.
    pub fn ensure_chain(&mut self, id: u64, conf: Option<String>) {
        let Some(conf) = conf else {
            if let Some(c) = self.chains.remove(&id) {
                c.slot.kill();
            }
            return;
        };
        let mut fails = 0;
        if let Some(c) = self.chains.get(&id)
            && c.conf == conf {
                if c.slot.running() {
                    return;
                }
                if c.slot.failed.get() {
                    fails = c.fails + 1;
                    if fails >= 2 {
                        return; // known-bad conf; keep the dead slot as a marker
                    }
                }
            }
        if let Some(c) = self.chains.remove(&id) {
            c.slot.kill();
        }
        let dir = fx_dir();
        let _ = fs::create_dir_all(&dir);
        let path = dir.join(format!("ch{id}.conf"));
        if fs::write(&path, &conf).is_err() {
            return;
        }
        let Some(pid) = spawn_child(
            &[
                "pipewire".to_string(),
                "-c".to_string(),
                path.display().to_string(),
            ],
            &[],
            &format!("gleem-crossfade-fx-ch{id}.log"),
        ) else {
            return;
        };
        let slot = Slot { pid, ..Slot::new() };
        watch_child(
            self.handler.clone(),
            &slot,
            FxEvent::ChainDied(id),
            None,
            true,
        );
        self.chains.insert(id, ChainSlot { slot, conf, fails });
    }

    pub fn chain_running(&self, id: u64) -> bool {
        self.chains.get(&id).is_some_and(|c| c.slot.running())
    }

    /// The chain died right after spawning; callers waiting for its nodes
    /// should wire the channel without it.
    pub fn chain_failed(&self, id: u64) -> bool {
        self.chains.get(&id).is_none_or(|c| !c.slot.running())
    }

    /// Whether the channel's chain process runs exactly `conf` (None: no
    /// chain wanted, none running).
    pub fn chain_is(&self, id: u64, conf: Option<&str>) -> bool {
        match (self.chains.get(&id), conf) {
            (Some(c), Some(conf)) => c.slot.running() && c.conf == conf,
            (None, None) => true,
            _ => false,
        }
    }

    /// Apply a control-port value to the live chain of a channel.
    pub fn set_controls(&self, channel: u64, labels: &[String], symbol: &str, value: f64) {
        if !self.chain_running(channel) {
            return;
        }
        let node = chain_sink_name(channel);
        let symbol = sanitize_token(symbol);
        let entries: String = labels
            .iter()
            .map(|l| format!("\"{}:{}\" {:.6} ", sanitize_token(l), symbol, value))
            .collect();
        let cmd = format!(
            "pw-cli set-param {node} Props '{{ params = [ {entries}] }}'"
        );
        let _ = glib::spawn_command_line_async(cmd);
    }

    /// Apply several (node label, control symbol, value) settings to the
    /// live chain of a channel in one `pw-cli` call.
    pub fn set_params(&self, channel: u64, params: &[(&str, &str, f64)]) {
        if !self.chain_running(channel) || params.is_empty() {
            return;
        }
        let node = chain_sink_name(channel);
        let entries: String = params
            .iter()
            .map(|(label, symbol, value)| {
                format!("\"{}:{}\" {:.6} ", sanitize_token(label), sanitize_token(symbol), value)
            })
            .collect();
        let cmd = format!("pw-cli set-param {node} Props '{{ params = [ {entries}] }}'");
        let _ = glib::spawn_command_line_async(cmd);
    }

    // ---- VST rack (headless helper) -----------------------------------------

    pub fn vst_running(&self, id: u64) -> bool {
        self.vsts.get(&id).is_some_and(|c| c.slot.running())
    }

    /// Whether the channel's VST host runs and takes rack edits live, so a
    /// rack change needs no rewiring.
    pub fn vst_editable(&self, id: u64) -> bool {
        self.vsts.get(&id).is_some_and(VstSlot::can_edit)
    }

    /// Runtime plugin/parameter info for the UI.
    pub fn vst_runtime(&self, id: u64) -> Vec<VstRuntime> {
        self.vsts
            .get(&id)
            .map(|s| s.runtime.clone())
            .unwrap_or_default()
    }

    pub fn kill_vst(&mut self, id: u64) {
        if let Some(c) = self.vsts.remove(&id) {
            self.retire(id, &c.slot);
        }
    }

    /// Stop a VST host; a replacement for the channel waits until it is gone.
    fn retire(&mut self, id: u64, slot: &Slot) {
        if let Some(flag) = slot.kill() {
            let list = self.retiring.entry(id).or_default();
            list.retain(|f| f.get());
            list.push(flag);
        }
    }

    /// Make sure a helper hosting exactly the channel's enabled VST plugins
    /// runs, editing a running one's rack live where possible (respawning
    /// otherwise); returns whether one runs (or is about to).
    pub fn ensure_vst_host(&mut self, id: u64, cfg: &ChannelConfig) -> bool {
        let entries = rack_entries(cfg);
        if entries.is_empty() {
            self.kill_vst(id);
            return false;
        }
        let mut fails = 0;
        if let Some(s) = self.vsts.get_mut(&id) {
            if s.slot.pid == 0 && s.slot.alive.get() {
                // Still waiting for its predecessor to exit: it will load
                // the new set right away.
                s.runtime = entries.iter().map(|e| VstRuntime::loading(e.cfg_id)).collect();
                s.plugins = entries;
                return true;
            }
            if same_rack(&s.plugins, &entries) {
                if s.slot.running() {
                    return true;
                }
                if s.slot.failed.get() {
                    fails = s.fails + 1;
                    if fails >= 2 {
                        // Known-bad set: wire without the rack, and say so
                        // instead of leaving the rows "loading" forever.
                        for rt in &mut s.runtime {
                            if !matches!(rt.state, VstState::Failed(_)) {
                                rt.state = VstState::Failed(RACK_CRASHING.to_string());
                            }
                        }
                        return false;
                    }
                }
            } else if s.can_edit() {
                for cmd in rack_edit_commands(&s.plugins, &entries) {
                    s.send(&cmd.to_string());
                }
                let old_runtime = std::mem::take(&mut s.runtime);
                s.runtime = entries
                    .iter()
                    .map(|e| {
                        let kept = s
                            .plugins
                            .iter()
                            .any(|o| o.cfg_id == e.cfg_id && o.sig == e.sig);
                        old_runtime
                            .iter()
                            .find(|r| kept && r.cfg_id == e.cfg_id)
                            .cloned()
                            .unwrap_or_else(|| VstRuntime::loading(e.cfg_id))
                    })
                    .collect();
                s.plugins = entries;
                s.fails = 0;
                return true;
            }
        }
        self.kill_vst(id);
        self.spawn_seq += 1;
        let runtime = entries.iter().map(|e| VstRuntime::loading(e.cfg_id)).collect();
        self.vsts.insert(
            id,
            VstSlot {
                slot: Slot::new(),
                node: vst_node_name(id, self.spawn_seq),
                stdin: None,
                plugins: entries,
                caps: None,
                runtime,
                fails,
                link_cancel: None,
                reader_cancel: Rc::new(Cell::new(false)),
            },
        );
        if self.predecessor_running(id) {
            // Launched by launch_pending_vst once the old host has saved
            // its plugin state and exited (or been killed).
            return true;
        }
        if self.spawn_vst(id) {
            true
        } else {
            self.vsts.remove(&id);
            false
        }
    }

    fn predecessor_running(&mut self, id: u64) -> bool {
        let Some(list) = self.retiring.get_mut(&id) else {
            return false;
        };
        list.retain(|f| f.get());
        if list.is_empty() {
            self.retiring.remove(&id);
            return false;
        }
        true
    }

    /// Launch a channel's VST host that was waiting for its predecessor,
    /// once no predecessor is running anymore.
    pub fn launch_pending_vst(&mut self, id: u64) {
        if self.predecessor_running(id) {
            return;
        }
        let waiting = self
            .vsts
            .get(&id)
            .is_some_and(|s| s.slot.pid == 0 && s.slot.alive.get());
        if !waiting || self.spawn_vst(id) {
            return;
        }
        self.vsts.remove(&id);
        // Rewire the channel without the rack; deferred because the caller
        // holds the audio manager's state borrowed.
        if let Some(h) = self.handler.clone() {
            glib::idle_add_local_once(move || h(FxEvent::VstHostDied(id)));
        }
    }

    /// Start the helper process for the (waiting) slot of channel `id` and
    /// send it the slot's plugin set.
    fn spawn_vst(&mut self, id: u64) -> bool {
        let dir = fx_dir();
        let _ = fs::create_dir_all(&dir);
        let script = dir.join("vsthost.py");
        if fs::write(&script, VSTHOST_SCRIPT).is_err() {
            return false;
        }
        let Some(python) = glib::find_program_in_path("python3") else {
            return false;
        };
        let state_dir = vst_state_dir(id);
        let _ = fs::create_dir_all(&state_dir);
        let handler = self.handler.clone();
        let Some(s) = self.vsts.get_mut(&id) else {
            return false;
        };
        let Some((pid, stdin, stdout_fd)) = spawn_child_piped(
            &[
                python.display().to_string(),
                script.display().to_string(),
                s.node.clone(),
                state_dir.display().to_string(),
            ],
            &format!("gleem-crossfade-vst-ch{id}.log"),
        ) else {
            return false;
        };
        s.slot.pid = pid;
        s.stdin = Some(stdin);
        watch_child(
            handler.clone(),
            &s.slot,
            FxEvent::VstHostDied(id),
            Some(FxEvent::VstHostExited(id)),
            true,
        );
        // Forward every protocol line back through the event handler (which
        // re-enters handle_vst_reply outside of any Inner borrow).
        if let Some(handler) = handler {
            watch_lines(stdout_fd, s.reader_cancel.clone(), move |line| {
                handler(FxEvent::VstReply(id, line))
            });
        } else {
            unsafe {
                libc::close(stdout_fd);
            }
        }
        let plugins: Vec<&serde_json::Value> = s.plugins.iter().map(|p| &p.json).collect();
        let msg = serde_json::json!({ "cmd": "load", "plugins": plugins });
        s.send(&msg.to_string());
        true
    }

    /// Push a parameter value into the running rack.
    pub fn set_vst_param(&mut self, id: u64, cfg_id: u64, index: u32, value: f64) {
        let Some(slot) = self.vsts.get_mut(&id) else {
            return;
        };
        let msg = serde_json::json!({
            "cmd": "set", "cfg_id": cfg_id, "param": index, "value": value,
        });
        slot.send(&msg.to_string());
        // Mirror into the load payload (a host still waiting to launch
        // loads it) and the runtime cache (a dialog rebuild shows it).
        if let Some(p) = slot.plugins.iter_mut().find(|p| p.cfg_id == cfg_id)
            && let Some(params) = p.json["params"].as_object_mut()
        {
            params.insert(index.to_string(), serde_json::json!(value));
        }
        if let Some(rt) = slot.runtime.iter_mut().find(|r| r.cfg_id == cfg_id)
            && let Some(p) = rt.params.iter_mut().find(|p| p.index == index) {
                p.value = value;
            }
    }

    /// Process a protocol line from a helper.
    pub fn handle_vst_reply(&mut self, id: u64, line: &str) -> VstReplyOutcome {
        let mut outcome = VstReplyOutcome::default();
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            return outcome;
        };
        let Some(slot) = self.vsts.get_mut(&id) else {
            return outcome;
        };
        match v["reply"].as_str() {
            Some("ready") => {
                slot.caps = Some(
                    v["caps"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|c| c.as_str().map(str::to_string))
                        .collect(),
                );
            }
            Some("loaded") => {
                for item in v["plugins"].as_array().into_iter().flatten() {
                    let Some(cfg_id) = item["cfg_id"].as_u64() else {
                        continue;
                    };
                    let Some(rt) = slot.runtime.iter_mut().find(|r| r.cfg_id == cfg_id)
                    else {
                        continue;
                    };
                    if item["ok"].as_bool() == Some(true) {
                        rt.state = VstState::Loaded;
                        rt.has_ui = item["has_ui"].as_bool().unwrap_or(false);
                        rt.params = item["params"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|p| {
                                Some(VstParamInfo {
                                    index: p["index"].as_u64()? as u32,
                                    name: p["name"]
                                        .as_str()
                                        .unwrap_or("Parameter")
                                        .to_string(),
                                    min: p["min"].as_f64().unwrap_or(0.0),
                                    max: p["max"].as_f64().unwrap_or(1.0),
                                    value: p["value"].as_f64().unwrap_or(0.0),
                                    toggled: p["toggled"].as_bool().unwrap_or(false),
                                    integer: p["integer"].as_bool().unwrap_or(false),
                                })
                            })
                            .collect();
                    } else {
                        rt.state = VstState::Failed(
                            item["error"]
                                .as_str()
                                .unwrap_or("Could not load the plugin")
                                .to_string(),
                        );
                    }
                }
                outcome.structure_changed = true;
            }
            Some("latency") => {
                let sample_rate = v["sample_rate"].as_f64().unwrap_or(0.0);
                for item in v["plugins"].as_array().into_iter().flatten() {
                    let (Some(cfg_id), Some(frames)) =
                        (item["cfg_id"].as_u64(), item["frames"].as_u64())
                    else {
                        continue;
                    };
                    let latency = Some(Latency {
                        frames: u32::try_from(frames).unwrap_or(u32::MAX),
                        sample_rate,
                    });
                    if let Some(rt) = slot.runtime.iter_mut().find(|r| r.cfg_id == cfg_id)
                        && rt.latency != latency
                    {
                        rt.latency = latency;
                        outcome.structure_changed = true;
                    }
                }
            }
            Some("param") => {
                // Edited in the plugin's native window; mirror + persist.
                if let (Some(cfg_id), Some(index), Some(value)) = (
                    v["cfg_id"].as_u64(),
                    v["param"].as_u64(),
                    v["value"].as_f64(),
                ) {
                    let index = index as u32;
                    if let Some(rt) =
                        slot.runtime.iter_mut().find(|r| r.cfg_id == cfg_id)
                        && let Some(p) = rt.params.iter_mut().find(|p| p.index == index)
                        {
                            p.value = value;
                        }
                    outcome.params.push((cfg_id, index, value));
                }
            }
            Some("error" | "fatal") => {
                if let Some(e) = v["error"].as_str() {
                    eprintln!("gleem-crossfade: VST host for channel {id}: {e}");
                }
            }
            _ => {}
        }
        outcome
    }

    /// Open (or close) a plugin's own editor window inside the helper.
    pub fn show_vst_ui(&mut self, id: u64, cfg_id: u64, on: bool) {
        let Some(slot) = self.vsts.get_mut(&id) else {
            return;
        };
        let msg = serde_json::json!({ "cmd": "show_ui", "cfg_id": cfg_id, "on": on });
        slot.send(&msg.to_string());
    }

    /// Keep trying to wire VSTIn.monitor → VST host → chain sink until all
    /// four links are confirmed by `pw-link -l` (the helper's JACK ports
    /// appear some time after it starts). `pw-link`'s own exit status is
    /// not trusted: "File exists" only means *a* matching link exists.
    pub fn start_vst_links(&mut self, id: u64) {
        let Some(c) = self.vsts.get_mut(&id) else {
            return;
        };
        if let Some(old) = c.link_cancel.take() {
            old.set(true);
        }
        let cancel = Rc::new(Cell::new(false));
        c.link_cancel = Some(cancel.clone());
        let vstin = vstin_sink_name(id);
        let vst = c.node.clone();
        let sink = chain_sink_name(id);
        let pairs = [
            (format!("{vstin}:monitor_FL"), format!("{vst}:audio-in1")),
            (format!("{vstin}:monitor_FR"), format!("{vst}:audio-in2")),
            (format!("{vst}:audio-out1"), format!("{sink}:playback_FL")),
            (format!("{vst}:audio-out2"), format!("{sink}:playback_FR")),
        ];
        let mut script = String::new();
        for (out, inp) in &pairs {
            script.push_str(&format!("pw-link '{out}' '{inp}' >/dev/null 2>&1; "));
        }
        script.push_str("pw-link -l; exit 0");
        let alive = c.slot.alive.clone();
        let handler = self.handler.clone();
        let tries = Rc::new(Cell::new(0u32));
        let done = Rc::new(Cell::new(false));
        let pairs = Rc::new(pairs);
        glib::timeout_add_local(Duration::from_millis(800), move || {
            if cancel.get() || done.get() || !alive.get() {
                return glib::ControlFlow::Break;
            }
            tries.set(tries.get() + 1);
            if tries.get() > 40 {
                // The node never became linkable; give up so the channel
                // can be rewired without the rack.
                if let Some(h) = &handler {
                    h(FxEvent::VstHostDied(id));
                }
                return glib::ControlFlow::Break;
            }
            let proc = gio::Subprocess::newv(
                &["sh".as_ref(), "-c".as_ref(), script.as_ref()],
                gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_SILENCE,
            );
            if let Ok(proc) = proc {
                let done = done.clone();
                let pairs = pairs.clone();
                proc.communicate_utf8_async(
                    None,
                    None::<&gio::Cancellable>,
                    move |res| {
                        if let Ok((Some(out), _)) = res
                            && links_present(&out, &pairs[..])
                        {
                            done.set(true);
                        }
                    },
                );
            }
            glib::ControlFlow::Continue
        });
    }

    // ---- Lifecycle ---------------------------------------------------------

    pub fn remove_channel(&mut self, id: u64) {
        self.ensure_chain(id, None);
        self.kill_vst(id);
        let _ = fs::remove_file(fx_dir().join(format!("ch{id}.conf")));
        let _ = fs::remove_dir_all(vst_state_dir(id));
    }

    /// Stop every helper. Returns the exit flags of those still running
    /// (each turns false once its process is gone, at the latest
    /// `EXIT_GRACE` plus a SIGKILL from now); see `when_exited`.
    pub fn shutdown_all(&mut self) -> Vec<Rc<Cell<bool>>> {
        let mut flags = Vec::new();
        for (_, c) in self.chains.drain() {
            flags.extend(c.slot.kill());
        }
        let ids: Vec<u64> = self.vsts.keys().copied().collect();
        for id in ids {
            self.kill_vst(id);
        }
        for list in self.retiring.values_mut() {
            list.retain(|f| f.get());
            flags.extend(list.iter().cloned());
        }
        flags
    }
}

/// Run `done` once every flag from `shutdown_all` has turned false.
pub fn when_exited(flags: Vec<Rc<Cell<bool>>>, done: impl FnOnce() + 'static) {
    if flags.iter().all(|f| !f.get()) {
        done();
        return;
    }
    let mut done = Some(done);
    glib::timeout_add_local(Duration::from_millis(50), move || {
        if flags.iter().any(|f| f.get()) {
            return glib::ControlFlow::Continue;
        }
        if let Some(done) = done.take() {
            done();
        }
        glib::ControlFlow::Break
    });
}

/// Whether `pw-link -l` output shows every (output port, input port) pair
/// linked. The listing prints each port unindented, followed by its links
/// as indented `|-> peer` (output side) or `|<- peer` (input side) lines.
fn links_present(listing: &str, pairs: &[(String, String)]) -> bool {
    let mut found: HashSet<(&str, &str)> = HashSet::new();
    let mut port: Option<&str> = None;
    for line in listing.lines() {
        let trimmed = line.trim();
        if let Some(peer) = trimmed.strip_prefix("|->") {
            if let Some(p) = port {
                found.insert((p, peer.trim()));
            }
        } else if let Some(peer) = trimmed.strip_prefix("|<-") {
            if let Some(p) = port {
                found.insert((peer.trim(), p));
            }
        } else if !line.starts_with(char::is_whitespace) && !trimmed.is_empty() {
            port = Some(trimmed);
        }
    }
    pairs
        .iter()
        .all(|(o, i)| found.contains(&(o.as_str(), i.as_str())))
}

/// Kill VST hosts left behind by an earlier session of this app. They are
/// normally taken down by PR_SET_PDEATHSIG, but a host hanging in its
/// shutdown survives it (older hosts had no watchdog), keeps its plugins
/// and ports, and holds on to its JACK client. Hosts are recognized by
/// running this config directory's copy of the script; hosts whose parent
/// is a running Crossfade (another instance) are left alone.
pub fn reap_orphans() {
    let script = fx_dir().join("vsthost.py");
    let script = script.to_string_lossy();
    let me = std::process::id() as i32;
    let Ok(dir) = fs::read_dir("/proc") else {
        return;
    };
    let mut victims = Vec::new();
    for entry in dir.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let argv: Vec<&[u8]> = cmdline.split(|&b| b == 0).collect();
        let is_host = argv.get(1).is_some_and(|a| *a == script.as_bytes())
            && argv
                .get(2)
                .is_some_and(|a| a.starts_with(b"Crossfade_Ch"));
        if !is_host {
            continue;
        }
        let Some((ppid, start)) = proc_stat(pid) else {
            continue;
        };
        let parent_comm = fs::read_to_string(format!("/proc/{ppid}/comm")).unwrap_or_default();
        if ppid == me || parent_comm.trim() == "gleem-crossfade" {
            continue;
        }
        eprintln!("gleem-crossfade: stopping effect host {pid} left over from an earlier session");
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
            libc::kill(pid, libc::SIGTERM);
        }
        victims.push((pid, start));
    }
    if victims.is_empty() {
        return;
    }
    glib::timeout_add_local_once(EXIT_GRACE, move || {
        for (pid, start) in victims {
            // Same process (pid not reused meanwhile)?
            if proc_stat(pid).is_some_and(|(_, s)| s == start) {
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    });
}

/// (parent pid, start time) of a process, from /proc/<pid>/stat.
fn proc_stat(pid: i32) -> Option<(i32, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may contain spaces and parentheses; fields after
    // the last ')' are plain: state ppid pgrp ... starttime (field 22).
    let rest = &stat[stat.rfind(')')? + 2..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let ppid = fields.get(1)?.parse().ok()?;
    let start = fields.get(19)?.parse().ok()?;
    Some((ppid, start))
}

/// Like `spawn_child` but with piped stdin/stdout for the JSON protocol
/// (stderr still goes to the log file).
fn spawn_child_piped(argv: &[String], log: &str) -> Option<(i32, ChildStdin, i32)> {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    match fs::File::create(glib::user_runtime_dir().join(log)) {
        Ok(f) => {
            cmd.stderr(Stdio::from(f));
        }
        Err(_) => {
            cmd.stderr(Stdio::null());
        }
    }
    cmd.process_group(0);
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let mut child = cmd.spawn().ok()?;
    let stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    Some((child.id() as i32, stdin, stdout.into_raw_fd()))
}

/// Deliver every line arriving on `fd` to `on_line`, polled from a main-loop
/// timer (this glib version exposes no fd-watch API). Owns the fd; closes it
/// and removes itself at EOF or when `cancel` is set.
fn watch_lines(fd: i32, cancel: Rc<Cell<bool>>, on_line: impl Fn(String) + 'static) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    let buf = std::cell::RefCell::new(Vec::<u8>::new());
    glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
        if cancel.get() {
            unsafe {
                libc::close(fd);
            }
            return glib::ControlFlow::Break;
        }
        let mut tmp = [0u8; 4096];
        let eof = loop {
            let n =
                unsafe { libc::read(fd, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len()) };
            if n > 0 {
                buf.borrow_mut().extend_from_slice(&tmp[..n as usize]);
            } else {
                break n == 0;
            }
        };
        loop {
            let line = {
                let mut b = buf.borrow_mut();
                let Some(pos) = b.iter().position(|&c| c == b'\n') else {
                    break;
                };
                let raw: Vec<u8> = b.drain(..=pos).collect();
                String::from_utf8(raw).ok()
            };
            if let Some(line) = line {
                let line = line.trim().to_string();
                if !line.is_empty() {
                    on_line(line);
                }
            }
        }
        if eof {
            unsafe {
                libc::close(fd);
            }
            return glib::ControlFlow::Break;
        }
        glib::ControlFlow::Continue
    });
}

/// Node labels and control of the input conditioning stage every chain
/// starts with: per lane, a polarity/balance stage and a gain stage. The
/// gain is split across both (the builtin `linear` plugin's multiplier
/// stops at ±10, +20 dB) as the square root of the input gain each.
const COND_NODES: [[&str; 2]; 2] = [["cond_l", "gain_l"], ["cond_r", "gain_r"]];
const COND_CONTROL: &str = "Mult";

/// The conditioning stage's control values for a channel:
/// (node label, control symbol, value).
pub fn conditioning_params(cfg: &ChannelConfig) -> Vec<(&'static str, &'static str, f64)> {
    let lanes = cfg.lane_gains();
    let mut out = Vec::with_capacity(4);
    for (lane, [cond, gain]) in lanes.iter().zip(COND_NODES) {
        let g = lane.abs().sqrt();
        out.push((cond, COND_CONTROL, if *lane < 0.0 { -g } else { g }));
        out.push((gain, COND_CONTROL, g));
    }
    out
}

/// Build the `pipewire -c` configuration hosting this channel's filter
/// chain. Returns None when the channel needs no chain at all: no active
/// effects and no input conditioning. Every chain starts with the
/// conditioning stage (input mapping, gain, balance, polarity), so its
/// controls can be changed live whenever a chain runs.
pub fn chain_conf(id: u64, cfg: &ChannelConfig, catalog: Option<&Catalog>) -> Option<String> {
    if !cfg.fx_active() && !cfg.conditioning_active() {
        return None;
    }

    let mut nodes = String::new();
    // ([left in, right in], [left out, right out]) of every stage after
    // the conditioning stage.
    let mut stages: Vec<([String; 2], [String; 2])> = Vec::new();

    // ---- Conditioning: (mapping →) polarity/balance → gain, per lane ----
    let mut links = String::new();
    for (node, control, value) in conditioning_params(cfg) {
        nodes.push_str(&format!(
            "                    {{ type = builtin name = {node} label = linear control = {{ \"{control}\" = {value:.6} }} }}\n"
        ));
    }
    for [cond, gain] in COND_NODES {
        links.push_str(&format!(
            "                    {{ output = \"{cond}:Out\" input = \"{gain}:In\" }}\n"
        ));
    }
    // One input side feeding both lanes goes through a copy node whose
    // output fans out; the other input is left unconnected.
    let inputs = match cfg.input_map {
        InputMap::Stereo => format!("\"{}:In\" \"{}:In\"", COND_NODES[0][0], COND_NODES[1][0]),
        map => {
            nodes.push_str("                    { type = builtin name = map label = copy }\n");
            for [cond, _] in COND_NODES {
                links.push_str(&format!(
                    "                    {{ output = \"map:Out\" input = \"{cond}:In\" }}\n"
                ));
            }
            if map == InputMap::Left {
                "\"map:In\" null".to_string()
            } else {
                "null \"map:In\"".to_string()
            }
        }
    };
    stages.push((
        [String::new(), String::new()],
        [format!("{}:Out", COND_NODES[0][1]), format!("{}:Out", COND_NODES[1][1])],
    ));

    for e in cfg.enabled_effects() {
        let Some(info) = catalog.and_then(|c| c.find(&e.uri)) else {
            // Plugin not installed (anymore): skip it, keep the chain alive.
            continue;
        };
        let uri = sanitize_uri(&e.uri);
        let controls: String = e
            .controls
            .iter()
            .filter(|(s, _)| info.controls.iter().any(|c| c.symbol.as_str() == s.as_str()))
            .map(|(s, v)| format!("\"{}\" = {:.6} ", sanitize_token(s), v))
            .collect();
        let control_block = if controls.is_empty() {
            String::new()
        } else {
            format!(" control = {{ {controls}}}")
        };
        if info.is_mono() {
            let (l, r) = (format!("fx{}_l", e.id), format!("fx{}_r", e.id));
            for n in [&l, &r] {
                nodes.push_str(&format!(
                    "                    {{ type = lv2 name = \"{n}\" plugin = \"{uri}\"{control_block} }}\n"
                ));
            }
            stages.push((
                [
                    format!("{l}:{}", sanitize_token(&info.audio_in[0])),
                    format!("{r}:{}", sanitize_token(&info.audio_in[0])),
                ],
                [
                    format!("{l}:{}", sanitize_token(&info.audio_out[0])),
                    format!("{r}:{}", sanitize_token(&info.audio_out[0])),
                ],
            ));
        } else {
            let n = format!("fx{}", e.id);
            nodes.push_str(&format!(
                "                    {{ type = lv2 name = \"{n}\" plugin = \"{uri}\"{control_block} }}\n"
            ));
            stages.push((
                [
                    format!("{n}:{}", sanitize_token(&info.audio_in[0])),
                    format!("{n}:{}", sanitize_token(&info.audio_in[1])),
                ],
                [
                    format!("{n}:{}", sanitize_token(&info.audio_out[0])),
                    format!("{n}:{}", sanitize_token(&info.audio_out[1])),
                ],
            ));
        }
    }

    for w in stages.windows(2) {
        for ch in 0..2 {
            links.push_str(&format!(
                "                    {{ output = \"{}\" input = \"{}\" }}\n",
                w[0].1[ch], w[1].0[ch]
            ));
        }
    }
    let last = &stages.last().unwrap().1;
    let sink = chain_sink_name(id);
    let source = chain_source_name(id);

    Some(format!(
        r#"# Generated by Crossfade; do not edit (rewritten on every change).
context.properties = {{
    log.level = 2
}}

context.spa-libs = {{
    audio.convert.* = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}}

context.modules = [
    {{ name = libpipewire-module-rt
        args = {{ nice.level = -11 }}
        flags = [ ifexists nofail ]
    }}
    {{ name = libpipewire-module-protocol-native }}
    {{ name = libpipewire-module-client-node }}
    {{ name = libpipewire-module-adapter }}

    {{ name = libpipewire-module-filter-chain
        args = {{
            node.description = "Crossfade Channel {id} Effects"
            media.name       = "Crossfade Channel {id} Effects"
            filter.graph = {{
                nodes = [
{nodes}                ]
                links = [
{links}                ]
                inputs  = [ {inputs} ]
                outputs = [ "{out_l}" "{out_r}" ]
            }}
            audio.channels = 2
            audio.position = [ FL FR ]
            capture.props = {{
                node.name           = "{sink}"
                node.description    = "Crossfade Ch {id} FX (internal)"
                media.class         = Audio/Sink
                state.restore-props = false
            }}
            playback.props = {{
                node.name           = "{source}"
                node.description    = "Crossfade Ch {id} FX Out (internal)"
                media.class         = Audio/Source
                state.restore-props = false
            }}
        }}
    }}
]
"#,
        out_l = last[0],
        out_r = last[1],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(cfg_id: u64, sig: &str) -> RackEntry {
        RackEntry {
            cfg_id,
            sig: sig.to_string(),
            json: serde_json::json!({ "cfg_id": cfg_id }),
        }
    }

    fn cmds(old: &[RackEntry], new: &[RackEntry]) -> Vec<String> {
        rack_edit_commands(old, new)
            .iter()
            .map(|c| match c["cmd"].as_str().unwrap() {
                "remove" => format!("remove {}", c["cfg_id"]),
                "add" => format!("add {}", c["plugin"]["cfg_id"]),
                "reorder" => format!("reorder {}", c["cfg_ids"]),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
    }

    #[test]
    fn rack_edits_are_minimal() {
        let (a, b, c) = (entry(1, "a"), entry(2, "b"), entry(3, "c"));
        // Unchanged: nothing to send.
        assert!(cmds(&[a.clone(), b.clone()], &[a.clone(), b.clone()]).is_empty());
        // Removal keeps the rest in place.
        assert_eq!(cmds(&[a.clone(), b.clone(), c.clone()], &[a.clone(), c.clone()]), ["remove 2"]);
        // Additions append; no reorder when they belong at the end.
        assert_eq!(cmds(std::slice::from_ref(&a), &[a.clone(), b.clone()]), ["add 2"]);
        // An addition in front needs a reorder.
        assert_eq!(
            cmds(std::slice::from_ref(&a), &[b.clone(), a.clone()]),
            ["add 2", "reorder [2,1]"]
        );
        // Swapping two plugins reloads neither.
        assert_eq!(cmds(&[a.clone(), b.clone()], &[b.clone(), a.clone()]), ["reorder [2,1]"]);
        // A changed binary/class for the same id is a reload.
        let a2 = entry(1, "a2");
        assert_eq!(cmds(&[a.clone(), b.clone()], &[a2, b.clone()]), [
            "remove 1",
            "add 1",
            "reorder [1,2]"
        ]);
    }

    #[test]
    fn links_are_checked_per_pair() {
        let listing = "\
Crossfade_Ch9_VSTIn:monitor_FL
  |-> Crossfade_Ch9_VST_7_2:audio-in1
Crossfade_Ch9_VSTIn:monitor_FR
  |-> Crossfade_Ch9_VST_7_1:audio-in2
Crossfade_Ch9_VST_7_2:audio-out1
  |-> Crossfade_Ch9_FX:playback_FL
Crossfade_Ch9_FX:playback_FL
  |<- Crossfade_Ch9_VST_7_2:audio-out1
";
        let pair = |o: &str, i: &str| (o.to_string(), i.to_string());
        assert!(links_present(
            listing,
            &[
                pair("Crossfade_Ch9_VSTIn:monitor_FL", "Crossfade_Ch9_VST_7_2:audio-in1"),
                pair("Crossfade_Ch9_VST_7_2:audio-out1", "Crossfade_Ch9_FX:playback_FL"),
            ]
        ));
        // Linked to the old host's port, not the new one's.
        assert!(!links_present(
            listing,
            &[pair("Crossfade_Ch9_VSTIn:monitor_FR", "Crossfade_Ch9_VST_7_2:audio-in2")]
        ));
    }

    #[test]
    fn latency_in_milliseconds() {
        let l = Latency { frames: 480, sample_rate: 48000.0 };
        assert!((l.millis() - 10.0).abs() < 1e-9);
        assert_eq!(Latency { frames: 480, sample_rate: 0.0 }.millis(), 0.0);
    }
}
