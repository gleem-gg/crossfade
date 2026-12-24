//! Stuck Elgato Wave detection and recovery (issue #29, Linux only).
//!
//! Elgato Wave firmware occasionally wedges: the device stops moving audio
//! while every PulseAudio/PipeWire node still claims to be running, and the
//! whole graph stalls when the Wave drives it. Only a replug or a firmware
//! restart brings it back.
//!
//! - `probe`: what sysfs/procfs say about connected Waves (USB identity,
//!   ALSA position counters). Runs on a worker thread.
//! - `Watchdog` (here): a pure state machine fed with probe results and a
//!   little audio-server context, deciding when a Wave is stuck and what to
//!   do about it. Detection never relies on the audio server's own state:
//!   in a hard wedge the server itself stops answering.
//! - `usb`: the firmware restart (DFU_DETACH + bootloader reset) over usbfs.
//!   Runs on a worker thread.
//!
//! `ui::wave_watchdog` drives all three from the main loop. Unrelated to
//! stalls, `xlr` reads and writes the Wave XLR's own settings.

pub mod probe;
pub mod usb;
pub mod xlr;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use probe::{PcmState, PcmStatus, WaveDevice};

/// A running PCM whose position doesn't move (or that sits in XRUN) for
/// this long is frozen. Healthy USB audio advances every millisecond.
const FROZEN_AFTER: Duration = Duration::from_secs(5);
/// Crossfade captures from the Wave but its capture PCM hasn't run for this
/// long. Generous: covers the capture-first settle delay after a hotplug.
const NOT_CAPTURING_AFTER: Duration = Duration::from_secs(10);
/// The audio server hasn't answered for this long (hard wedge: the session
/// manager hangs in the USB driver, taking the server with it) …
const UNRESPONSIVE_AFTER: Duration = Duration::from_secs(10);
/// … while a Wave PCM is open but hasn't moved for this long.
const IDLE_OPEN_AFTER: Duration = Duration::from_secs(5);
/// After a firmware restart: a stall within this window means the restart
/// didn't help, so the user is asked to replug instead of restarting again.
const SETTLE_WINDOW: Duration = Duration::from_secs(30);
/// Minimum time between two automatic restarts.
const AUTO_RESTART_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// A device that was reported stuck counts as recovered once its capture
/// (or playback) has been moving for this long.
const HEALTHY_AFTER: Duration = Duration::from_secs(10);

/// Audio-server context for one observation.
#[derive(Clone, Debug, Default)]
pub struct Context {
    /// ALSA cards Crossfade currently has a capture loopback attached to.
    pub capturing_cards: Vec<u32>,
    /// How long the audio server has not been answering.
    pub server_unresponsive: Duration,
    /// How long the current probe has been blocked reading the device's
    /// status files (the sound driver is stuck as well).
    pub probe_blocked: Duration,
    /// The user lets Crossfade restart a stuck Wave without asking.
    pub auto_restart: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stall {
    /// A PCM is running (or in XRUN) but its position doesn't move.
    Frozen,
    /// Crossfade records from the Wave, but its capture PCM never runs.
    NotCapturing,
    /// The audio server (or the sound driver) stopped answering while the
    /// Wave was open: its control endpoint is likely dead.
    Unresponsive,
}

/// The device an action is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub port: String,
    pub product_id: u16,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Restart the device's firmware now (`ui::wave_watchdog` runs
    /// `usb::restart_firmware` and reports back through `restart_finished`).
    Restart { target: Target, reset_first: bool },
    /// Automatic restarts are off: offer the restart to the user.
    Ask(Target),
    /// Nothing more Crossfade can do: ask the user to replug the device.
    Unplug(Target),
    /// The firmware restart went through.
    Restarted(Target),
    /// A device that was reported stuck works again (or was unplugged):
    /// dismiss whatever is still shown about it.
    Resolved(String),
}

#[derive(Default)]
struct SideTrack {
    last_ptr: Option<u64>,
    /// Running/XRUN without the position moving, since.
    frozen_since: Option<Instant>,
    /// Open (any state) without the position moving, since.
    idle_open_since: Option<Instant>,
    advancing: bool,
}

impl SideTrack {
    fn update(&mut self, now: Instant, status: PcmStatus) {
        let PcmStatus::Open { state, hw_ptr } = status else {
            *self = SideTrack::default();
            return;
        };
        let moved = self.last_ptr.is_some_and(|p| p != hw_ptr);
        let same = self.last_ptr == Some(hw_ptr);
        self.last_ptr = Some(hw_ptr);
        self.advancing = moved;
        let frozen = match state {
            PcmState::Running | PcmState::Draining => same,
            PcmState::Xrun => true,
            _ => false,
        };
        if frozen {
            self.frozen_since.get_or_insert(now);
        } else {
            self.frozen_since = None;
        }
        if moved {
            self.idle_open_since = None;
        } else {
            self.idle_open_since.get_or_insert(now);
        }
    }

    fn frozen_for(&self, now: Instant) -> Duration {
        self.frozen_since.map_or(Duration::ZERO, |t| now - t)
    }

    fn idle_open_for(&self, now: Instant) -> Duration {
        self.idle_open_since.map_or(Duration::ZERO, |t| now - t)
    }
}

#[derive(Default)]
struct Track {
    capture: SideTrack,
    playback: SideTrack,
    /// Crossfade captures from the device but its capture isn't moving, since.
    not_capturing_since: Option<Instant>,
    healthy_since: Option<Instant>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    Watching,
    /// A firmware restart is running on a worker thread.
    Restarting(String),
    /// Restarted; a stall now means the restart didn't help.
    Settling(String, Instant),
    /// The user was told (asked to restart or to replug); nothing more
    /// happens for this device until it works again or is unplugged.
    Reported(String),
}

pub struct Watchdog {
    tracks: HashMap<String, Track>,
    devices: Vec<WaveDevice>,
    phase: Phase,
    last_auto_restart: Option<Instant>,
}

impl Default for Watchdog {
    fn default() -> Self {
        Self::new()
    }
}

impl Watchdog {
    pub fn new() -> Self {
        Self {
            tracks: HashMap::new(),
            devices: Vec::new(),
            phase: Phase::Watching,
            last_auto_restart: None,
        }
    }

    /// Whether any Wave was connected at the last probe (the driver probes
    /// less often when none is).
    pub fn has_devices(&self) -> bool {
        !self.devices.is_empty()
    }

    fn target(d: &WaveDevice) -> Target {
        Target {
            port: d.port.clone(),
            product_id: d.product_id,
            name: d.name.clone(),
        }
    }

    /// Feed one observation: `fresh` is a new probe result, or None when
    /// the probe is still running (blocked), in which case the last known
    /// devices are judged on `ctx` alone.
    pub fn observe(
        &mut self,
        now: Instant,
        fresh: Option<Vec<WaveDevice>>,
        ctx: &Context,
    ) -> Vec<Action> {
        let mut actions = Vec::new();
        if let Some(devices) = fresh {
            for d in &devices {
                let t = self.tracks.entry(d.port.clone()).or_default();
                t.capture.update(now, d.capture);
                t.playback.update(now, d.playback);
                let expected = d.card.is_some_and(|c| ctx.capturing_cards.contains(&c));
                if expected && !t.capture.advancing {
                    t.not_capturing_since.get_or_insert(now);
                } else {
                    t.not_capturing_since = None;
                }
            }
            self.tracks
                .retain(|port, _| devices.iter().any(|d| &d.port == port));
            self.devices = devices;
        }

        // A reported device that was unplugged, or works again, is resolved.
        if let Phase::Reported(port) = &self.phase {
            let port = port.clone();
            let gone = !self.devices.iter().any(|d| d.port == port);
            let healthy = self.tracks.get(&port).is_some_and(|t| {
                t.healthy_since
                    .is_some_and(|since| now - since >= HEALTHY_AFTER)
            });
            if gone || healthy {
                self.phase = Phase::Watching;
                actions.push(Action::Resolved(port));
            }
        }
        if let Phase::Settling(_, until) = &self.phase
            && now >= *until
        {
            self.phase = Phase::Watching;
        }

        let mut stalled: Option<(WaveDevice, Stall)> = None;
        for d in &self.devices {
            let verdict = self.verdict(now, d, ctx);
            let t = self.tracks.entry(d.port.clone()).or_default();
            if verdict.is_none() && (t.capture.advancing || t.playback.advancing) {
                t.healthy_since.get_or_insert(now);
            } else if verdict.is_some() {
                t.healthy_since = None;
            }
            if stalled.is_none()
                && let Some(v) = verdict
            {
                stalled = Some((d.clone(), v));
            }
        }
        let Some((device, stall)) = stalled else {
            return actions;
        };
        let target = Self::target(&device);
        match &self.phase {
            Phase::Restarting(_) | Phase::Reported(_) => {}
            Phase::Settling(port, _) if *port == device.port => {
                // The restart didn't stick.
                self.phase = Phase::Reported(device.port.clone());
                actions.push(Action::Unplug(target));
            }
            Phase::Settling(..) => {}
            Phase::Watching => {
                let recent = self
                    .last_auto_restart
                    .is_some_and(|t| now - t < AUTO_RESTART_INTERVAL);
                if device.dfu_interface.is_none() || (ctx.auto_restart && recent) {
                    self.phase = Phase::Reported(device.port.clone());
                    actions.push(Action::Unplug(target));
                } else if ctx.auto_restart {
                    self.last_auto_restart = Some(now);
                    self.phase = Phase::Restarting(device.port.clone());
                    actions.push(Action::Restart {
                        target,
                        reset_first: stall == Stall::Unresponsive,
                    });
                } else {
                    self.phase = Phase::Reported(device.port.clone());
                    actions.push(Action::Ask(target));
                }
            }
        }
        actions
    }

    fn verdict(&self, now: Instant, d: &WaveDevice, ctx: &Context) -> Option<Stall> {
        let t = self.tracks.get(&d.port)?;
        // Checked first: a dead control endpoint needs the reset before
        // DFU_DETACH, whatever else the (possibly stale) counters say.
        let idle_open = t.capture.idle_open_for(now) >= IDLE_OPEN_AFTER
            || t.playback.idle_open_for(now) >= IDLE_OPEN_AFTER;
        if (ctx.server_unresponsive >= UNRESPONSIVE_AFTER && idle_open)
            || ctx.probe_blocked >= UNRESPONSIVE_AFTER
        {
            return Some(Stall::Unresponsive);
        }
        if t.capture.frozen_for(now) >= FROZEN_AFTER || t.playback.frozen_for(now) >= FROZEN_AFTER
        {
            return Some(Stall::Frozen);
        }
        if t.not_capturing_since
            .is_some_and(|since| now - since >= NOT_CAPTURING_AFTER)
        {
            return Some(Stall::NotCapturing);
        }
        None
    }

    /// The user asked for a restart (from `Action::Ask`). Returns the
    /// restart to run, if the device is still there.
    pub fn restart_requested(&mut self, port: &str) -> Option<Action> {
        if matches!(self.phase, Phase::Restarting(_)) {
            return None;
        }
        let device = self.devices.iter().find(|d| d.port == port)?;
        device.dfu_interface?;
        let target = Self::target(device);
        self.phase = Phase::Restarting(port.to_string());
        Some(Action::Restart {
            target,
            reset_first: false,
        })
    }

    /// A restart from `Action::Restart` finished.
    pub fn restart_finished(&mut self, now: Instant, target: Target, ok: bool) -> Vec<Action> {
        // Counters of the re-enumerated device start over.
        self.tracks.remove(&target.port);
        if ok {
            self.phase = Phase::Settling(target.port.clone(), now + SETTLE_WINDOW);
            vec![Action::Restarted(target)]
        } else {
            self.phase = Phase::Reported(target.port.clone());
            vec![Action::Unplug(target)]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    fn wave(capture: PcmStatus, playback: PcmStatus) -> WaveDevice {
        WaveDevice {
            port: "3-1".into(),
            product_id: 0x007d,
            name: "Elgato Wave XLR".into(),
            dfu_interface: Some(4),
            card: Some(5),
            capture,
            playback,
        }
    }

    fn running(ptr: u64) -> PcmStatus {
        PcmStatus::Open {
            state: PcmState::Running,
            hw_ptr: ptr,
        }
    }

    fn state(state: PcmState, ptr: u64) -> PcmStatus {
        PcmStatus::Open { state, hw_ptr: ptr }
    }

    fn ctx(auto: bool) -> Context {
        Context {
            capturing_cards: vec![5],
            auto_restart: auto,
            ..Context::default()
        }
    }

    /// Run `secs` one-second probes, `f(i)` producing the device state.
    fn feed(
        w: &mut Watchdog,
        t0: Instant,
        range: std::ops::Range<u64>,
        ctx: &Context,
        f: impl Fn(u64) -> Vec<WaveDevice>,
    ) -> Vec<(u64, Action)> {
        let mut out = Vec::new();
        for i in range {
            for a in w.observe(t0 + S * i as u32, Some(f(i)), ctx) {
                out.push((i, a));
            }
        }
        out
    }

    #[test]
    fn healthy_device_is_left_alone() {
        let mut w = Watchdog::new();
        let t0 = Instant::now();
        let acts = feed(&mut w, t0, 0..120, &ctx(true), |i| {
            vec![wave(running(i * 48000), running(i * 48000 + 100))]
        });
        assert!(acts.is_empty());
    }

    #[test]
    fn idle_and_closed_devices_are_left_alone() {
        let mut w = Watchdog::new();
        let t0 = Instant::now();
        // Not captured by Crossfade: closed, or open but paused, forever.
        let idle = Context {
            auto_restart: true,
            ..Context::default()
        };
        let acts = feed(&mut w, t0, 0..60, &idle, |i| {
            if i < 30 {
                vec![wave(PcmStatus::Closed, PcmStatus::Closed)]
            } else {
                vec![wave(state(PcmState::Setup, 0), state(PcmState::Prepared, 0))]
            }
        });
        assert!(acts.is_empty());
    }

    #[test]
    fn frozen_capture_triggers_one_restart() {
        // The soft wedge: everything RUNNING, positions frozen.
        let mut w = Watchdog::new();
        let t0 = Instant::now();
        let acts = feed(&mut w, t0, 0..30, &ctx(true), |i| {
            let p = i.min(3) * 48000;
            vec![wave(running(p), state(PcmState::Xrun, 27408))]
        });
        assert_eq!(acts.len(), 1, "{acts:?}");
        let (at, Action::Restart { target, reset_first }) = &acts[0] else {
            panic!("{acts:?}");
        };
        assert!(*at >= 5 && *at <= 9, "detected at {at}s");
        assert_eq!(target.port, "3-1");
        assert!(!reset_first);
    }

    #[test]
    fn capture_that_never_starts_is_a_stall() {
        // Hotplug wedge: capture RUNNING at hw_ptr 0, playback PREPARED.
        let mut w = Watchdog::new();
        let t0 = Instant::now();
        let acts = feed(&mut w, t0, 0..30, &ctx(true), |_| {
            vec![wave(running(0), state(PcmState::Prepared, 0))]
        });
        assert!(matches!(acts.first(), Some((_, Action::Restart { .. }))));
        // Capture expected but the PCM stays closed (Wave 3 "SUSPENDED").
        let mut w = Watchdog::new();
        let acts = feed(&mut w, t0, 0..30, &ctx(true), |_| {
            vec![wave(PcmStatus::Closed, PcmStatus::Closed)]
        });
        let Some((at, Action::Restart { .. })) = acts.first() else {
            panic!("{acts:?}");
        };
        assert!(*at >= 10);
    }

    #[test]
    fn unresponsive_server_with_a_stuck_pcm_resets_first() {
        let mut w = Watchdog::new();
        let t0 = Instant::now();
        let mut c = ctx(true);
        c.capturing_cards.clear();
        c.server_unresponsive = Duration::from_secs(12);
        // Hard wedge: playback stuck in SETUP, capture never opened.
        let acts = feed(&mut w, t0, 0..10, &c, |_| {
            vec![wave(PcmStatus::Closed, state(PcmState::Setup, 0))]
        });
        let Some((_, Action::Restart { reset_first, .. })) = acts.first() else {
            panic!("{acts:?}");
        };
        assert!(reset_first);

        // An unresponsive server alone (Wave closed) is not the Wave's fault.
        let mut w = Watchdog::new();
        let acts = feed(&mut w, t0, 0..30, &c, |_| {
            vec![wave(PcmStatus::Closed, PcmStatus::Closed)]
        });
        assert!(acts.is_empty());
    }

    #[test]
    fn blocked_probe_counts_as_unresponsive() {
        let mut w = Watchdog::new();
        let t0 = Instant::now();
        let c = ctx(true);
        w.observe(t0, Some(vec![wave(running(0), running(0))]), &c);
        let mut blocked = c.clone();
        blocked.probe_blocked = Duration::from_secs(11);
        let acts = w.observe(t0 + S * 11, None, &blocked);
        assert!(matches!(
            acts.as_slice(),
            [Action::Restart {
                reset_first: true,
                ..
            }]
        ));
    }

    #[test]
    fn restart_success_then_restall_asks_to_unplug() {
        let mut w = Watchdog::new();
        let t0 = Instant::now();
        let c = ctx(true);
        let acts = feed(&mut w, t0, 0..10, &c, |_| vec![wave(running(7), running(9))]);
        let (_, Action::Restart { target, .. }) = acts[0].clone() else {
            panic!()
        };
        // While restarting, the device vanishes and comes back: no actions.
        let acts = feed(&mut w, t0, 10..14, &c, |_| vec![]);
        assert!(acts.is_empty());
        let acts = w.restart_finished(t0 + S * 14, target.clone(), true);
        assert_eq!(acts, [Action::Restarted(target.clone())]);
        // It wedges again right away: no second restart, ask for a replug.
        let acts = feed(&mut w, t0, 14..40, &c, |_| vec![wave(running(0), running(0))]);
        assert_eq!(acts.len(), 1, "{acts:?}");
        assert_eq!(acts[0].1, Action::Unplug(target.clone()));
        // Replugged and working: the notice is resolved.
        let acts = feed(&mut w, t0, 40..42, &c, |_| vec![]);
        assert_eq!(acts, [(40, Action::Resolved("3-1".into()))]);
    }

    #[test]
    fn restart_success_that_sticks_returns_to_watching() {
        let mut w = Watchdog::new();
        let t0 = Instant::now();
        let c = ctx(true);
        let acts = feed(&mut w, t0, 0..10, &c, |_| vec![wave(running(7), running(9))]);
        let (_, Action::Restart { target, .. }) = acts[0].clone() else {
            panic!()
        };
        w.restart_finished(t0 + S * 10, target, true);
        let acts = feed(&mut w, t0, 10..60, &c, |i| {
            vec![wave(running(i * 48000), running(i * 48000))]
        });
        assert!(acts.is_empty(), "{acts:?}");
        // A wedge much later is rate-limited: within 10 minutes of the last
        // automatic restart the user is asked to replug instead.
        let acts = feed(&mut w, t0, 60..80, &c, |_| vec![wave(running(1), running(1))]);
        assert!(matches!(acts.first(), Some((_, Action::Unplug(_)))), "{acts:?}");
    }

    #[test]
    fn rate_limit_expires() {
        let mut w = Watchdog::new();
        let t0 = Instant::now();
        let c = ctx(true);
        let acts = feed(&mut w, t0, 0..10, &c, |_| vec![wave(running(7), running(9))]);
        let (_, Action::Restart { target, .. }) = acts[0].clone() else {
            panic!()
        };
        w.restart_finished(t0 + S * 10, target, true);
        let acts = feed(&mut w, t0, 10..700, &c, |i| {
            vec![wave(running(i * 48000), running(i * 48000))]
        });
        assert!(acts.is_empty());
        let acts = feed(&mut w, t0, 700..720, &c, |_| vec![wave(running(1), running(1))]);
        assert!(matches!(acts.first(), Some((_, Action::Restart { .. }))), "{acts:?}");
    }

    #[test]
    fn failed_restart_asks_to_unplug_once() {
        let mut w = Watchdog::new();
        let t0 = Instant::now();
        let c = ctx(true);
        let acts = feed(&mut w, t0, 0..10, &c, |_| vec![wave(running(7), running(9))]);
        let (_, Action::Restart { target, .. }) = acts[0].clone() else {
            panic!()
        };
        let acts = w.restart_finished(t0 + S * 10, target.clone(), false);
        assert_eq!(acts, [Action::Unplug(target)]);
        let acts = feed(&mut w, t0, 10..100, &c, |_| vec![wave(running(7), running(9))]);
        assert!(acts.is_empty(), "reported once per stall: {acts:?}");
    }

    #[test]
    fn manual_mode_asks_and_restarts_on_request() {
        let mut w = Watchdog::new();
        let t0 = Instant::now();
        let c = ctx(false);
        let acts = feed(&mut w, t0, 0..30, &c, |_| vec![wave(running(7), running(9))]);
        assert_eq!(acts.len(), 1);
        let (_, Action::Ask(target)) = acts[0].clone() else {
            panic!("{acts:?}")
        };
        let restart = w.restart_requested(&target.port);
        assert!(matches!(
            restart,
            Some(Action::Restart {
                reset_first: false,
                ..
            })
        ));
        // A second click while it runs does nothing.
        assert!(w.restart_requested(&target.port).is_none());
    }

    #[test]
    fn device_without_dfu_gets_the_unplug_notice() {
        let mut w = Watchdog::new();
        let t0 = Instant::now();
        let acts = feed(&mut w, t0, 0..30, &ctx(true), |_| {
            let mut d = wave(running(7), running(9));
            d.dfu_interface = None;
            vec![d]
        });
        assert!(matches!(acts.as_slice(), [(_, Action::Unplug(_))]), "{acts:?}");
        // Working again without a replug (e.g. after a WirePlumber restart).
        let acts = feed(&mut w, t0, 30..50, &ctx(true), |i| {
            let mut d = wave(running(i * 48000), running(i * 48000));
            d.dfu_interface = None;
            vec![d]
        });
        assert!(matches!(acts.as_slice(), [(_, Action::Resolved(_))]), "{acts:?}");
    }

    #[test]
    fn suspend_resume_states_are_not_stalls() {
        let mut w = Watchdog::new();
        let t0 = Instant::now();
        let acts = feed(&mut w, t0, 0..30, &ctx(true), |i| {
            let s = match i % 10 {
                0..=2 => state(PcmState::Suspended, 100),
                _ => running(i * 48000),
            };
            vec![wave(s, s)]
        });
        assert!(acts.is_empty(), "{acts:?}");
    }
}
