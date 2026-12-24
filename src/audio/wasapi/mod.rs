//! Windows backend: the WASAPI engine plus the Crossfade virtual audio
//! driver, behind the same API as the Linux `PulseManager`.
//!
//! ```text
//!  capture endpoint ─┐                         ┌─▶ monitor bus ──▶ headphones
//!  (or loopback of a ├──▶ engine thread (mix) ─┼─▶ stream bus ──▶ "Crossfade Stream Mix" (driver mic 0)
//!   "Crossfade       │                         ├─▶ mix bus    ──▶ "Crossfade Discord Mix" (driver mic N)
//!   Channel N")     ─┘                         └─▶ mix bus    ──▶ another hardware output
//! ```
//!
//! One bus per configured mix: hardware-output mixes play on a render
//! endpoint (master gain applied there), microphone mixes feed one of the
//! driver's fixed virtual microphones (master folded into the sends).
//!
//! Channels that expose a device (Virtual, App, catch-all) are backed by one
//! of the driver's fixed render endpoints ("Crossfade Channel N"), recorded
//! through WASAPI loopback. App channels pin matching processes to their
//! endpoint through the per-app default-device policy — the same mechanism
//! as Windows' "App volume and device preferences".
//!
//! Everything here runs on the GTK main thread; only the engine has its own
//! (real-time) thread. A 30 Hz poll drains engine events and picks up
//! endpoint and session changes.

mod devices;
mod driver;
mod engine;
mod fxhost;
mod namer;
mod policy;
mod sessions;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::glib;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};

use self::devices::{Devices, Endpoint};
use self::driver::{DriverRole, MAX_MICS, MAX_SLOTS};
use self::engine::{Command, Engine, EngineEvent, InputSpec, MixOut, Processing};
use self::fxhost::{Ensure, FxHosts, HostEvent};
pub use self::fxhost::probe as probe_vst;
use self::policy::AppRouting;
use self::sessions::Sessions;
use super::{AudioEvent, MixId, SinkEntry, SourceEntry, is_elgato_wave, is_wave_xlr};
use crate::config::{self, Assignment, Config, InputMap, MeterTap, MixKind};

/// Sources that record a render endpoint ("monitors") are named with this
/// prefix in front of the endpoint id.
const LOOPBACK_PREFIX: &str = "loopback:";
const POLL_INTERVAL: Duration = Duration::from_millis(33);
const SESSION_INTERVAL: Duration = Duration::from_secs(1);
/// Endpoint notifications come in bursts (and property changes can be
/// chatty); re-enumerate at most this often.
const DEVICE_DEBOUNCE: Duration = Duration::from_millis(250);

/// Endpoint names last requested from the naming service: render slots,
/// mic slots.
type NameRequest = (Vec<(u8, String)>, Vec<(u8, String)>);

/// Fader position → linear gain, on PulseAudio's cubic software-volume
/// curve so the faders feel the same on both platforms.
fn gain(v: f64, muted: bool) -> f32 {
    if muted {
        0.0
    } else {
        v.clamp(0.0, 1.0).powi(3) as f32
    }
}

struct Inner {
    config: Rc<RefCell<Config>>,
    handler: Option<Rc<dyn Fn(AudioEvent)>>,
    devices: Option<Devices>,
    sessions: Option<Sessions>,
    routing: Option<AppRouting>,
    engine: Option<Engine>,
    /// Per-channel VST3 hosts.
    fx: FxHosts,
    endpoints: Vec<Endpoint>,
    default_render: Option<String>,
    default_capture: Option<String>,
    /// Live playback sessions: pid → application name.
    apps: BTreeMap<u32, String>,
    /// Processes we pinned to a Crossfade endpoint (pid → endpoint id).
    routes: HashMap<u32, String>,
    /// Endpoint names last requested from the naming service, and when.
    names_requested: Option<(NameRequest, Instant)>,
    poll: Option<glib::SourceId>,
    last_device_scan: Instant,
    last_session_scan: Instant,
}

#[derive(Clone)]
pub struct WasapiManager {
    inner: Rc<RefCell<Inner>>,
}

impl WasapiManager {
    pub fn new(config: Rc<RefCell<Config>>) -> Self {
        Self {
            inner: Rc::new(RefCell::new(Inner {
                config,
                handler: None,
                devices: None,
                sessions: None,
                routing: None,
                engine: None,
                fx: FxHosts::new(),
                endpoints: Vec::new(),
                default_render: None,
                default_capture: None,
                apps: BTreeMap::new(),
                routes: HashMap::new(),
                names_requested: None,
                poll: None,
                last_device_scan: Instant::now(),
                last_session_scan: Instant::now(),
            })),
        }
    }

    pub fn set_event_handler(&self, f: impl Fn(AudioEvent) + 'static) {
        self.inner.borrow_mut().handler = Some(Rc::new(f));
    }

    fn emit(&self, ev: AudioEvent) {
        let handler = self.inner.borrow().handler.clone();
        if let Some(h) = handler {
            glib::idle_add_local_once(move || h(ev));
        }
    }

    /// (Re)start: enumerate devices, check for the driver, start the engine
    /// and wire every channel.
    pub fn connect_server(&self) {
        self.stop_engine();
        // GTK may already have initialized the main thread's apartment
        // (OLE drag and drop); either way COM is usable afterwards.
        // SAFETY: per-thread COM initialization.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let devices = match Devices::new() {
            Ok(d) => d,
            Err(e) => {
                self.emit(AudioEvent::Failed(format!(
                    "Could not access the Windows audio system: {e}"
                )));
                return;
            }
        };
        let problem = match driver::state() {
            driver::DriverState::Running => None,
            driver::DriverState::Missing => Some(
                "The Crossfade virtual audio driver is not installed. Install it with \
                 the driver setup from the Crossfade download, then press Retry."
                    .to_string(),
            ),
            driver::DriverState::Problem(driver::PROBLEM_UNSIGNED) => Some(
                "Windows blocked the Crossfade virtual audio driver because it is not \
                 signed by Microsoft. Development builds only load in test-signing mode \
                 (see driver/README.md)."
                    .to_string(),
            ),
            driver::DriverState::Problem(code) => Some(format!(
                "The Crossfade virtual audio driver did not start (Device Manager \
                 reports problem code {code})."
            )),
        };
        if let Some(msg) = problem
            && std::env::var_os("CROSSFADE_ALLOW_NO_DRIVER").is_none()
        {
            self.emit(AudioEvent::Failed(msg));
            return;
        }
        {
            let mut inner = self.inner.borrow_mut();
            inner.devices = Some(devices);
            inner.sessions = Sessions::new().ok();
            inner.routing = AppRouting::new();
            if inner.routing.is_none() {
                eprintln!("gleem-crossfade: per-app routing is unavailable on this Windows build");
            }
            inner.engine = Some(Engine::start());
        }
        self.refresh_devices();
        self.assign_slots();
        self.adopt_stale_routes();
        self.apply_mixes();

        let ids: Vec<u64> = self.inner.borrow().config.borrow().channels.iter().map(|c| c.id).collect();
        for id in ids {
            self.rebuild_channel(id);
        }
        self.scan_sessions();
        self.start_poll();
        self.emit(AudioEvent::Ready);
        self.emit(AudioEvent::DevicesChanged);
    }

    fn stop_engine(&self) {
        let mut inner = self.inner.borrow_mut();
        if let Some(id) = inner.poll.take() {
            id.remove();
        }
        if let Some(mut engine) = inner.engine.take() {
            engine.stop();
        }
        // Their audio paths went with the engine; channels start new hosts
        // when they are wired again.
        inner.fx.shutdown_all();
    }

    fn send(&self, cmd: Command) {
        if let Some(engine) = &self.inner.borrow().engine {
            engine.send(cmd);
        }
    }

    fn start_poll(&self) {
        let weak = Rc::downgrade(&self.inner);
        let id = glib::timeout_add_local(POLL_INTERVAL, move || {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            WasapiManager { inner }.poll();
            glib::ControlFlow::Continue
        });
        self.inner.borrow_mut().poll = Some(id);
    }

    fn poll(&self) {
        let events = self
            .inner
            .borrow()
            .engine
            .as_ref()
            .map(Engine::events)
            .unwrap_or_default();
        for ev in events {
            match ev {
                EngineEvent::Levels(levels) => {
                    for (target, mut v) in levels {
                        // Post-fader channel meters: scale by the send.
                        if let super::LevelTarget::Channel(id) = target {
                            let g = self.inner.borrow().config.borrow().meter_gain(id);
                            v.iter_mut().for_each(|p| *p = (*p * g).clamp(0.0, 1.0));
                        }
                        self.emit(AudioEvent::Level(target, v));
                    }
                }
                EngineEvent::Warning(msg) => eprintln!("gleem-crossfade: {msg}"),
                EngineEvent::FxStalled(id) => {
                    eprintln!("gleem-crossfade: the plugin host of channel {id} stopped responding");
                    self.inner.borrow_mut().fx.kill(id);
                    self.sync_fx(id);
                    self.emit(AudioEvent::VstChanged(id));
                }
            }
        }
        self.poll_fx();

        let now = Instant::now();
        let devices_dirty = {
            let inner = self.inner.borrow();
            now - inner.last_device_scan >= DEVICE_DEBOUNCE
                && inner.devices.as_ref().is_some_and(Devices::take_dirty)
        };
        if devices_dirty {
            self.inner.borrow_mut().last_device_scan = now;
            self.refresh_devices();
            // Device ids resolve differently now (driver endpoints appeared,
            // the default output changed, …); re-send every input. The
            // engine ignores inputs that did not change.
            let ids: Vec<u64> =
                self.inner.borrow().config.borrow().channels.iter().map(|c| c.id).collect();
            for id in ids {
                self.send_input(id);
            }
            // The driver may have appeared (or been updated to more
            // microphones): mixes still without a microphone get one now.
            self.assign_mic_slots();
            self.send_mixes();
            self.sync_endpoint_names();
            self.emit(AudioEvent::DevicesChanged);
        }

        let sessions_due = now - self.inner.borrow().last_session_scan >= SESSION_INTERVAL;
        if sessions_due {
            self.inner.borrow_mut().last_session_scan = now;
            self.scan_sessions();
        }
    }

    fn refresh_devices(&self) {
        let mut inner = self.inner.borrow_mut();
        let Some(devices) = &inner.devices else {
            return;
        };
        let endpoints = devices.enumerate();
        let default_render = devices.default_endpoint(true);
        let default_capture = devices.default_endpoint(false);
        inner.endpoints = endpoints;
        inner.default_render = default_render;
        inner.default_capture = default_capture;
    }

    // ---- Channel wiring -------------------------------------------------------

    /// Give every channel one of the driver's render endpoints, keeping
    /// previous assignments so the system default output survives restarts.
    fn assign_slots(&self) {
        let inner = self.inner.borrow();
        let mut cfg = inner.config.borrow_mut();
        let mut used = [false; MAX_SLOTS];
        for ch in &mut cfg.channels {
            match ch.device_slot {
                Some(s) if (s as usize) < MAX_SLOTS && !used[s as usize] => used[s as usize] = true,
                _ => ch.device_slot = None,
            }
        }
        for ch in &mut cfg.channels {
            if ch.device_slot.is_none()
                && let Some(free) = used.iter().position(|u| !u)
            {
                used[free] = true;
                ch.device_slot = Some(free as u8);
            }
        }
    }

    /// Have the naming service call each channel's output after the channel
    /// ("Crossfade: Game"), and free outputs "Crossfade Channel N" again.
    /// Requests only go out when Windows' names differ from the wanted
    /// ones, so this is cheap to call after every change; a request that
    /// did not take effect (no service) is retried at most every 30 s.
    fn sync_endpoint_names(&self) {
        const RETRY: Duration = Duration::from_secs(30);
        // Microphones: named after the mix holding the slot; slots without
        // a mix (and mixes whose name is the default anyway) keep the
        // default name. Only drivers with the microphone pool (and so a
        // naming service that knows "m<slot>" lines) get mic names: an
        // older service would reject the whole request.
        let mics: Vec<(u8, String)> = {
            let inner = self.inner.borrow();
            let pool = inner
                .endpoints
                .iter()
                .any(|e| matches!(e.role, Some(DriverRole::Mic(s)) if s >= 2));
            let cfg = inner.config.borrow();
            (0..if pool { MAX_MICS as u8 } else { 0 })
                .map(|slot| {
                    let name = cfg
                        .mixes
                        .iter()
                        .find(|m| !m.is_output() && m.mic_slot == Some(slot))
                        .map(|m| namer::mic_endpoint_name(&m.mic_description()))
                        .filter(|n| *n != namer::default_mic_name(slot))
                        .unwrap_or_default();
                    (slot + 1, name)
                })
                .collect()
        };
        let wanted: Vec<(u8, String)> = {
            let inner = self.inner.borrow();
            let cfg = inner.config.borrow();
            (0..MAX_SLOTS as u8)
                .map(|slot| {
                    let name = cfg
                        .channels
                        .iter()
                        .find(|c| {
                            c.device_slot == Some(slot)
                                && c.assignment.as_ref().is_some_and(Assignment::provides_device)
                        })
                        .map(|c| namer::channel_endpoint_name(&c.name))
                        .unwrap_or_default();
                    (slot + 1, name)
                })
                .collect()
        };
        let mismatch = {
            let inner = self.inner.borrow();
            wanted.iter().any(|(slot, name)| {
                let expected = if name.is_empty() {
                    format!("Crossfade Channel {slot}")
                } else {
                    name.clone()
                };
                // Windows shows "<description> (Crossfade Virtual Audio)".
                inner
                    .endpoints
                    .iter()
                    .find(|e| e.role == Some(DriverRole::Channel(slot - 1)))
                    .is_some_and(|e| e.name != expected && !e.name.starts_with(&format!("{expected} (")))
            }) || mics.iter().any(|(slot, name)| {
                let expected = if name.is_empty() {
                    namer::default_mic_name(slot - 1)
                } else {
                    name.clone()
                };
                inner
                    .endpoints
                    .iter()
                    .find(|e| e.role == Some(DriverRole::Mic(slot - 1)))
                    .is_some_and(|e| e.name != expected && !e.name.starts_with(&format!("{expected} (")))
            })
        };
        let mut inner = self.inner.borrow_mut();
        if !mismatch {
            inner.names_requested = None;
            return;
        }
        let request = (wanted, mics);
        if let Some((last, at)) = &inner.names_requested
            && *last == request
            && at.elapsed() < RETRY
        {
            return;
        }
        inner.names_requested = Some((request.clone(), Instant::now()));
        namer::request(request.0, request.1);
    }

    fn slot_endpoint(&self, slot: u8) -> Option<String> {
        self.inner
            .borrow()
            .endpoints
            .iter()
            .find(|e| e.role == Some(DriverRole::Channel(slot)))
            .map(|e| e.id.clone())
    }

    fn channel_slot_endpoint(&self, id: u64) -> Option<String> {
        let slot = self.inner.borrow().config.borrow().channel(id)?.device_slot?;
        self.slot_endpoint(slot)
    }

    fn input_spec(&self, id: u64) -> Option<InputSpec> {
        let assignment = self
            .inner
            .borrow()
            .config
            .borrow()
            .channel(id)?
            .assignment
            .clone()?;
        match assignment {
            Assignment::Source { name } => Some(match name.strip_prefix(LOOPBACK_PREFIX) {
                Some(render) => InputSpec::Loopback(render.to_string()),
                None => InputSpec::Capture(name),
            }),
            a if a.provides_device() => self.channel_slot_endpoint(id).map(InputSpec::Loopback),
            _ => None,
        }
    }

    fn send_input(&self, id: u64) {
        let input = self.input_spec(id);
        self.send(Command::SetInput { id, input });
    }

    fn send_gains(&self, id: u64) {
        let gains = {
            let inner = self.inner.borrow();
            let cfg = inner.config.borrow();
            if cfg.channel(id).is_none() {
                return;
            }
            cfg.mixes
                .iter()
                .filter_map(|m| {
                    let (v, muted) = cfg.send_levels(id, m.id)?;
                    Some((m.id, gain(v, muted)))
                })
                .collect()
        };
        self.send(Command::SetGains { id, gains });
    }

    /// Recreate the routing for one channel from its config (or tear it
    /// down if the channel was removed).
    pub fn rebuild_channel(&self, id: u64) {
        let exists = self.inner.borrow().config.borrow().channel(id).is_some();
        if !exists {
            self.send(Command::Remove(id));
            self.inner.borrow_mut().fx.forget_channel(id);
            self.reconcile_apps();
            self.sync_endpoint_names();
            return;
        }
        let needs_slot = self
            .inner
            .borrow()
            .config
            .borrow()
            .channel(id)
            .is_some_and(|c| c.device_slot.is_none());
        if needs_slot {
            self.assign_slots();
        }
        self.send_input(id);
        self.send_gains(id);
        self.send_processing(id);
        self.sync_fx(id);
        self.reconcile_apps();
        self.sync_endpoint_names();
    }

    /// Hand a channel's input conditioning, lip-sync delay and meter tap
    /// to the engine.
    fn send_processing(&self, id: u64) {
        let processing = {
            let inner = self.inner.borrow();
            let cfg = inner.config.borrow();
            let Some(c) = cfg.channel(id) else {
                return;
            };
            let [l, r] = c.lane_gains();
            Processing {
                mono_from: match c.input_map {
                    InputMap::Stereo => None,
                    InputMap::Left => Some(0),
                    InputMap::Right => Some(1),
                },
                gains: [l as f32, r as f32],
                delay: (c.delay_ms * engine::RATE / 1000) as usize,
                delayed: cfg.mixes.iter().map(|m| m.id).filter(|&m| cfg.delays_send(id, m)).collect(),
                meter_input: c.meter_tap == MeterTap::Input,
            }
        };
        self.send(Command::SetProcessing { id, processing });
    }

    /// Lip-sync delays (the engine has no loopback latency to configure).
    pub fn apply_latency(&self) {
        let ids: Vec<u64> = self.inner.borrow().config.borrow().channels.iter().map(|c| c.id).collect();
        for id in ids {
            self.send_processing(id);
        }
    }

    /// Input mapping, gain, balance and polarity of a channel.
    pub fn apply_conditioning(&self, id: u64) {
        self.send_processing(id);
    }

    /// Point a channel's meter at its configured tap.
    pub fn apply_meter_tap(&self, id: u64) {
        self.send_processing(id);
    }

    // ---- VST effects ----------------------------------------------------------------

    /// Start, restart or stop the channel's plugin host to match its
    /// config. Until a new host is ready the channel plays dry.
    fn sync_fx(&self, id: u64) {
        let cfg = self.inner.borrow().config.borrow().channel(id).cloned();
        let Some(cfg) = cfg else {
            return;
        };
        let result = self.inner.borrow_mut().fx.ensure(id, &cfg);
        if result == Ensure::Restarted {
            self.send(Command::SetFx { id, fx: None });
            self.emit(AudioEvent::VstChanged(id));
        }
    }

    fn poll_fx(&self) {
        let events = self.inner.borrow_mut().fx.poll();
        for ev in events {
            match ev {
                HostEvent::Ready(id, link) => self.send(Command::SetFx { id, fx: Some(link) }),
                HostEvent::Reply(id, outcome) => {
                    if !outcome.params.is_empty() {
                        // Edits made in a plugin's own window: persist them
                        // like slider changes.
                        {
                            let inner = self.inner.borrow();
                            let mut cfg = inner.config.borrow_mut();
                            if let Some(ch) = cfg.channel_mut(id) {
                                for (cfg_id, index, value) in &outcome.params {
                                    if let Some(p) = ch.vst_mut(*cfg_id) {
                                        p.params.insert(index.to_string(), *value);
                                    }
                                }
                            }
                        }
                        self.emit(AudioEvent::VstParams(id, outcome.params));
                    }
                    if outcome.structure_changed {
                        self.emit(AudioEvent::VstChanged(id));
                    }
                }
                HostEvent::Died(id) => {
                    eprintln!("gleem-crossfade: the plugin host of channel {id} exited");
                    self.send(Command::SetFx { id, fx: None });
                    self.sync_fx(id);
                    self.emit(AudioEvent::VstChanged(id));
                }
            }
        }
    }

    /// Apply a change to a channel's effects (plugins added, removed,
    /// reordered, switched or bypassed). Only the plugin host depends on
    /// them here; it is replaced, as the Windows host takes no live edits.
    pub fn apply_channel_effects(&self, id: u64) {
        self.sync_fx(id);
    }

    /// Runtime state (load status + parameters) of a channel's plugins.
    pub fn vst_runtime(&self, id: u64) -> Vec<crate::rack::VstRuntime> {
        self.inner.borrow().fx.runtime(id)
    }

    /// Push a parameter value into a channel's running host.
    pub fn set_vst_param(&self, channel: u64, cfg_id: u64, index: u32, value: f64) {
        self.inner.borrow_mut().fx.set_param(channel, cfg_id, index, value);
    }

    /// Open a plugin's own editor window (shown by its host).
    pub fn show_vst_ui(&self, channel: u64, cfg_id: u64) {
        self.inner.borrow_mut().fx.show_ui(channel, cfg_id);
    }

    pub fn apply_channel_mix(&self, id: u64, _mix: MixId) {
        self.send_gains(id);
    }

    fn all_gains(&self) {
        let ids: Vec<u64> = self.inner.borrow().config.borrow().channels.iter().map(|c| c.id).collect();
        for id in ids {
            self.send_gains(id);
        }
    }

    /// Apply a mix's master level: on the engine's output stage for a
    /// hardware output, folded into every send for a microphone mix.
    pub fn apply_master(&self, mix: MixId) {
        let output = {
            let inner = self.inner.borrow();
            let cfg = inner.config.borrow();
            cfg.mix(mix).map(|m| (m.is_output(), gain(m.volume, m.muted)))
        };
        match output {
            Some((true, g)) => self.send(Command::SetMasterGain { mix, gain: g }),
            Some((false, _)) => self.all_gains(),
            None => {}
        }
    }

    /// Bring the engine in line with `config.mixes`: buses for new mixes,
    /// none for removed ones, destinations for changed ones. Driver
    /// endpoints are static, so a microphone mix only claims a mic slot.
    pub fn apply_mixes(&self) {
        self.assign_mic_slots();
        self.send_mixes();
        let mixes: Vec<MixId> = self.inner.borrow().config.borrow().mixes.iter().map(|m| m.id).collect();
        for mix in mixes {
            self.apply_master(mix);
        }
        self.all_gains();
        // Which mixes a channel's lip-sync delay applies to depends on
        // their kind.
        self.apply_latency();
        self.sync_endpoint_names();
    }

    /// Route a hardware-output mix to its configured (or the default)
    /// output.
    pub fn setup_mix_output(&self, _mix: MixId) {
        self.send_mixes();
    }

    /// How many microphone mixes the driver can carry: all `MAX_MICS` once
    /// any microphone of the pool shows up, two for drivers from before
    /// it. Judged by the driver's generation, not by counting endpoints: a
    /// microphone the user disabled in Sound settings, or one that has not
    /// enumerated yet during a driver restart, is still there.
    pub fn max_virtual_mics(&self) -> Option<usize> {
        let inner = self.inner.borrow();
        let mics = || {
            inner.endpoints.iter().filter_map(|e| match e.role {
                Some(DriverRole::Mic(s)) => Some(s),
                _ => None,
            })
        };
        let legacy = mics().next().is_some() && mics().all(|s| s < 2);
        Some(if legacy { 2 } else { MAX_MICS })
    }

    /// Give every microphone mix a mic slot, keeping previous assignments
    /// so apps keep finding their microphone — also while that endpoint is
    /// missing (disabled, not enumerated yet, an older driver): dropping
    /// the slot would move the mix to another microphone for good. The
    /// Stream mix always owns slot 0 ("Crossfade Stream Mix"); slot 1
    /// ("Crossfade VOD Mix") goes to the VOD mix, and to other mixes only
    /// when every other slot is taken, so its default name rarely shows on
    /// the wrong mix. New slots are only handed out within what the driver
    /// can carry.
    fn assign_mic_slots(&self) {
        let available = self.max_virtual_mics().unwrap_or(MAX_MICS).min(MAX_MICS);
        let inner = self.inner.borrow();
        let mut cfg = inner.config.borrow_mut();
        let mut used = [false; MAX_MICS];
        used[0] = true;
        for m in &mut cfg.mixes {
            if m.is_output() {
                m.mic_slot = None;
            } else if m.id == MixId::STREAM {
                m.mic_slot = Some(0);
            }
        }
        for m in &mut cfg.mixes {
            if m.is_output() || m.id == MixId::STREAM {
                continue;
            }
            match m.mic_slot {
                Some(s) if (s as usize) < MAX_MICS && !used[s as usize] => used[s as usize] = true,
                _ => m.mic_slot = None,
            }
        }
        if let Some(vod) = cfg.mix_mut(MixId::VOD)
            && !vod.is_output()
            && vod.mic_slot.is_none()
            && !used[1]
            && available > 1
        {
            vod.mic_slot = Some(1);
            used[1] = true;
        }
        for m in &mut cfg.mixes {
            if m.is_output() || m.mic_slot.is_some() {
                continue;
            }
            let free = (2..available).chain((available > 1).then_some(1)).find(|&s| !used[s]);
            if let Some(s) = free {
                used[s] = true;
                m.mic_slot = Some(s as u8);
            }
        }
    }

    /// Tell the engine every mix and where it goes. Hardware outputs fall
    /// back to the system default while their device is absent — unless
    /// the default is one of our own endpoints, which would feed the mix
    /// back into itself.
    fn send_mixes(&self) {
        let mixes: Vec<(MixId, MixOut)> = {
            let inner = self.inner.borrow();
            let cfg = inner.config.borrow();
            let hardware = |id: &str| {
                inner
                    .endpoints
                    .iter()
                    .any(|e| e.is_render && e.role.is_none() && e.id == id)
            };
            cfg.mixes
                .iter()
                .filter_map(|m| match &m.kind {
                    MixKind::Output { device } => {
                        let target = device
                            .clone()
                            .filter(|d| hardware(d))
                            .or_else(|| inner.default_render.clone().filter(|d| hardware(d)));
                        Some((m.id, MixOut::Output(target)))
                    }
                    MixKind::VirtualMic => m.mic_slot.map(|slot| (m.id, MixOut::Mic(slot))),
                })
                .collect()
        };
        self.send(Command::SetMixes(mixes));
    }

    /// Release every per-app pin and stop the engine, then call `done`.
    pub fn shutdown(&self, done: Box<dyn Fn() + 'static>) {
        {
            let mut inner = self.inner.borrow_mut();
            let routes: Vec<u32> = inner.routes.drain().map(|(pid, _)| pid).collect();
            if let Some(routing) = &inner.routing {
                for pid in routes {
                    routing.set(pid, None);
                }
            }
        }
        self.stop_engine();
        done();
    }

    // ---- Per-app routing ----------------------------------------------------------

    fn is_driver_endpoint(&self, id: &str) -> bool {
        self.inner
            .borrow()
            .endpoints
            .iter()
            .any(|e| e.id == id && e.role.is_some())
    }

    /// Pins left behind by a crashed session look exactly like the user's
    /// own choices; treat every existing pin to one of our endpoints as
    /// ours, so the rules below may move or clear it.
    fn adopt_stale_routes(&self) {
        let apps = match self.inner.borrow_mut().sessions.as_mut() {
            Some(s) => s.scan(),
            None => return,
        };
        let pinned: Vec<(u32, String)> = {
            let inner = self.inner.borrow();
            let Some(routing) = &inner.routing else {
                return;
            };
            apps.keys().filter_map(|&pid| routing.get(pid).map(|e| (pid, e))).collect()
        };
        for (pid, endpoint) in pinned {
            if self.is_driver_endpoint(&endpoint) {
                self.inner.borrow_mut().routes.insert(pid, endpoint);
            }
        }
    }

    fn scan_sessions(&self) {
        let apps = match self.inner.borrow_mut().sessions.as_mut() {
            Some(s) => s.scan(),
            None => return,
        };
        let changed = {
            let mut inner = self.inner.borrow_mut();
            let old: BTreeSet<&String> = inner.apps.values().collect();
            let new: BTreeSet<&String> = apps.values().collect();
            let changed = old != new;
            inner.routes.retain(|pid, _| apps.contains_key(pid));
            inner.apps = apps;
            changed
        };
        self.reconcile_apps();
        if changed {
            self.emit(AudioEvent::DevicesChanged);
        }
    }

    /// Pin every playing process to the endpoint of the first App channel
    /// whose rules match it, else to the catch-all channel's. A process
    /// the user pinned to one of our endpoints by hand is left alone.
    fn reconcile_apps(&self) {
        let plan: Vec<(u32, Option<String>)> = {
            let inner = self.inner.borrow();
            let Some(routing) = &inner.routing else {
                return;
            };
            let cfg = inner.config.borrow();
            let catch_all = cfg.catch_all_channel().and_then(|c| c.device_slot);
            let mut plan = Vec::new();
            for (&pid, name) in &inner.apps {
                let wanted_slot = cfg
                    .channels
                    .iter()
                    .find(|c| {
                        matches!(c.assignment, Some(Assignment::App { .. }))
                            && c.assignment
                                .as_ref()
                                .is_some_and(|a| a.apps().iter().any(|r| config::app_matches(r, name)))
                    })
                    .and_then(|c| c.device_slot)
                    .or(catch_all);
                let wanted = wanted_slot.and_then(|slot| {
                    inner
                        .endpoints
                        .iter()
                        .find(|e| e.role == Some(DriverRole::Channel(slot)))
                        .map(|e| e.id.clone())
                });
                let current = routing.get(pid);
                let ours = inner.routes.get(&pid);
                let manual = current.as_ref().is_some_and(|c| {
                    ours != Some(c) && inner.endpoints.iter().any(|e| &e.id == c && e.role.is_some())
                });
                if manual {
                    continue;
                }
                match &wanted {
                    Some(w) if current.as_ref() != Some(w) => plan.push((pid, wanted.clone())),
                    None if ours.is_some() => plan.push((pid, None)),
                    _ => {}
                }
            }
            plan
        };
        if plan.is_empty() {
            return;
        }
        let mut inner = self.inner.borrow_mut();
        for (pid, target) in plan {
            let ok = inner
                .routing
                .as_ref()
                .is_some_and(|r| r.set(pid, target.as_deref()));
            if !ok {
                continue;
            }
            match target {
                Some(t) => {
                    inner.routes.insert(pid, t);
                }
                None => {
                    inner.routes.remove(&pid);
                }
            }
        }
    }

    // ---- Getters for the UI ----------------------------------------------------------

    pub fn sources(&self) -> Vec<SourceEntry> {
        let inner = self.inner.borrow();
        let mut out: Vec<SourceEntry> = inner
            .endpoints
            .iter()
            .filter(|e| e.role.is_none())
            .map(|e| SourceEntry {
                name: if e.is_render {
                    format!("{LOOPBACK_PREFIX}{}", e.id)
                } else {
                    e.id.clone()
                },
                description: if e.is_render {
                    format!("Monitor of {}", e.name)
                } else {
                    e.name.clone()
                },
                is_monitor: e.is_render,
                volume: e.volume,
                channels: e.channels,
                index: 0,
                card: None,
            })
            .collect();
        out.sort_by(|a, b| a.description.cmp(&b.description));
        out
    }

    pub fn output_sinks(&self) -> Vec<SinkEntry> {
        let inner = self.inner.borrow();
        let mut out: Vec<SinkEntry> = inner
            .endpoints
            .iter()
            .filter(|e| e.is_render && e.role.is_none())
            .map(sink_entry)
            .collect();
        out.sort_by(|a, b| a.description.cmp(&b.description));
        out
    }

    pub fn app_names(&self) -> Vec<String> {
        let inner = self.inner.borrow();
        let set: BTreeSet<String> = inner.apps.values().cloned().collect();
        set.into_iter().collect()
    }

    pub fn source_description(&self, name: &str) -> Option<String> {
        self.sources()
            .into_iter()
            .find(|s| s.name == name)
            .map(|s| s.description)
    }

    pub fn default_sink(&self) -> Option<String> {
        self.inner.borrow().default_render.clone()
    }

    pub fn default_source(&self) -> Option<String> {
        self.inner.borrow().default_capture.clone()
    }

    /// Unlike `output_sinks`/`sources`, these also see Crossfade's own devices.
    pub fn has_sink(&self, name: &str) -> bool {
        self.inner
            .borrow()
            .endpoints
            .iter()
            .any(|e| e.is_render && e.id == name)
    }

    pub fn has_source(&self, name: &str) -> bool {
        self.inner
            .borrow()
            .endpoints
            .iter()
            .any(|e| !e.is_render && e.id == name)
    }

    /// Endpoint id of the output device a channel exposes.
    pub fn channel_sink(&self, id: u64) -> Option<String> {
        self.channel_slot_endpoint(id)
    }

    /// How the channel's output endpoint is called in other apps. The
    /// driver's endpoints are fixed, so this is the endpoint's Windows name
    /// (e.g. "Crossfade Channel 3 (Crossfade Virtual Audio)"), not the
    /// channel's.
    pub fn channel_device_label(&self, id: u64) -> String {
        if let Some(name) = self.channel_slot_endpoint(id).and_then(|e| self.device_label(&e)) {
            return name;
        }
        match self.inner.borrow().config.borrow().channel(id).and_then(|c| c.device_slot) {
            Some(slot) => format!("Crossfade Channel {}", slot + 1),
            None => "a Crossfade Channel output".to_string(),
        }
    }

    /// Endpoint id of the "Crossfade Stream Mix" microphone.
    pub fn stream_mic(&self) -> Option<String> {
        self.mix_mic(MixId::STREAM)
    }

    /// Endpoint id of a microphone mix's virtual microphone.
    pub fn mix_mic(&self, mix: MixId) -> Option<String> {
        let inner = self.inner.borrow();
        let slot = inner.config.borrow().mix(mix).filter(|m| !m.is_output())?.mic_slot?;
        inner
            .endpoints
            .iter()
            .find(|e| e.role == Some(DriverRole::Mic(slot)))
            .map(|e| e.id.clone())
    }

    /// Where a mix can be found: the microphone name other apps show for a
    /// microphone mix, the device a hardware output plays on.
    pub fn mix_device_label(&self, mix: MixId) -> String {
        let Some(m) = self.inner.borrow().config.borrow().mix(mix).cloned() else {
            return String::new();
        };
        match &m.kind {
            MixKind::VirtualMic => {
                let capacity = self.max_virtual_mics().unwrap_or(MAX_MICS);
                match m.mic_slot {
                    None => return "No free virtual microphone".to_string(),
                    // Kept from a driver with more microphones.
                    Some(s) if s as usize >= capacity => {
                        return "Needs the updated Crossfade driver".to_string();
                    }
                    Some(_) => {}
                }
                // The endpoint's name once the naming service renamed it;
                // until then (or without the service) what it will be.
                let wanted = m.mic_description();
                self.mix_mic(mix)
                    .and_then(|e| self.device_label(&e))
                    .filter(|n| n.starts_with(&wanted))
                    .unwrap_or(wanted)
            }
            MixKind::Output { device } => device
                .as_ref()
                .and_then(|d| self.device_label(d))
                .unwrap_or_else(|| "System default output".to_string()),
        }
    }

    /// Display name of any endpoint, including our own.
    fn device_label(&self, name: &str) -> Option<String> {
        self.inner
            .borrow()
            .endpoints
            .iter()
            .find(|e| e.id == name)
            .map(|e| e.name.clone())
    }

    pub fn set_default_sink(&self, name: &str) {
        if let Err(e) = policy::set_default_endpoint(name) {
            eprintln!("gleem-crossfade: could not set the default output: {e}");
        }
    }

    pub fn set_default_source(&self, name: &str) {
        if let Err(e) = policy::set_default_endpoint(name) {
            eprintln!("gleem-crossfade: could not set the default input: {e}");
        }
    }

    pub fn set_source_volume(&self, name: &str, percent: f64) {
        if name.starts_with(LOOPBACK_PREFIX) {
            return;
        }
        if let Some(d) = &self.inner.borrow().devices {
            d.set_volume(name, percent);
        }
    }

    pub fn set_sink_volume(&self, name: &str, percent: f64) {
        if let Some(d) = &self.inner.borrow().devices {
            d.set_volume(name, percent);
        }
    }

    /// The Wave XLR's capture endpoint, if connected.
    pub fn wave_xlr_source(&self) -> Option<SourceEntry> {
        self.sources()
            .into_iter()
            .find(|s| !s.is_monitor && is_wave_xlr(&s.name, &s.description))
    }

    /// The Wave XLR's output endpoint, if connected.
    pub fn wave_xlr_sink(&self) -> Option<SinkEntry> {
        self.output_sinks()
            .into_iter()
            .find(|s| is_wave_xlr(&s.name, &s.description))
    }

    /// The capture endpoint of any connected Elgato Wave interface.
    pub fn wave_source(&self) -> Option<SourceEntry> {
        self.sources()
            .into_iter()
            .find(|s| !s.is_monitor && is_elgato_wave(&s.name, &s.description))
    }

    /// The output endpoint of any connected Elgato Wave interface.
    pub fn wave_sink(&self) -> Option<SinkEntry> {
        self.output_sinks()
            .into_iter()
            .find(|s| is_elgato_wave(&s.name, &s.description))
    }
}

fn sink_entry(e: &Endpoint) -> SinkEntry {
    SinkEntry {
        name: e.id.clone(),
        description: e.name.clone(),
        volume: e.volume,
        channels: e.channels,
        card: None,
        hw_volume: true,
    }
}
