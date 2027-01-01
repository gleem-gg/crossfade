//! PipeWire audio routing via the PulseAudio client API (served by
//! `pipewire-pulse`), running entirely on the GTK main loop.
//!
//! Topology created on the server, one null-sink bus per configured mix:
//!
//! ```text
//!  capture source ──┬── module-loopback ──▶ Crossfade_Monitor ── loopback ──▶ headphones
//!  (or app stream    ├── module-loopback ──▶ Crossfade_Stream  ── remap-source "Crossfade Stream Mix"
//!   moved into a     ├── module-loopback ──▶ Crossfade_Vod     ── remap-source "Crossfade VOD Mix"
//!   per-channel      └── module-loopback ──▶ Crossfade_Mix<n>  ── remap-source, or a loopback
//!   null sink)                                                    to another hardware output
//! ```
//!
//! A mix is either a hardware output (a loopback from its bus to a sink,
//! carrying the master level) or a virtual microphone (a remap-source over
//! its bus; the master level is folded into every send). Every loopback
//! shows up as a sink-input owned by the module we loaded, so per-channel/
//! per-mix volume and mute map to plain sink-input operations.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::glib;
use libpulse_binding as pulse;
use libpulse_glib_binding as pulse_glib;

use pulse::callbacks::ListResult;
use pulse::context::subscribe::{Facility, InterestMaskSet};
use pulse::context::{Context, FlagSet as CtxFlagSet, State as CtxState};
use pulse::def::{BufferAttr, PortAvailable, SinkFlagSet};
use pulse::proplist::{properties, Proplist};
use pulse::sample::{Format, Spec};
use pulse::stream::{FlagSet as StreamFlagSet, PeekResult, State as StreamState, Stream};
use pulse::volume::{ChannelVolumes, Volume};

use super::{is_elgato_wave, is_wave_xlr, AudioEvent, LevelTarget, MixId, SinkEntry, SourceEntry};
use crate::config::{self, Assignment, Config, InputMap, MeterTap, MixConfig, MixKind};
use crate::fx::{self, FxEvent, FxManager};
use crate::lv2;

const OWN_PREFIX: &str = "Crossfade_";
/// Pre-rename (OpenWave) server prefix, still reaped by the startup cleanup
/// so leftovers from a crashed pre-0.8 session can't linger. Remove after a
/// transition release or two.
const LEGACY_PREFIX: &str = "OpenWave_";
const INVALID_INDEX: u32 = u32::MAX;
/// Longest a hardware-output mix's device loopback is held back for capture
/// on the same card (startup deferral, hotplug hold): a stalled capture must
/// never cost the user their monitor audio for good.
const OUTPUT_HOLD: Duration = Duration::from_secs(8);
/// How long a re-appeared Elgato Wave capture device is left alone before
/// its channel is wired: a capture stream opened within about a second of
/// the device enumerating (observed after a firmware restart) gets no
/// frames, while one opened a few seconds later runs.
const WAVE_SETTLE: Duration = Duration::from_secs(3);

/// How long Bluetooth headphones must have been listed before an output mix
/// plays on them. A stream attached the moment they connect can leave their
/// sink running but silent for every app until it is attached again (#64).
const BLUETOOTH_SETTLE: Duration = Duration::from_secs(3);

pub fn channel_sink_name(id: u64) -> String {
    format!("{OWN_PREFIX}Ch{id}")
}

/// Null sink a mix is summed on. The built-in mixes keep the names they had
/// before mixes became user-defined, so OBS scenes and Discord settings that
/// point at them survive the upgrade.
fn bus_sink_name(mix: MixId) -> String {
    match mix {
        MixId::MONITOR => format!("{OWN_PREFIX}Monitor"),
        MixId::STREAM => format!("{OWN_PREFIX}Stream"),
        MixId::VOD => format!("{OWN_PREFIX}Vod"),
        MixId(n) => format!("{OWN_PREFIX}Mix{n}"),
    }
}

/// Capture device exposing a microphone mix ("Crossfade Stream Mix").
fn mic_source_name(mix: MixId) -> String {
    format!("{}Mic", bus_sink_name(mix))
}

fn bus_monitor(mix: MixId) -> String {
    format!("{}.monitor", bus_sink_name(mix))
}

/// Mix part of stream names ("Crossfade ch3 stream", "Crossfade meter
/// mix4"): unique and stable per mix, as the restore opt-outs require. The
/// built-in mixes keep their historical names.
fn mix_tag(mix: MixId) -> String {
    match mix {
        MixId::MONITOR | MixId::STREAM | MixId::VOD => mix.key(),
        MixId(n) => format!("mix{n}"),
    }
}

/// Description of a channel's own sink ("Crossfade: <name>").
fn channel_sink_description(id: u64, channel_name: &str) -> String {
    let clean = sanitize_desc(channel_name.trim());
    if clean.is_empty() {
        format!("Crossfade Channel {id}")
    } else {
        format!("Crossfade: {clean}")
    }
}

/// Strip characters that would break PulseAudio module argument quoting.
fn sanitize_desc(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '"' | '\'' | '\\'))
        .collect()
}

/// Loopback module arguments. Every stream gets a unique, stable
/// `media.name` and opts out of session-manager volume/target restoring —
/// otherwise WirePlumber "restores" our loopbacks and meters onto whatever
/// sink/source a same-named stream used in an earlier session.
/// `latency_ms` is the loopback's fixed end-to-end latency (PipeWire
/// buffers up to it), which also carries a channel's lip-sync delay.
///
/// The capture side also carries `CAPTURE_STAY_PUT`: when its device
/// disconnects it stays unlinked instead of falling back to the default
/// source, which would put another microphone on the mixes (#37).
fn loopback_args(source: &str, sink: &str, tag: &str, latency_ms: u32) -> String {
    format!(
        "source=\"{source}\" sink=\"{sink}\" latency_msec={latency_ms} \
         sink_input_properties='media.name=\"{tag} out\" state.restore-props=false state.restore-target=false' \
         source_output_properties='media.name=\"{tag} in\" state.restore-props=false state.restore-target=false {CAPTURE_STAY_PUT}'"
    )
}

/// Keeps a capture stream on its own device: `node.dont-fallback` stops
/// WirePlumber from re-linking it to another source when the device goes
/// away, and `node.linger` keeps the unlinked stream alive so it re-links
/// to the same device when that returns.
const CAPTURE_STAY_PUT: &str = "node.dont-fallback=true node.linger=true";

/// The listed device a configured name refers to: the exact name, else the
/// name with the ".N" suffix WirePlumber appends when a device re-appears
/// before its previous node is gone ("…analog-stereo" →
/// "…analog-stereo.2"). WirePlumber keeps that suffix until it restarts.
fn resolve_device<'a>(wanted: &str, names: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let mut suffixed = None;
    for name in names {
        if name == wanted {
            return Some(name);
        }
        let dedup = name
            .strip_prefix(wanted)
            .and_then(|rest| rest.strip_prefix('.'))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if dedup && suffixed.is_none() {
            suffixed = Some(name);
        }
    }
    suffixed
}

/// The card part of an ALSA device name, shared by a card's sinks and
/// sources: "alsa_output.usb-Elgato_…-00.analog-stereo" and
/// "alsa_input.usb-Elgato_…-00.mono-fallback" both yield "usb-Elgato_…-00".
/// Lets same-card checks work before the other side is on the server.
/// WirePlumber's ".N" dedup suffix (see resolve_device) is not part of it.
fn device_stem(name: &str) -> Option<&str> {
    let rest = name
        .strip_prefix("alsa_output.")
        .or_else(|| name.strip_prefix("alsa_input."))?;
    let rest = match rest.rsplit_once('.') {
        Some((head, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => rest,
    };
    rest.rsplit_once('.').map(|(stem, _)| stem)
}

/// A sound device's sink that an output mix may fall back to.
struct FallbackSink {
    name: String,
    /// WirePlumber's own ranking of default device candidates.
    priority: i32,
    /// The active port is known to have nothing plugged in.
    unplugged: bool,
    bluetooth: bool,
    /// When it was connected, plus BLUETOOTH_SETTLE for Bluetooth; `None`
    /// if it was there from the start. In the future while settling.
    usable_since: Option<Instant>,
}

impl FallbackSink {
    fn settling(&self, now: Instant) -> bool {
        self.usable_since.is_some_and(|t| t > now)
    }

    /// Carry `usable_since` over from the previous listing, or start it for
    /// a device that was connected (or plugged in) since.
    fn track(&mut self, previous: &[FallbackSink], now: Instant) {
        self.usable_since = match previous.iter().find(|p| p.name == self.name) {
            Some(p) if !p.unplugged || self.unplugged => p.usable_since,
            _ if self.bluetooth => Some(now + BLUETOOTH_SETTLE),
            _ => Some(now),
        };
    }
}

/// The device to play on when the default sink is one of our own. Devices
/// not known to be unplugged come first, then Bluetooth (headphones are
/// connected to be used), then WirePlumber's ranking. `current` is the
/// device played on and since when: making a channel the system's output
/// shouldn't move the sound elsewhere, so it is kept unless a better one was
/// connected later or is Bluetooth.
fn fallback_device<'a>(
    sinks: &'a [FallbackSink],
    current: Option<(&str, Instant)>,
    now: Instant,
) -> Option<&'a str> {
    let best = sinks
        .iter()
        .filter(|s| !s.settling(now))
        .max_by_key(|s| (!s.unplugged, s.bluetooth, s.priority))?;
    let kept = current.and_then(|(name, since)| {
        let newer = best.usable_since.is_some_and(|t| t > since);
        sinks
            .iter()
            .find(|s| s.name == name && !s.unplugged && !newer && s.bluetooth >= best.bluetooth)
    });
    Some(&kept.unwrap_or(best).name)
}

/// Addresses one managed loopback, for the fast post-load volume apply.
#[derive(Clone, Copy)]
enum LoopbackRef {
    /// A channel's send into a mix.
    Send(u64, MixId),
    Input(u64),
    /// A hardware-output mix's loopback to its device.
    Out(MixId),
}

#[derive(Clone, Debug)]
struct SinkInputEntry {
    index: u32,
    app_name: Option<String>,
    sink: u32,
    owner_module: Option<u32>,
    channels: u8,
    volume_raw: u32,
    mute: bool,
}

#[derive(Clone, Debug)]
struct SourceOutputEntry {
    source: u32,
    owner_module: Option<u32>,
}

/// Stream re-attachments queued by a drift check.
#[derive(Default)]
struct DriftMoves {
    /// (sink-input, sink name)
    sinks: Vec<(u32, String)>,
    /// (source-output, source name)
    sources: Vec<(u32, String)>,
}

#[derive(Default)]
struct Loopback {
    module: Option<u32>,
    sink_input: Option<u32>,
    /// The loopback's capture stream, tracked so it can be re-attached when
    /// it ends up on the wrong device (or unlinked because the device was
    /// absent when the stream was created).
    source_output: Option<u32>,
    channels: u8,
    /// Sink this loopback must stay attached to (empty = not enforced yet).
    target: String,
    /// Source the capture side must stay attached to (empty = not enforced).
    source_target: String,
    /// Latency (ms) the module was loaded with; a mismatch with the config
    /// means it must be reloaded (see `reconcile_latency`).
    latency: u32,
    /// Token of the load request that owns this entry: a module-load
    /// callback carrying another token lost the race and unloads itself.
    request: u64,
}

/// Wiring deferred until the channel's FX bridge nodes show up on the
/// server (the filter-chain runs in a child process and appears
/// asynchronously).
struct PendingWire {
    /// The channel's real input (capture source or `<sink>.monitor`).
    source: String,
    /// Route through the VST rack (VSTIn sink → pw-links) first.
    use_vst: bool,
}

#[derive(Default)]
struct ChannelRuntime {
    /// Bumped on every rebuild so stale module-load callbacks can tell they
    /// lost the race and must unload what they just created.
    generation: u64,
    sink_module: Option<u32>,
    /// Feeds the input into the FX bridge when effects are active.
    input_loop: Loopback,
    /// Null sink in front of the Carla rack (JACK clients are not valid
    /// loopback targets, so the rack taps this sink's monitor via pw-link).
    vstin_module: Option<u32>,
    /// The channel is wired through its running VST host (input loopback
    /// into the VSTIn sink, pw-links started).
    vst_wired: bool,
    pending_wire: Option<PendingWire>,
    /// Configured capture source that is not on the server yet; the channel
    /// is wired as soon as it appears (USB devices enumerate late at login).
    pending_source: Option<String>,
    /// When a parked Elgato Wave capture device was first seen again; it is
    /// wired once it has been listed for WAVE_SETTLE.
    source_seen: Option<Instant>,
    /// What the channel's sends record from once it is wired (its input, or
    /// the FX chain's output); mixes created later add their send from it.
    wired_source: Option<String>,
    /// One send per mix.
    sends: BTreeMap<MixId, Loopback>,
    /// Input mapping of the conditioning stage in the running filter chain
    /// (`None` = the channel is wired without a chain): while it matches
    /// the config, gain/balance/polarity changes are applied live.
    cond_map: Option<InputMap>,
    /// What the channel meter can tap once wired: the raw input, and the
    /// signal after conditioning and effects (the chain's output, or the
    /// input again when there is no chain).
    meter_input: Option<String>,
    meter_post: Option<String>,
}

/// Server state of one mix bus.
#[derive(Default)]
struct MixRuntime {
    /// The bus's null sink; `None` while its load is in flight.
    bus_module: Option<u32>,
    /// The remap-source of a microphone mix.
    mic_module: Option<u32>,
    /// Description the microphone was created with; a rename recreates it.
    mic_desc: String,
    /// A microphone load is in flight.
    mic_pending: bool,
    /// A hardware-output mix's loopback to its device.
    out: Loopback,
    out_generation: u64,
    out_pending: bool,
    /// Latency (ms) the device loopback was requested with.
    out_latency: u32,
    /// When creating the device loopback was first held back because a
    /// capture device on the target's card is not capturing yet (a Wave
    /// plugged in while Crossfade runs); see output_held. Reset whenever
    /// the device loopback is (re)created.
    hold_since: Option<Instant>,
    /// When the device loopback was last (re)created; `None` makes
    /// output_target choose afresh instead of keeping the device.
    out_since: Option<Instant>,
}

#[derive(Default)]
struct Inner {
    mainloop: Option<pulse_glib::Mainloop>,
    context: Option<Context>,
    ready: bool,
    shutting_down: bool,
    handler: Option<Rc<dyn Fn(AudioEvent)>>,
    config: Rc<RefCell<Config>>,
    owned_modules: HashSet<u32>,
    sinks: Vec<(u32, SinkEntry)>,
    /// The listed sinks that belong to a sound device (see fallback_device).
    fallback_sinks: Vec<FallbackSink>,
    /// The listed sinks that play on into another one (loopbacks, filter
    /// chains).
    relay_sinks: HashSet<String>,
    sources: Vec<SourceEntry>,
    sink_inputs: HashMap<u32, SinkInputEntry>,
    source_outputs: HashMap<u32, SourceOutputEntry>,
    default_sink: Option<String>,
    default_source: Option<String>,
    /// Per-channel runtime state, keyed by the channel's stable config id.
    channels: HashMap<u64, ChannelRuntime>,
    /// Per-mix runtime state; an entry exists from the moment its bus is
    /// requested until the mix is torn down.
    mixes: BTreeMap<MixId, MixRuntime>,
    /// Effect helper processes (filter chains, Carla racks).
    fx: FxManager,
    /// Suppresses hardware-output loopbacks while capture wiring is
    /// settling. The Wave XLR's firmware delivers a silent mic when its
    /// playback stream is opened before its capture stream, so capture must
    /// come up first; see check_pending_sources / source_channels_settled.
    outputs_deferred: bool,
    peaks: HashMap<LevelTarget, Rc<RefCell<Stream>>>,
    refresh_queued: bool,
    /// Last loopback load-request token handed out (see `Loopback::request`).
    last_request: u64,
    /// ALSA card of each hardware capture device, by source index (for
    /// the Elgato Wave watchdog, which reads the card's status files).
    source_alsa_cards: HashMap<u32, u32>,
    /// Last liveness probe sent (see `ping`), and since when probes have
    /// gone unanswered.
    ping_sent: Option<Instant>,
    unanswered_since: Option<Instant>,
    /// Connecting to the server, since; cleared once the context is ready
    /// or fails for any reason but a timeout.
    connecting_since: Option<Instant>,
}

impl Inner {
    /// The listed sink a configured device name refers to (see
    /// resolve_device).
    fn sink_named(&self, wanted: &str) -> Option<&SinkEntry> {
        let name = resolve_device(wanted, self.sinks.iter().map(|(_, e)| e.name.as_str()))?;
        self.sinks.iter().map(|(_, e)| e).find(|e| e.name == name)
    }

    /// The listed capture device a configured name refers to.
    fn source_named(&self, wanted: &str) -> Option<&SourceEntry> {
        let name = resolve_device(wanted, self.sources.iter().map(|s| s.name.as_str()))?;
        self.sources.iter().find(|s| s.name == name)
    }
}

#[derive(Clone)]
pub struct PulseManager {
    inner: Rc<RefCell<Inner>>,
}

fn volume_cv(channels: u8, v: f64) -> ChannelVolumes {
    let raw = (f64::from(Volume::NORMAL.0) * v.clamp(0.0, 1.0)).round() as u32;
    let mut cv = ChannelVolumes::default();
    cv.set(channels.max(1), Volume(raw));
    cv
}

impl PulseManager {
    pub fn new(config: Rc<RefCell<Config>>) -> Self {
        let inner = Inner {
            config,
            ..Inner::default()
        };
        // VST hosts a crashed earlier session left hanging would keep
        // running (and holding their plugins) forever.
        fx::reap_orphans();
        let rc = Rc::new(RefCell::new(inner));
        let weak = Rc::downgrade(&rc);
        rc.borrow_mut().fx.set_event_handler(move |ev| {
            let Some(rc) = weak.upgrade() else {
                return;
            };
            // Child-watch/pipe context: never called while Inner is borrowed.
            match ev {
                FxEvent::ChainDied(id) | FxEvent::VstHostDied(id) => {
                    if rc.borrow().shutting_down {
                        return;
                    }
                    // Rewire the channel around whatever is still running
                    // (chain gone → direct, VST host gone → chain only).
                    Self::rebuild_channel_inner(&rc, id);
                    Self::emit(&rc, AudioEvent::DevicesChanged);
                    // The rack rows changed too (restarting, or given up
                    // after repeated crashes): refresh an open effects
                    // dialog.
                    Self::emit(&rc, AudioEvent::VstChanged(id));
                }
                FxEvent::VstHostExited(id) => {
                    // A replaced host is gone (its plugin state saved):
                    // start its successor.
                    if !rc.borrow().shutting_down {
                        rc.borrow_mut().fx.launch_pending_vst(id);
                    }
                }
                FxEvent::VstReply(id, line) => {
                    let outcome = rc.borrow_mut().fx.handle_vst_reply(id, &line);
                    if !outcome.params.is_empty() {
                        // Edits made in a plugin's native window: persist
                        // them like slider changes.
                        let inner = rc.borrow();
                        let mut cfg = inner.config.borrow_mut();
                        if let Some(ch) = cfg.channel_mut(id) {
                            for (cfg_id, index, value) in &outcome.params {
                                if let Some(p) = ch.vst_mut(*cfg_id) {
                                    p.params.insert(index.to_string(), *value);
                                }
                            }
                        }
                        drop(cfg);
                        drop(inner);
                        Self::emit(&rc, AudioEvent::VstParams(id, outcome.params));
                    }
                    if outcome.structure_changed {
                        Self::emit(&rc, AudioEvent::VstChanged(id));
                    }
                }
            }
        });
        Self { inner: rc }
    }

    pub fn set_event_handler(&self, f: impl Fn(AudioEvent) + 'static) {
        self.inner.borrow_mut().handler = Some(Rc::new(f));
    }

    /// (Re)connect to the sound server, resetting all runtime state.
    pub fn connect_server(&self) {
        let rc = &self.inner;
        {
            let mut inner = rc.borrow_mut();
            inner.ready = false;
            inner.shutting_down = false;
            inner.owned_modules.clear();
            inner.channels.clear();
            inner.mixes.clear();
            let _ = inner.fx.shutdown_all();
            inner.outputs_deferred = false;
            for (_, s) in inner.peaks.drain() {
                Self::drop_peak(&s);
            }
            inner.sinks.clear();
            inner.sources.clear();
            inner.sink_inputs.clear();
            inner.source_outputs.clear();
            inner.refresh_queued = false;
            inner.source_alsa_cards.clear();
            inner.ping_sent = None;
            inner.unanswered_since = None;
            inner.connecting_since = Some(Instant::now());
            inner.context = None;
            inner.mainloop = None;
        }

        let Some(ml) = pulse_glib::Mainloop::new(None) else {
            Self::fail(rc, "Could not create the audio main loop");
            return;
        };
        let mut proplist = Proplist::new().expect("proplist");
        let _ = proplist.set_str(properties::APPLICATION_NAME, "Gleem Crossfade");
        let _ = proplist.set_str(properties::APPLICATION_ID, crate::APP_ID);
        let _ = proplist.set_str(properties::APPLICATION_ICON_NAME, "audio-card");
        let Some(mut ctx) = Context::new_with_proplist(&ml, "Gleem Crossfade", &proplist) else {
            Self::fail(rc, "Could not create the audio server context");
            return;
        };
        let weak = Rc::downgrade(rc);
        ctx.set_state_callback(Some(Box::new(move || {
            if let Some(rc) = weak.upgrade() {
                Self::on_state_change(&rc);
            }
        })));
        if let Err(e) = ctx.connect(None, CtxFlagSet::NOFLAGS, None) {
            Self::fail(rc, &format!("Could not connect to the audio server: {e}"));
            return;
        }
        let mut inner = rc.borrow_mut();
        inner.mainloop = Some(ml);
        inner.context = Some(ctx);
    }

    // ---- Public reconcilers driven by the UI --------------------------------

    /// Tear down and recreate the routing for one channel from its config.
    /// If the channel no longer exists in the config, this just tears it down.
    pub fn rebuild_channel(&self, id: u64) {
        Self::rebuild_channel_inner(&self.inner, id);
    }

    /// Apply a change to a channel's effects. VST rack edits (add, remove,
    /// reorder, enable) go to the running host live when the rest of the
    /// channel's wiring stays as it is, so audio keeps flowing and the
    /// other plugins are not reloaded; anything else rebuilds the channel.
    pub fn apply_channel_effects(&self, id: u64) {
        if !self.try_live_rack_edit(id) {
            Self::rebuild_channel_inner(&self.inner, id);
        }
    }

    fn try_live_rack_edit(&self, id: u64) -> bool {
        // The catalog is only needed to compare the LV2 chain; never wait
        // for the warm-up scan here.
        if lv2::scan_pending() {
            return false;
        }
        let mut inner = self.inner.borrow_mut();
        let Some(cfg) = inner.config.borrow().channel(id).cloned() else {
            return false;
        };
        let wired = inner
            .channels
            .get(&id)
            .is_some_and(|rt| rt.vst_wired && rt.pending_wire.is_none());
        if !wired || cfg.enabled_vsts().is_empty() || !inner.fx.vst_editable(id) {
            return false;
        }
        let catalog = if cfg.effects.is_empty() {
            None
        } else {
            lv2::catalog()
        };
        let conf = fx::chain_conf(id, &cfg, catalog.as_deref());
        if !inner.fx.chain_is(id, conf.as_deref()) {
            return false;
        }
        inner.fx.ensure_vst_host(id, &cfg)
    }

    pub fn apply_channel_mix(&self, id: u64, mix: MixId) {
        Self::apply_channel_mix_inner(&self.inner, id, mix);
    }

    /// Apply a mix's master level: on its device loopback for a hardware
    /// output, folded into every send for a microphone mix.
    pub fn apply_master(&self, mix: MixId) {
        Self::apply_master_inner(&self.inner, mix);
    }

    /// Bring the server in line with `config.mixes`: create the bus,
    /// microphone, meter and every channel's send of a new mix, tear down
    /// removed ones, and swap the output stage of a mix whose kind or name
    /// changed — without touching any other mix, so editing mixes never
    /// interrupts audio elsewhere.
    pub fn apply_mixes(&self) {
        Self::reconcile_mixes(&self.inner);
    }

    /// Reload every loopback whose latency no longer matches the config:
    /// after the base latency, low-latency monitoring or a channel's
    /// lip-sync delay changed. Only the affected loopbacks are touched.
    pub fn apply_latency(&self) {
        Self::reconcile_latency(&self.inner);
    }

    /// Apply a channel's input conditioning (mapping, gain, balance,
    /// polarity): live on its running filter chain when the chain already
    /// has the right input mapping, otherwise by rewiring the channel.
    pub fn apply_conditioning(&self, id: u64) {
        Self::apply_conditioning_inner(&self.inner, id);
    }

    /// Point a channel's meter at its configured tap.
    pub fn apply_meter_tap(&self, id: u64) {
        Self::wire_meter(&self.inner, id);
    }

    /// Route a hardware-output mix to its configured (or the default) sink.
    pub fn setup_mix_output(&self, mix: MixId) {
        if let Some(rt) = self.inner.borrow_mut().mixes.get_mut(&mix) {
            rt.out_since = None;
        }
        Self::setup_mix_output_inner(&self.inner, mix);
    }

    /// How many microphone mixes the platform can expose (`None` = no
    /// limit beyond `MAX_MIXES`).
    pub fn max_virtual_mics(&self) -> Option<usize> {
        None
    }

    /// Push a control-port value into a channel's running filter chain
    /// without rebuilding it. `mono` mirrors the value onto both per-lane
    /// instances of a mono plugin.
    pub fn set_effect_control(
        &self,
        channel: u64,
        effect_id: u64,
        mono: bool,
        symbol: &str,
        value: f64,
    ) {
        let inner = self.inner.borrow();
        inner
            .fx
            .set_controls(channel, &fx::effect_labels(effect_id, mono), symbol, value);
    }

    /// Runtime state (load status + parameters) of a channel's VST rack.
    pub fn vst_runtime(&self, id: u64) -> Vec<crate::rack::VstRuntime> {
        self.inner.borrow().fx.vst_runtime(id)
    }

    /// Push a parameter value into a channel's running VST rack without
    /// rebuilding anything.
    pub fn set_vst_param(&self, channel: u64, cfg_id: u64, index: u32, value: f64) {
        self.inner
            .borrow_mut()
            .fx
            .set_vst_param(channel, cfg_id, index, value);
    }

    /// Open a VST plugin's own editor window (hosted by the helper).
    pub fn show_vst_ui(&self, channel: u64, cfg_id: u64) {
        self.inner.borrow_mut().fx.show_vst_ui(channel, cfg_id, true);
    }

    /// Unload everything we created on the server, then call `done`.
    pub fn shutdown(&self, done: Box<dyn Fn() + 'static>) {
        let rc = &self.inner;
        let (mods, helpers) = {
            let mut inner = rc.borrow_mut();
            inner.shutting_down = true;
            inner.ready = false;
            let helpers = inner.fx.shutdown_all();
            for (_, s) in inner.peaks.drain() {
                Self::drop_peak(&s);
            }
            (inner.owned_modules.drain().collect::<Vec<u32>>(), helpers)
        };
        // Done once the modules are unloaded and every effect helper has
        // exited (they save plugin state on the way out; stragglers are
        // killed after a grace period).
        let intro = if mods.is_empty() {
            None
        } else {
            Self::introspect(rc)
        };
        let pending = 1 + if intro.is_some() { mods.len() } else { 0 };
        let remaining = Rc::new(Cell::new(pending));
        let finish: Rc<dyn Fn()> = Rc::new(move || {
            remaining.set(remaining.get().saturating_sub(1));
            if remaining.get() == 0 {
                done();
            }
        });
        if let Some(mut intro) = intro {
            for m in mods {
                let finish = finish.clone();
                let _ = intro.unload_module(m, move |_| finish());
            }
        }
        fx::when_exited(helpers, move || finish());
    }

    // ---- Getters for the UI --------------------------------------------------

    pub fn sources(&self) -> Vec<SourceEntry> {
        self.inner
            .borrow()
            .sources
            .iter()
            .filter(|s| !s.name.starts_with(OWN_PREFIX))
            .cloned()
            .collect()
    }

    pub fn output_sinks(&self) -> Vec<SinkEntry> {
        self.inner
            .borrow()
            .sinks
            .iter()
            .filter(|(_, s)| !s.name.starts_with(OWN_PREFIX))
            .map(|(_, s)| s.clone())
            .collect()
    }

    pub fn app_names(&self) -> Vec<String> {
        let inner = self.inner.borrow();
        let mut set = BTreeSet::new();
        for si in inner.sink_inputs.values() {
            if si
                .owner_module
                .is_some_and(|m| inner.owned_modules.contains(&m))
            {
                continue;
            }
            if let Some(n) = &si.app_name
                && !n.is_empty() {
                    set.insert(n.clone());
                }
        }
        set.into_iter().collect()
    }

    pub fn source_description(&self, name: &str) -> Option<String> {
        self.inner
            .borrow()
            .sources
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.description.clone())
    }

    pub fn default_sink(&self) -> Option<String> {
        self.inner.borrow().default_sink.clone()
    }

    pub fn default_source(&self) -> Option<String> {
        self.inner.borrow().default_source.clone()
    }

    /// Unlike `output_sinks`/`sources`, these also see Crossfade's own devices.
    pub fn has_sink(&self, name: &str) -> bool {
        self.inner.borrow().sinks.iter().any(|(_, e)| e.name == name)
    }

    pub fn has_source(&self, name: &str) -> bool {
        self.inner.borrow().sources.iter().any(|s| s.name == name)
    }

    /// Device name of the output device a channel exposes (when its
    /// assignment provides one).
    pub fn channel_sink(&self, id: u64) -> Option<String> {
        Some(channel_sink_name(id))
    }

    /// How the channel's own output device is called in other apps.
    pub fn channel_device_label(&self, id: u64) -> String {
        let inner = self.inner.borrow();
        let cfg = inner.config.borrow();
        let name = cfg.channel(id).map(|c| c.name.as_str()).unwrap_or_default();
        channel_sink_description(id, name)
    }

    /// Device name of the "Crossfade Stream Mix" microphone.
    pub fn stream_mic(&self) -> Option<String> {
        self.mix_mic(MixId::STREAM)
    }

    /// Device name of a microphone mix's capture device.
    pub fn mix_mic(&self, mix: MixId) -> Option<String> {
        let inner = self.inner.borrow();
        let cfg = inner.config.borrow();
        cfg.mix(mix)
            .filter(|m| !m.is_output())
            .map(|_| mic_source_name(mix))
    }

    /// Where a mix can be found: the microphone name other apps show for a
    /// microphone mix, the device it plays on for a hardware output.
    pub fn mix_device_label(&self, mix: MixId) -> String {
        let inner = self.inner.borrow();
        let cfg = inner.config.borrow();
        let Some(m) = cfg.mix(mix) else {
            return String::new();
        };
        match &m.kind {
            MixKind::VirtualMic => m.mic_description(),
            MixKind::Output { device } => device
                .as_ref()
                .and_then(|d| inner.sinks.iter().find(|(_, e)| &e.name == d))
                .map(|(_, e)| e.description.clone())
                .unwrap_or_else(|| "System default output".to_string()),
        }
    }

    pub fn set_default_sink(&self, name: &str) {
        let mut inner = self.inner.borrow_mut();
        if let Some(ctx) = inner
            .context
            .as_mut()
            .filter(|c| c.get_state() == CtxState::Ready)
        {
            let _ = ctx.set_default_sink(name, |_| {});
        }
    }

    pub fn set_default_source(&self, name: &str) {
        let mut inner = self.inner.borrow_mut();
        if let Some(ctx) = inner
            .context
            .as_mut()
            .filter(|c| c.get_state() == CtxState::Ready)
        {
            let _ = ctx.set_default_source(name, |_| {});
        }
    }

    /// Set a capture device's volume (percent of `Volume::NORMAL`).
    pub fn set_source_volume(&self, name: &str, percent: f64) {
        let channels = {
            let inner = self.inner.borrow();
            let Some(s) = inner.sources.iter().find(|s| s.name == name) else {
                return;
            };
            s.channels
        };
        let Some(mut intro) = Self::introspect(&self.inner) else {
            return;
        };
        let cv = volume_cv(channels, percent / 100.0);
        let _ = intro.set_source_volume_by_name(name, &cv, None);
    }

    /// Set an output device's volume (percent of `Volume::NORMAL`).
    pub fn set_sink_volume(&self, name: &str, percent: f64) {
        let channels = {
            let inner = self.inner.borrow();
            let Some((_, s)) = inner.sinks.iter().find(|(_, e)| e.name == name) else {
                return;
            };
            s.channels
        };
        let Some(mut intro) = Self::introspect(&self.inner) else {
            return;
        };
        let cv = volume_cv(channels, percent / 100.0);
        let _ = intro.set_sink_volume_by_name(name, &cv, None);
    }

    /// The Wave XLR's capture device ("Elgato Wave XLR Mono"), if connected.
    pub fn wave_xlr_source(&self) -> Option<SourceEntry> {
        self.find_capture(is_wave_xlr)
    }

    /// The Wave XLR's output device ("Elgato Wave XLR Analog Stereo"), if
    /// connected.
    pub fn wave_xlr_sink(&self) -> Option<SinkEntry> {
        self.find_playback(is_wave_xlr)
    }

    /// The capture device of any connected Elgato Wave interface.
    pub fn wave_source(&self) -> Option<SourceEntry> {
        self.find_capture(is_elgato_wave)
    }

    /// The output device of any connected Elgato Wave interface.
    pub fn wave_sink(&self) -> Option<SinkEntry> {
        self.find_playback(is_elgato_wave)
    }

    fn find_capture(&self, matches: fn(&str, &str) -> bool) -> Option<SourceEntry> {
        let inner = self.inner.borrow();
        inner
            .sources
            .iter()
            .find(|s| {
                !s.is_monitor && !s.name.starts_with(OWN_PREFIX) && matches(&s.name, &s.description)
            })
            .cloned()
    }

    fn find_playback(&self, matches: fn(&str, &str) -> bool) -> Option<SinkEntry> {
        let inner = self.inner.borrow();
        inner
            .sinks
            .iter()
            .map(|(_, e)| e)
            .find(|e| !e.name.starts_with(OWN_PREFIX) && matches(&e.name, &e.description))
            .cloned()
    }

    // ---- Liveness and capture state for the Elgato Wave watchdog -------------

    /// Send a cheap request to the server (unless one is in flight) so
    /// `server_unresponsive_for` can tell a hung server from a quiet one.
    /// libpulse gives up on a request after 30 s without calling back, so
    /// an old unanswered probe is followed by a new one.
    pub fn ping(&self) {
        const RESEND: Duration = Duration::from_secs(20);
        let Some(intro) = Self::introspect(&self.inner) else {
            return;
        };
        {
            let mut inner = self.inner.borrow_mut();
            let now = Instant::now();
            if inner.ping_sent.is_some_and(|t| now - t < RESEND) {
                return;
            }
            inner.ping_sent = Some(now);
            inner.unanswered_since.get_or_insert(now);
        }
        let weak = Rc::downgrade(&self.inner);
        let _ = intro.get_server_info(move |_| {
            if let Some(rc) = weak.upgrade() {
                let mut inner = rc.borrow_mut();
                inner.ping_sent = None;
                inner.unanswered_since = None;
            }
        });
    }

    /// How long the server has left a request unanswered, or how long a
    /// connection attempt has been hanging (or timed out). Zero while it
    /// answers, and while there is no connection for any other reason.
    pub fn server_unresponsive_for(&self) -> Duration {
        let inner = self.inner.borrow();
        [inner.unanswered_since, inner.connecting_since]
            .into_iter()
            .flatten()
            .map(|t| t.elapsed())
            .max()
            .unwrap_or_default()
    }

    /// ALSA cards of the hardware capture devices Crossfade's loopbacks are
    /// currently recording from (their capture PCM must be running).
    pub fn capturing_alsa_cards(&self) -> Vec<u32> {
        let inner = self.inner.borrow();
        let mut cards: Vec<u32> = inner
            .channels
            .values()
            .flat_map(|rt| rt.sends.values().chain([&rt.input_loop]))
            .filter(|l| l.sink_input.is_some())
            .filter_map(|l| inner.source_outputs.get(&l.source_output?))
            .filter_map(|so| inner.source_alsa_cards.get(&so.source).copied())
            .collect();
        cards.sort_unstable();
        cards.dedup();
        cards
    }

    // ---- Internals -----------------------------------------------------------

    fn emit(rc: &Rc<RefCell<Inner>>, ev: AudioEvent) {
        let handler = rc.borrow().handler.clone();
        if let Some(h) = handler {
            glib::idle_add_local_once(move || h(ev));
        }
    }

    fn fail(rc: &Rc<RefCell<Inner>>, msg: &str) {
        rc.borrow_mut().ready = false;
        Self::emit(rc, AudioEvent::Failed(msg.to_string()));
    }

    /// Detach a peak stream so it can be dropped safely. The read callback
    /// must be cleared first: libpulse may still hold queued events for the
    /// stream, and dispatching one into the freed closure after the Rust
    /// wrapper is gone crashes with a wild jump (observed as SIGSEGV in
    /// do_read/request_cb_proxy when a metered source vanishes mid-rebuild).
    ///
    /// A stream the server has not confirmed yet can't be disconnected
    /// (libpulse refuses with BADSTATE), and simply dropping it would leave
    /// an orphaned record stream on the server for the rest of the session
    /// (lingering unlinked, see CAPTURE_STAY_PUT, or re-linking to its
    /// device when that returns). Such a stream is disconnected as soon as
    /// it is up; its state callback keeps it alive until then.
    fn drop_peak(stream: &Rc<RefCell<Stream>>) {
        let mut s = stream.borrow_mut();
        s.set_read_callback(None);
        if s.get_state() != StreamState::Creating {
            let _ = s.disconnect();
            return;
        }
        let slot = Rc::new(RefCell::new(Some(stream.clone())));
        s.set_state_callback(Some(Box::new(move || {
            let Some(st) = slot.borrow().clone() else {
                return;
            };
            let Ok(mut s) = st.try_borrow_mut() else {
                return;
            };
            match s.get_state() {
                StreamState::Unconnected | StreamState::Creating => return,
                StreamState::Ready => {
                    let _ = s.disconnect();
                }
                StreamState::Failed | StreamState::Terminated => {}
            }
            drop(s);
            // Clearing the callback from inside itself would free the
            // running closure; release the stream from an idle instead.
            if let Some(st) = slot.borrow_mut().take() {
                glib::idle_add_local_once(move || {
                    st.borrow_mut().set_state_callback(None);
                });
            }
        })));
    }

    fn introspect(
        rc: &Rc<RefCell<Inner>>,
    ) -> Option<pulse::context::introspect::Introspector> {
        let inner = rc.borrow();
        inner
            .context
            .as_ref()
            .filter(|c| c.get_state() == CtxState::Ready)
            .map(|c| c.introspect())
    }

    fn on_state_change(rc: &Rc<RefCell<Inner>>) {
        let state = rc.borrow().context.as_ref().map(|c| c.get_state());
        if matches!(state, Some(CtxState::Ready | CtxState::Failed | CtxState::Terminated)) {
            let mut inner = rc.borrow_mut();
            // A connection attempt that timed out keeps counting as an
            // unresponsive server (see server_unresponsive_for).
            let timed_out = inner.context.as_ref().is_some_and(|c| {
                matches!(
                    pulse::error::Code::try_from(c.errno()),
                    Ok(pulse::error::Code::Timeout)
                )
            });
            if !timed_out {
                inner.connecting_since = None;
            }
        }
        match state {
            Some(CtxState::Ready) => Self::on_ready(rc),
            Some(CtxState::Failed) => {
                Self::fail(rc, "The connection to the audio server failed.")
            }
            Some(CtxState::Terminated)
                if !rc.borrow().shutting_down => {
                    Self::fail(rc, "The audio server terminated the connection.");
                }
            _ => {}
        }
    }

    fn on_ready(rc: &Rc<RefCell<Inner>>) {
        {
            let mut inner = rc.borrow_mut();
            let weak = Rc::downgrade(rc);
            let Some(ctx) = inner.context.as_mut() else {
                return;
            };
            ctx.set_subscribe_callback(Some(Box::new(move |facility, _op, _idx| {
                if let Some(rc) = weak.upgrade()
                    && matches!(
                        facility,
                        Some(
                            Facility::Sink
                                | Facility::Source
                                | Facility::SinkInput
                                | Facility::SourceOutput
                                | Facility::Server
                        )
                    ) {
                        Self::schedule_refresh(&rc);
                    }
            })));
            ctx.subscribe(
                InterestMaskSet::SINK
                    | InterestMaskSet::SOURCE
                    | InterestMaskSet::SINK_INPUT
                    | InterestMaskSet::SOURCE_OUTPUT
                    | InterestMaskSet::SERVER,
                |_| {},
            );
        }
        Self::cleanup_leftovers(rc);
    }

    /// Unload Crossfade modules left over from a crashed session, then create
    /// the virtual sinks fresh.
    fn cleanup_leftovers(rc: &Rc<RefCell<Inner>>) {
        let Some(intro) = Self::introspect(rc) else {
            return;
        };
        let weak = Rc::downgrade(rc);
        let found: Rc<RefCell<Vec<u32>>> = Rc::default();
        let _ = intro.get_module_info_list(move |res| match res {
            ListResult::Item(m) => {
                let name = m.name.as_deref().unwrap_or("");
                let arg = m.argument.as_deref().unwrap_or("");
                if (name == "module-null-sink"
                    || name == "module-loopback"
                    || name == "module-remap-source")
                    && (arg.contains(OWN_PREFIX) || arg.contains(LEGACY_PREFIX))
                {
                    found.borrow_mut().push(m.index);
                }
            }
            ListResult::End | ListResult::Error => {
                let Some(rc) = weak.upgrade() else {
                    return;
                };
                let mods = found.take();
                let Some(mut intro) = Self::introspect(&rc) else {
                    return;
                };
                if mods.is_empty() {
                    Self::create_virtual_sinks(&rc);
                    return;
                }
                // Wait for every unload to finish before creating the new
                // buses: a leftover sink with the same name would win the
                // race, and our meters/loopbacks (which attach by name)
                // would bind to the doomed node and die with it.
                let remaining = Rc::new(Cell::new(mods.len()));
                for m in mods {
                    let weak = weak.clone();
                    let remaining = remaining.clone();
                    let _ = intro.unload_module(m, move |_| {
                        remaining.set(remaining.get().saturating_sub(1));
                        if remaining.get() == 0
                            && let Some(rc) = weak.upgrade() {
                                Self::create_virtual_sinks(&rc);
                            }
                    });
                }
            }
        });
    }

    /// Create every configured mix bus; once all of them are up the
    /// manager is ready and the channels are wired.
    fn create_virtual_sinks(rc: &Rc<RefCell<Inner>>) {
        let mixes: Vec<MixConfig> = rc.borrow().config.borrow().mixes.clone();
        let pending = Rc::new(Cell::new(mixes.len()));
        for mix in mixes {
            let pending = pending.clone();
            let weak = Rc::downgrade(rc);
            let loaded = Self::create_bus(rc, &mix, move |ok| {
                let Some(rc) = weak.upgrade() else {
                    return;
                };
                if !ok {
                    Self::fail(&rc, "Could not create the virtual mix devices.");
                    return;
                }
                pending.set(pending.get().saturating_sub(1));
                if pending.get() == 0 {
                    Self::finish_bootstrap(&rc);
                }
            });
            if !loaded {
                Self::fail(rc, "Could not create the virtual mix devices.");
                return;
            }
        }
    }

    /// Load a mix's null sink and register its runtime entry. `done` gets
    /// whether the bus is up (false also when the mix was removed while
    /// the load was in flight). Returns false if the request could not be
    /// sent at all.
    fn create_bus(
        rc: &Rc<RefCell<Inner>>,
        mix: &MixConfig,
        done: impl FnOnce(bool) + 'static,
    ) -> bool {
        let Some(mut intro) = Self::introspect(rc) else {
            return false;
        };
        let id = mix.id;
        rc.borrow_mut().mixes.entry(id).or_default();
        // The buses deliberately are NOT called "… Mix": they show up in
        // speaker lists, and the name users should look for — the
        // "Crossfade Stream Mix" microphone — belongs to the remap-source.
        let icon = if mix.is_output() {
            "audio-headphones"
        } else {
            "audio-input-microphone"
        };
        let args = format!(
            "sink_name={} sink_properties='device.description=\"Crossfade {} Bus\" device.icon_name={icon}'",
            bus_sink_name(id),
            sanitize_desc(mix.short_label()),
        );
        let weak = Rc::downgrade(rc);
        // The loader takes an FnMut; it is only ever called once.
        let mut done = Some(done);
        let _ = intro.load_module("module-null-sink", &args, move |idx| {
            let Some(rc) = weak.upgrade() else {
                return;
            };
            let Some(done) = done.take() else {
                return;
            };
            if idx == INVALID_INDEX {
                rc.borrow_mut().mixes.remove(&id);
                done(false);
                return;
            }
            let stale = {
                let mut inner = rc.borrow_mut();
                let wanted = inner.config.borrow().mix(id).is_some() && !inner.shutting_down;
                match inner.mixes.get_mut(&id) {
                    Some(rt) if wanted => {
                        rt.bus_module = Some(idx);
                        inner.owned_modules.insert(idx);
                        false
                    }
                    _ => true,
                }
            };
            if stale {
                if let Some(mut intro) = Self::introspect(&rc) {
                    let _ = intro.unload_module(idx, |_| {});
                }
                done(false);
                return;
            }
            done(true);
        });
        true
    }

    fn finish_bootstrap(rc: &Rc<RefCell<Inner>>) {
        {
            let mut inner = rc.borrow_mut();
            if inner.shutting_down {
                return;
            }
            inner.ready = true;
            // Hold back the device loopbacks until the capture loopbacks are
            // up (capture-before-playback; see outputs_deferred).
            inner.outputs_deferred = true;
        }
        Self::outputs_defer_timeout(rc);
        Self::emit(rc, AudioEvent::Ready);
        let mixes: Vec<MixId> = rc.borrow().mixes.keys().copied().collect();
        for mix in mixes {
            Self::mix_endpoint(rc, mix);
            Self::create_peak(rc, LevelTarget::Mix(mix), &bus_monitor(mix));
        }
        let ids: Vec<u64> = {
            let inner = rc.borrow();
            let cfg = inner.config.borrow();
            cfg.channels.iter().map(|c| c.id).collect()
        };
        for id in ids {
            Self::rebuild_channel_inner(rc, id);
        }
        Self::schedule_refresh(rc);
    }

    /// Make the server's mixes match the config (see `apply_mixes`).
    fn reconcile_mixes(rc: &Rc<RefCell<Inner>>) {
        enum Step {
            Create(MixConfig),
            Remove(MixId),
            /// Kind or name changed: rebuild the output stage.
            Endpoint(MixId),
        }
        let steps: Vec<Step> = {
            let inner = rc.borrow();
            if !inner.ready || inner.shutting_down {
                // Before the bootstrap the config alone decides what gets
                // created, so there is nothing to reconcile yet.
                return;
            }
            let cfg = inner.config.borrow();
            let mut steps: Vec<Step> = inner
                .mixes
                .keys()
                .filter(|id| cfg.mix(**id).is_none())
                .map(|id| Step::Remove(*id))
                .collect();
            for m in &cfg.mixes {
                match inner.mixes.get(&m.id) {
                    None => steps.push(Step::Create(m.clone())),
                    Some(rt) if rt.bus_module.is_some() => {
                        let stale_mic = match m.kind {
                            MixKind::VirtualMic => {
                                rt.out.module.is_some()
                                    || (!rt.mic_pending
                                        && (rt.mic_module.is_none()
                                            || rt.mic_desc != m.mic_description()))
                            }
                            MixKind::Output { .. } => rt.mic_module.is_some(),
                        };
                        if stale_mic {
                            steps.push(Step::Endpoint(m.id));
                        }
                    }
                    Some(_) => {}
                }
            }
            steps
        };
        for step in steps {
            match step {
                Step::Remove(id) => Self::teardown_mix(rc, id),
                Step::Endpoint(id) => Self::mix_endpoint(rc, id),
                Step::Create(mix) => {
                    let weak = Rc::downgrade(rc);
                    let id = mix.id;
                    Self::create_bus(rc, &mix, move |ok| {
                        let Some(rc) = weak.upgrade() else {
                            return;
                        };
                        if ok {
                            Self::mix_bus_ready(&rc, id);
                        }
                    });
                }
            }
        }
        // A mix that switched between microphone and hardware output
        // changes which latency (and lip-sync delay) its sends need.
        Self::reconcile_latency(rc);
        Self::schedule_refresh(rc);
    }

    /// Hand out a fresh loopback load-request token.
    fn next_request(rc: &Rc<RefCell<Inner>>) -> u64 {
        let mut inner = rc.borrow_mut();
        inner.last_request += 1;
        inner.last_request
    }

    /// See `apply_latency`. Sends and FX input loopbacks are reloaded in
    /// place (the channel's sink, FX chain and other sends stay up). Device
    /// loopbacks go through the same bounce as a capture device appearing:
    /// torn down and recreated once the capture side runs again, so a
    /// Wave XLR never sees its playback stream open first.
    fn reconcile_latency(rc: &Rc<RefCell<Inner>>) {
        struct Reload {
            id: u64,
            generation: u64,
            /// (mix, source) of each send to recreate.
            sends: Vec<(MixId, String)>,
            /// (source, sink) of the FX input loopback.
            input: Option<(String, String)>,
        }
        let (reloads, outputs, unload) = {
            let mut inner = rc.borrow_mut();
            if !inner.ready || inner.shutting_down {
                return;
            }
            let config = inner.config.clone();
            let cfg = config.borrow();
            let monitoring = cfg.linux_audio.monitoring_latency_ms();
            let mut unload = Vec::new();
            let mut reloads = Vec::new();
            for (&id, rt) in &mut inner.channels {
                let mut r = Reload {
                    id,
                    generation: rt.generation,
                    sends: Vec::new(),
                    input: None,
                };
                for (&mix, l) in &mut rt.sends {
                    // Empty target: never requested (parked channel).
                    if l.target.is_empty() || l.latency == cfg.send_latency_ms(id, mix) {
                        continue;
                    }
                    unload.extend(l.module.take());
                    r.sends.push((mix, l.source_target.clone()));
                }
                let il = &mut rt.input_loop;
                if !il.target.is_empty() && il.latency != monitoring {
                    unload.extend(il.module.take());
                    r.input = Some((il.source_target.clone(), il.target.clone()));
                }
                if !r.sends.is_empty() || r.input.is_some() {
                    reloads.push(r);
                }
            }
            let outputs: Vec<MixId> = inner
                .mixes
                .iter()
                .filter(|(_, rt)| {
                    (rt.out.module.is_some() || rt.out_pending) && rt.out_latency != monitoring
                })
                .map(|(id, _)| *id)
                .collect();
            drop(cfg);
            for m in &unload {
                inner.owned_modules.remove(m);
            }
            (reloads, outputs, unload)
        };
        if let Some(mut intro) = Self::introspect(rc) {
            for m in unload {
                let _ = intro.unload_module(m, |_| {});
            }
        }
        Self::bounce_outputs(rc, &outputs);
        for r in reloads {
            if let Some((source, sink)) = r.input {
                Self::create_input_loopback(rc, r.id, r.generation, &source, &sink);
            }
            for (mix, source) in r.sends {
                Self::create_send(rc, r.id, r.generation, &source, mix);
            }
        }
        Self::schedule_refresh(rc);
    }

    /// See `apply_conditioning`.
    fn apply_conditioning_inner(rc: &Rc<RefCell<Inner>>, id: u64) {
        let live = {
            let inner = rc.borrow();
            let cfg = inner.config.borrow();
            let (Some(c), Some(rt)) = (cfg.channel(id), inner.channels.get(&id)) else {
                return;
            };
            if rt.pending_wire.is_none()
                && rt.cond_map == Some(c.input_map)
                && inner.fx.chain_running(id)
            {
                Some(fx::conditioning_params(c))
            } else if rt.cond_map.is_some() || c.conditioning_active() {
                // The chain must be (re)built with another mapping, or
                // spawned in the first place.
                None
            } else {
                // No chain, and none needed.
                return;
            }
        };
        match live {
            Some(params) => rc.borrow().fx.set_params(id, &params),
            None => Self::rebuild_channel_inner(rc, id),
        }
    }

    /// Record what a freshly wired channel's meter can tap, then attach it.
    fn set_meter_sources(
        rc: &Rc<RefCell<Inner>>,
        id: u64,
        generation_id: u64,
        input: &str,
        post: &str,
    ) {
        {
            let mut inner = rc.borrow_mut();
            let Some(rt) = inner.channels.get_mut(&id).filter(|rt| rt.generation == generation_id)
            else {
                return;
            };
            rt.meter_input = Some(input.to_string());
            rt.meter_post = Some(post.to_string());
        }
        Self::wire_meter(rc, id);
    }

    /// (Re)attach a channel's meter to the tap its config asks for. The
    /// post-fader tap meters the post-effects signal; the peak callback
    /// scales it by the Monitor send's gain.
    fn wire_meter(rc: &Rc<RefCell<Inner>>, id: u64) {
        let source = {
            let inner = rc.borrow();
            let tap = inner.config.borrow().channel(id).map(|c| c.meter_tap);
            let Some(rt) = inner.channels.get(&id) else {
                return;
            };
            match tap {
                Some(MeterTap::Input) => rt.meter_input.clone(),
                Some(MeterTap::PostEffects | MeterTap::PostFader) => rt.meter_post.clone(),
                None => None,
            }
        };
        if let Some(source) = source {
            Self::create_peak(rc, LevelTarget::Channel(id), &source);
        }
    }

    /// A mix created at runtime got its bus: add its output stage, meter
    /// and every wired channel's send. Parked channels pick their send up
    /// when they wire; `target` is set eagerly by create_send, so a send
    /// whose load is still in flight is not created twice.
    fn mix_bus_ready(rc: &Rc<RefCell<Inner>>, mix: MixId) {
        Self::mix_endpoint(rc, mix);
        Self::create_peak(rc, LevelTarget::Mix(mix), &bus_monitor(mix));
        let wired: Vec<(u64, u64, String)> = {
            let inner = rc.borrow();
            inner
                .channels
                .iter()
                .filter_map(|(&id, rt)| {
                    let source = rt.wired_source.as_ref()?;
                    let missing = rt
                        .sends
                        .get(&mix)
                        .is_none_or(|l| l.module.is_none() && l.target.is_empty());
                    missing.then(|| (id, rt.generation, source.clone()))
                })
                .collect()
        };
        for (id, generation, source) in wired {
            Self::create_send(rc, id, generation, &source, mix);
        }
        Self::schedule_refresh(rc);
    }

    /// Unload everything belonging to a mix that left the config: its bus,
    /// microphone or device loopback, meter and every channel's send.
    fn teardown_mix(rc: &Rc<RefCell<Inner>>, mix: MixId) {
        let to_unload = {
            let mut inner = rc.borrow_mut();
            let mut mods: Vec<u32> = Vec::new();
            for rt in inner.channels.values_mut() {
                if let Some(l) = rt.sends.remove(&mix)
                    && let Some(m) = l.module
                {
                    mods.push(m);
                }
            }
            if let Some(rt) = inner.mixes.remove(&mix) {
                mods.extend([rt.out.module, rt.mic_module, rt.bus_module].into_iter().flatten());
            }
            for m in &mods {
                inner.owned_modules.remove(m);
            }
            if let Some(s) = inner.peaks.remove(&LevelTarget::Mix(mix)) {
                Self::drop_peak(&s);
            }
            mods
        };
        Self::emit(rc, AudioEvent::Level(LevelTarget::Mix(mix), vec![0.0]));
        if let Some(mut intro) = Self::introspect(rc) {
            for m in to_unload {
                let _ = intro.unload_module(m, |_| {});
            }
        }
    }

    /// Give a mix the output stage its kind asks for, removing the other
    /// one: a microphone (recreated when the mix was renamed), or a device
    /// loopback — which finish_refresh creates once outputs are no longer
    /// deferred.
    fn mix_endpoint(rc: &Rc<RefCell<Inner>>, mix: MixId) {
        let (kind, desc, to_unload) = {
            let mut inner = rc.borrow_mut();
            let Some(m) = inner.config.borrow().mix(mix).cloned() else {
                return;
            };
            let mut to_unload = Vec::new();
            let Some(rt) = inner.mixes.get_mut(&mix) else {
                return;
            };
            let desc = m.mic_description();
            match m.kind {
                MixKind::VirtualMic => {
                    rt.out_generation += 1;
                    rt.out_pending = false;
                    to_unload.extend(rt.out.module.take());
                    rt.out = Loopback::default();
                    if rt.mic_desc != desc || rt.mic_module.is_none() {
                        to_unload.extend(rt.mic_module.take());
                    }
                }
                MixKind::Output { .. } => {
                    to_unload.extend(rt.mic_module.take());
                    rt.mic_desc.clear();
                }
            }
            for m in &to_unload {
                inner.owned_modules.remove(m);
            }
            (m.kind, desc, to_unload)
        };
        if let Some(mut intro) = Self::introspect(rc) {
            for m in to_unload {
                let _ = intro.unload_module(m, |_| {});
            }
        }
        match kind {
            MixKind::VirtualMic => {
                let missing = rc
                    .borrow()
                    .mixes
                    .get(&mix)
                    .is_some_and(|rt| rt.mic_module.is_none() && !rt.mic_pending);
                if missing {
                    Self::create_mix_mic(rc, mix, &desc);
                }
            }
            MixKind::Output { .. } => Self::schedule_refresh(rc),
        }
    }

    /// Expose a mix bus as a real capture device ("Crossfade Stream Mix")
    /// so applications that hide monitor sources — Discord, most WebRTC
    /// apps — can select it as their microphone.
    fn create_mix_mic(rc: &Rc<RefCell<Inner>>, mix: MixId, desc: &str) {
        let Some(mut intro) = Self::introspect(rc) else {
            return;
        };
        let desc = sanitize_desc(desc);
        let args = format!(
            "master={} source_name={} \
             source_properties='device.description=\"{desc}\" device.icon_name=audio-input-microphone'",
            bus_monitor(mix),
            mic_source_name(mix),
        );
        if let Some(rt) = rc.borrow_mut().mixes.get_mut(&mix) {
            rt.mic_pending = true;
        }
        let weak = Rc::downgrade(rc);
        let _ = intro.load_module("module-remap-source", &args, move |idx| {
            let Some(rc) = weak.upgrade() else {
                return;
            };
            if idx == INVALID_INDEX {
                if let Some(rt) = rc.borrow_mut().mixes.get_mut(&mix) {
                    rt.mic_pending = false;
                }
                return;
            }
            let keep = {
                let mut inner = rc.borrow_mut();
                let wanted = !inner.shutting_down
                    && inner
                        .config
                        .borrow()
                        .mix(mix)
                        .is_some_and(|m| !m.is_output() && m.mic_description() == desc);
                match inner.mixes.get_mut(&mix) {
                    Some(rt) => {
                        rt.mic_pending = false;
                        let keep = wanted && rt.mic_module.is_none();
                        if keep {
                            rt.mic_module = Some(idx);
                            rt.mic_desc = desc.clone();
                            inner.owned_modules.insert(idx);
                        }
                        keep
                    }
                    None => false,
                }
            };
            if !keep {
                Self::unload_stale(&rc, idx);
                // The mix changed while this load was in flight.
                Self::reconcile_mixes(&rc);
            }
        });
    }

    /// Unload a module whose load callback found it no longer wanted.
    fn unload_stale(rc: &Rc<RefCell<Inner>>, idx: u32) {
        if idx == INVALID_INDEX {
            return;
        }
        if let Some(mut intro) = Self::introspect(rc) {
            let _ = intro.unload_module(idx, |_| {});
        }
    }

    /// Safety valve for `outputs_deferred`: never leave the user without
    /// monitor audio when capture wiring stalls (device absent, slow FX
    /// spawn, LV2 warm-up). A stale timeout can at worst clear a later
    /// deferral early, which merely restores the playback-first order.
    fn outputs_defer_timeout(rc: &Rc<RefCell<Inner>>) {
        let weak = Rc::downgrade(rc);
        glib::timeout_add_local_once(OUTPUT_HOLD, move || {
            let Some(rc) = weak.upgrade() else {
                return;
            };
            let expired = {
                let mut inner = rc.borrow_mut();
                std::mem::replace(&mut inner.outputs_deferred, false)
            };
            if expired {
                Self::schedule_refresh(&rc);
            }
        });
    }

    fn schedule_refresh(rc: &Rc<RefCell<Inner>>) {
        {
            let mut inner = rc.borrow_mut();
            if inner.refresh_queued || inner.shutting_down {
                return;
            }
            inner.refresh_queued = true;
        }
        let weak = Rc::downgrade(rc);
        glib::idle_add_local_once(move || {
            if let Some(rc) = weak.upgrade() {
                rc.borrow_mut().refresh_queued = false;
                Self::refresh(&rc);
            }
        });
    }

    fn refresh(rc: &Rc<RefCell<Inner>>) {
        let Some(intro) = Self::introspect(rc) else {
            return;
        };
        {
            let weak = Rc::downgrade(rc);
            let _ = intro.get_server_info(move |info| {
                if let Some(rc) = weak.upgrade() {
                    let mut inner = rc.borrow_mut();
                    inner.default_sink =
                        info.default_sink_name.as_ref().map(|c| c.to_string());
                    inner.default_source =
                        info.default_source_name.as_ref().map(|c| c.to_string());
                }
            });
        }
        let weak = Rc::downgrade(rc);
        let acc: Rc<RefCell<Vec<(u32, SinkEntry)>>> = Rc::default();
        let fallbacks: Rc<RefCell<Vec<FallbackSink>>> = Rc::default();
        let relays: Rc<RefCell<HashSet<String>>> = Rc::default();
        let _ = intro.get_sink_info_list(move |res| match res {
            ListResult::Item(s) => {
                if let Some(name) = s.name.as_ref() {
                    // Only sound devices have a device API; virtual sinks
                    // (ours, or another app's that may play into ours) don't.
                    let device_api = s.proplist.get_str("device.api");
                    if s.proplist.get_str("node.link-group").is_some() {
                        relays.borrow_mut().insert(name.to_string());
                    }
                    if !name.starts_with(OWN_PREFIX)
                        && let Some(api) = device_api
                    {
                        fallbacks.borrow_mut().push(FallbackSink {
                            name: name.to_string(),
                            priority: s
                                .proplist
                                .get_str("priority.session")
                                .and_then(|p| p.parse().ok())
                                .unwrap_or(0),
                            unplugged: s
                                .active_port
                                .as_ref()
                                .is_some_and(|p| p.available == PortAvailable::No),
                            bluetooth: api == "bluez5",
                            usable_since: None,
                        });
                    }
                    acc.borrow_mut().push((
                        s.index,
                        SinkEntry {
                            name: name.to_string(),
                            description: s
                                .description
                                .as_ref()
                                .map(|d| d.to_string())
                                .unwrap_or_else(|| name.to_string()),
                            volume: 100.0 * f64::from(s.volume.avg().0)
                                / f64::from(Volume::NORMAL.0),
                            channels: s.volume.len(),
                            card: s.card,
                            hw_volume: s.flags.contains(SinkFlagSet::HW_VOLUME_CTRL),
                        },
                    ));
                }
            }
            ListResult::End | ListResult::Error => {
                let Some(rc) = weak.upgrade() else {
                    return;
                };
                let settling = {
                    let mut inner = rc.borrow_mut();
                    let now = Instant::now();
                    let mut fallbacks = fallbacks.take();
                    // Nothing listed before: all of these were there first.
                    if !inner.sinks.is_empty() {
                        for s in &mut fallbacks {
                            s.track(&inner.fallback_sinks, now);
                        }
                    }
                    let settling = fallbacks
                        .iter()
                        .any(|s| s.usable_since == Some(now + BLUETOOTH_SETTLE));
                    inner.sinks = acc.take();
                    inner.fallback_sinks = fallbacks;
                    inner.relay_sinks = relays.take();
                    settling
                };
                if settling {
                    let weak = Rc::downgrade(&rc);
                    glib::timeout_add_local_once(
                        BLUETOOTH_SETTLE + Duration::from_millis(50),
                        move || {
                            if let Some(rc) = weak.upgrade() {
                                Self::schedule_refresh(&rc);
                            }
                        },
                    );
                }
                Self::refresh_sources(&rc);
            }
        });
    }

    fn refresh_sources(rc: &Rc<RefCell<Inner>>) {
        let Some(intro) = Self::introspect(rc) else {
            return;
        };
        let weak = Rc::downgrade(rc);
        let acc: Rc<RefCell<Vec<SourceEntry>>> = Rc::default();
        let alsa: Rc<RefCell<HashMap<u32, u32>>> = Rc::default();
        let _ = intro.get_source_info_list(move |res| match res {
            ListResult::Item(s) => {
                if let Some(card) = s
                    .proplist
                    .get_str("alsa.card")
                    .and_then(|c| c.parse().ok())
                {
                    alsa.borrow_mut().insert(s.index, card);
                }
                if let Some(name) = s.name.as_ref() {
                    let name = name.to_string();
                    acc.borrow_mut().push(SourceEntry {
                        is_monitor: name.ends_with(".monitor"),
                        description: s
                            .description
                            .as_ref()
                            .map(|d| d.to_string())
                            .unwrap_or_else(|| name.clone()),
                        volume: 100.0 * f64::from(s.volume.avg().0)
                            / f64::from(Volume::NORMAL.0),
                        channels: s.volume.len(),
                        index: s.index,
                        card: s.card,
                        name,
                    });
                }
            }
            ListResult::End | ListResult::Error => {
                let Some(rc) = weak.upgrade() else {
                    return;
                };
                {
                    let mut inner = rc.borrow_mut();
                    inner.sources = acc.take();
                    inner.source_alsa_cards = alsa.take();
                }
                Self::refresh_sink_inputs(&rc);
            }
        });
    }

    fn refresh_sink_inputs(rc: &Rc<RefCell<Inner>>) {
        let Some(intro) = Self::introspect(rc) else {
            return;
        };
        let weak = Rc::downgrade(rc);
        let acc: Rc<RefCell<HashMap<u32, SinkInputEntry>>> = Rc::default();
        let _ = intro.get_sink_input_info_list(move |res| match res {
            ListResult::Item(si) => {
                let app_name = si
                    .proplist
                    .get_str("application.name")
                    .or_else(|| si.name.as_ref().map(|c| c.to_string()));
                acc.borrow_mut().insert(
                    si.index,
                    SinkInputEntry {
                        index: si.index,
                        app_name,
                        sink: si.sink,
                        owner_module: si.owner_module,
                        channels: si.volume.len(),
                        volume_raw: si.volume.avg().0,
                        mute: si.mute,
                    },
                );
            }
            ListResult::End | ListResult::Error => {
                let Some(rc) = weak.upgrade() else {
                    return;
                };
                rc.borrow_mut().sink_inputs = acc.take();
                Self::refresh_source_outputs(&rc);
            }
        });
    }

    fn refresh_source_outputs(rc: &Rc<RefCell<Inner>>) {
        let Some(intro) = Self::introspect(rc) else {
            return;
        };
        let weak = Rc::downgrade(rc);
        let acc: Rc<RefCell<HashMap<u32, SourceOutputEntry>>> = Rc::default();
        let _ = intro.get_source_output_info_list(move |res| match res {
            ListResult::Item(so) => {
                acc.borrow_mut().insert(
                    so.index,
                    SourceOutputEntry {
                        source: so.source,
                        owner_module: so.owner_module,
                    },
                );
            }
            ListResult::End | ListResult::Error => {
                let Some(rc) = weak.upgrade() else {
                    return;
                };
                rc.borrow_mut().source_outputs = acc.take();
                Self::finish_refresh(&rc);
            }
        });
    }

    /// Reconciliation pass run once a refresh cycle has landed all lists.
    fn finish_refresh(rc: &Rc<RefCell<Inner>>) {
        Self::drop_orphaned_outputs(rc);
        Self::park_vanished_sources(rc);
        Self::check_pending_sources(rc);
        Self::match_pending_loopbacks(rc);
        Self::reconcile_apps(rc);
        Self::check_pending_wires(rc);
        let outputs: Vec<MixId> = {
            let mut inner = rc.borrow_mut();
            if inner.outputs_deferred && Self::source_channels_settled(&inner) {
                inner.outputs_deferred = false;
            }
            if !inner.ready || inner.outputs_deferred {
                Vec::new()
            } else {
                let (due, settled): (Vec<MixId>, Vec<MixId>) = {
                    let cfg = inner.config.borrow();
                    cfg.mixes
                        .iter()
                        .filter(|m| {
                            m.is_output()
                                && inner
                                    .mixes
                                    .get(&m.id)
                                    .is_some_and(|rt| rt.bus_module.is_some() && !rt.out_pending)
                        })
                        .map(|m| m.id)
                        .partition(|&id| Self::output_due(&inner, id))
                };
                // A move that was held back may no longer be wanted; the
                // next one gets its full OUTPUT_HOLD.
                for id in settled {
                    if let Some(rt) = inner.mixes.get_mut(&id) {
                        rt.hold_since = None;
                    }
                }
                due
            }
        };
        for mix in outputs {
            if !Self::output_held(rc, mix) {
                Self::setup_mix_output_inner(rc, mix);
            }
        }
        Self::emit(rc, AudioEvent::DevicesChanged);
    }

    /// Whether a hardware-output mix's device loopback is missing or belongs
    /// on another sink by now: its configured device appeared, or it follows
    /// the system and the default (or the device in its place) changed.
    fn output_due(inner: &Inner, mix: MixId) -> bool {
        let Some(rt) = inner.mixes.get(&mix) else {
            return false;
        };
        if rt.out.module.is_none() {
            return true;
        }
        // The default may name a sink that is already gone.
        let Some(target) = Self::output_target(inner, mix)
            .filter(|t| *t != rt.out.target && inner.sinks.iter().any(|(_, e)| e.name == *t))
        else {
            return false;
        };
        // Don't follow the default onto a sink that plays on into another
        // one: a catch-all channel would pick its stream up and feed the mix
        // back into itself.
        let cfg = inner.config.borrow();
        let chosen = matches!(
            cfg.mix(mix).map(|m| &m.kind),
            Some(MixKind::Output { device: Some(d) }) if inner.sink_named(d).is_some()
        );
        chosen || !inner.relay_sinks.contains(&target) || cfg.catch_all_channel().is_none()
    }

    /// Hold a hardware-output mix's device loopback back while a capture
    /// device on its target's card is not capturing yet — parked because
    /// only the card's playback side is listed so far, or still being wired
    /// (e.g. waiting for the channel's VST rack). The startup deferral and
    /// check_pending_sources' bounce only cover device loopbacks being torn
    /// down; this also covers creating one for the first time, which is
    /// what happens when a Wave is plugged in while Crossfade runs and
    /// wedges its firmware if playback opens first. Mixes playing on other
    /// cards are unaffected. Gives up after OUTPUT_HOLD.
    fn output_held(rc: &Rc<RefCell<Inner>>, mix: MixId) -> bool {
        let (held, arm) = {
            let mut inner = rc.borrow_mut();
            let blocked = Self::output_target(&inner, mix)
                .is_some_and(|t| Self::capture_pending_on_card(&inner, &t));
            let Some(rt) = inner.mixes.get_mut(&mix) else {
                return false;
            };
            match (blocked, rt.hold_since) {
                (false, _) => (false, false),
                (true, None) => {
                    rt.hold_since = Some(Instant::now());
                    (true, true)
                }
                (true, Some(since)) => (since.elapsed() < OUTPUT_HOLD, false),
            }
        };
        if arm {
            let weak = Rc::downgrade(rc);
            glib::timeout_add_local_once(OUTPUT_HOLD, move || {
                if let Some(rc) = weak.upgrade() {
                    Self::schedule_refresh(&rc);
                }
            });
        }
        held
    }

    /// Sink a hardware-output mix plays on: its configured device when
    /// present, else the default sink. When that is one of our own (the
    /// user made a channel the system's output), a sound device takes its
    /// place (see fallback_device). Bluetooth devices count as absent while
    /// settling. `None` for a microphone mix.
    fn output_target(inner: &Inner, mix: MixId) -> Option<String> {
        let cfg = inner.config.borrow();
        let Some(MixKind::Output { device }) = cfg.mix(mix).map(|m| &m.kind) else {
            return None;
        };
        let now = Instant::now();
        let usable = |name: &&str| {
            !inner
                .fallback_sinks
                .iter()
                .any(|s| s.name == *name && s.settling(now))
        };
        device
            .as_ref()
            .and_then(|d| inner.sink_named(d).map(|e| e.name.as_str()))
            .filter(usable)
            .or_else(|| match inner.default_sink.as_deref() {
                Some(d) if d.starts_with(OWN_PREFIX) => {
                    let current = inner
                        .mixes
                        .get(&mix)
                        .and_then(|rt| Some((rt.out.target.as_str(), rt.out_since?)));
                    fallback_device(&inner.fallback_sinks, current, now)
                }
                default => default.filter(usable),
            })
            .map(str::to_string)
    }

    /// Whether `sink` and `source` belong to the same sound card: by card
    /// index when both are listed, else by ALSA device name.
    fn same_card(inner: &Inner, sink: &str, source: &str) -> bool {
        let sink_card = inner
            .sinks
            .iter()
            .find(|(_, e)| e.name == sink)
            .and_then(|(_, e)| e.card);
        let source_card = inner
            .sources
            .iter()
            .find(|s| s.name == source)
            .and_then(|s| s.card);
        match (sink_card, source_card) {
            (Some(a), Some(b)) => a == b,
            _ => device_stem(sink).is_some_and(|s| device_stem(source) == Some(s)),
        }
    }

    /// Some `Source` channel captures from the same card as `sink` but has
    /// no running capture loopback on that device yet.
    fn capture_pending_on_card(inner: &Inner, sink: &str) -> bool {
        let cfg = inner.config.borrow();
        cfg.channels.iter().any(|c| {
            let Some(Assignment::Source { name }) = &c.assignment else {
                return false;
            };
            // The device as listed (it may carry a ".N" dedup suffix).
            let name = inner
                .source_named(name)
                .map_or(name.as_str(), |s| s.name.as_str());
            if !Self::same_card(inner, sink, name) {
                return false;
            }
            let capturing = inner.channels.get(&c.id).is_some_and(|rt| {
                rt.pending_source.is_none()
                    && rt.sends.values().chain([&rt.input_loop]).any(|l| {
                        // Attached to the device itself, not merely
                        // created (WirePlumber may have moved it away).
                        l.source_target == name
                            && l.sink_input.is_some()
                            && l
                                .source_output
                                .and_then(|so| inner.source_outputs.get(&so))
                                .is_some_and(|e| {
                                    inner
                                        .sources
                                        .iter()
                                        .any(|s| s.index == e.source && s.name == name)
                                })
                    })
            });
            !capturing
        })
    }

    /// Every `Source` channel either has its capture loopback running or is
    /// parked waiting for a device that is not on the server.
    fn source_channels_settled(inner: &Inner) -> bool {
        let cfg = inner.config.borrow();
        cfg.channels.iter().all(|c| {
            if !matches!(c.assignment, Some(Assignment::Source { .. })) {
                return true;
            }
            inner.channels.get(&c.id).is_some_and(|rt| {
                rt.pending_source.is_some()
                    || rt.input_loop.sink_input.is_some()
                    || rt.sends.values().any(|l| l.sink_input.is_some())
            })
        })
    }

    /// Wire channels parked on a capture device that has now appeared. If a
    /// hardware-output mix plays (or is configured to play) on the same
    /// card, tear its loopback down first and let the deferral logic
    /// recreate it once the capture loopbacks run: the Wave's firmware
    /// delivers a silent mic when its playback stream is opened before its
    /// capture stream. An Elgato Wave is only wired once it has been listed
    /// for WAVE_SETTLE.
    fn check_pending_sources(rc: &Rc<RefCell<Inner>>) {
        let (ready_ids, bounce, first_seen, gone) = {
            let inner = rc.borrow();
            if !inner.ready || inner.shutting_down {
                return;
            }
            let mut ids = Vec::new();
            let mut first_seen = Vec::new();
            let mut gone = Vec::new();
            let mut cards = Vec::new();
            for (&id, rt) in &inner.channels {
                let Some(p) = &rt.pending_source else {
                    continue;
                };
                let Some(s) = inner.source_named(p) else {
                    // Vanished again while settling: start over when it
                    // returns.
                    if rt.source_seen.is_some() {
                        gone.push(id);
                    }
                    continue;
                };
                if is_elgato_wave(&s.name, &s.description) {
                    match rt.source_seen {
                        None => {
                            first_seen.push(id);
                            continue;
                        }
                        Some(seen) if seen.elapsed() < WAVE_SETTLE => continue,
                        Some(_) => {}
                    }
                }
                ids.push(id);
                if s.card.is_some() {
                    cards.push(s.card);
                }
            }
            let on_card = |t: &String| {
                let tc = inner.sink_named(t).and_then(|e| e.card);
                tc.is_some() && cards.contains(&tc)
            };
            let bounce: Vec<MixId> = if ids.is_empty() {
                Vec::new()
            } else {
                let cfg = inner.config.borrow();
                cfg.mixes
                    .iter()
                    .filter_map(|m| {
                        let MixKind::Output { device } = &m.kind else {
                            return None;
                        };
                        let rt = inner.mixes.get(&m.id)?;
                        rt.out.module?;
                        [Some(&rt.out.target), device.as_ref()]
                            .into_iter()
                            .flatten()
                            .any(on_card)
                            .then_some(m.id)
                    })
                    .collect()
            };
            (ids, bounce, first_seen, gone)
        };
        if !first_seen.is_empty() || !gone.is_empty() {
            let mut inner = rc.borrow_mut();
            let now = Instant::now();
            for id in &gone {
                if let Some(rt) = inner.channels.get_mut(id) {
                    rt.source_seen = None;
                }
            }
            for id in &first_seen {
                if let Some(rt) = inner.channels.get_mut(id) {
                    rt.source_seen = Some(now);
                }
            }
        }
        if !first_seen.is_empty() {
            let weak = Rc::downgrade(rc);
            glib::timeout_add_local_once(WAVE_SETTLE, move || {
                if let Some(rc) = weak.upgrade() {
                    Self::schedule_refresh(&rc);
                }
            });
        }
        if ready_ids.is_empty() {
            return;
        }
        Self::bounce_outputs(rc, &bounce);
        for id in ready_ids {
            Self::rebuild_channel_inner(rc, id);
        }
    }

    /// Tear down the device loopbacks of these hardware-output mixes and
    /// defer them until the capture loopbacks run again (capture-before-
    /// playback, see `outputs_deferred`); finish_refresh recreates them.
    fn bounce_outputs(rc: &Rc<RefCell<Inner>>, mixes: &[MixId]) {
        if mixes.is_empty() {
            return;
        }
        rc.borrow_mut().outputs_deferred = true;
        Self::outputs_defer_timeout(rc);
        Self::unload_outputs(rc, mixes);
    }

    /// Unload the device loopbacks of these hardware-output mixes;
    /// finish_refresh recreates them (through output_held).
    fn unload_outputs(rc: &Rc<RefCell<Inner>>, mixes: &[MixId]) {
        if mixes.is_empty() {
            return;
        }
        let old: Vec<u32> = {
            let mut inner = rc.borrow_mut();
            let mut old = Vec::new();
            for mix in mixes {
                let Some(rt) = inner.mixes.get_mut(mix) else {
                    continue;
                };
                rt.out_generation += 1;
                rt.out_pending = false;
                old.extend(rt.out.module.take());
                rt.out.sink_input = None;
                rt.out.source_output = None;
            }
            for m in &old {
                inner.owned_modules.remove(m);
            }
            old
        };
        if let Some(mut intro) = Self::introspect(rc) {
            for m in old {
                let _ = intro.unload_module(m, |_| {});
            }
        }
    }

    /// Drop the device loopback of every hardware-output mix whose device
    /// left the server. The loopback outlives an unplug, and WirePlumber
    /// re-links its playback the instant the device returns — together
    /// with the channel's capture, which wedges a Wave's firmware.
    /// Recreating it instead runs through output_held, which waits for
    /// capture first.
    fn drop_orphaned_outputs(rc: &Rc<RefCell<Inner>>) {
        let orphaned: Vec<MixId> = {
            let inner = rc.borrow();
            inner
                .mixes
                .iter()
                .filter(|(_, rt)| {
                    rt.out.module.is_some()
                        && !rt.out.target.is_empty()
                        && !inner.sinks.iter().any(|(_, e)| e.name == rt.out.target)
                })
                .map(|(&id, _)| id)
                .collect()
        };
        Self::unload_outputs(rc, &orphaned);
    }

    /// Park `Source` channels whose capture device left the server, so
    /// check_pending_sources wires them afresh when it returns. Left alone,
    /// their loopbacks would be re-linked by WirePlumber the instant the
    /// device re-appears — too early for a Wave's firmware (see
    /// WAVE_SETTLE) and racing the output mixes' playback.
    fn park_vanished_sources(rc: &Rc<RefCell<Inner>>) {
        let ids: Vec<u64> = {
            let inner = rc.borrow();
            if !inner.ready || inner.shutting_down {
                return;
            }
            let cfg = inner.config.borrow();
            cfg.channels
                .iter()
                .filter(|c| {
                    let Some(Assignment::Source { name }) = &c.assignment else {
                        return false;
                    };
                    inner
                        .channels
                        .get(&c.id)
                        .is_some_and(|rt| rt.pending_source.is_none())
                        && inner.source_named(name).is_none()
                })
                .map(|c| c.id)
                .collect()
        };
        for id in ids {
            // Finds the device absent and parks the channel.
            Self::rebuild_channel_inner(rc, id);
        }
    }

    /// Associate freshly loaded loopback modules with the sink-input and
    /// source-output they created, then enforce the configured volume/mute
    /// on every managed loopback that drifted. Session managers (e.g.
    /// WirePlumber's stream-restore) may asynchronously overwrite stream
    /// volumes right after creation; re-checking on every refresh converges
    /// back to our state because we only write on mismatch.
    fn match_pending_loopbacks(rc: &Rc<RefCell<Inner>>) {
        let mut applies: Vec<(u64, MixId)> = Vec::new();
        let mut master_applies: Vec<MixId> = Vec::new();
        let mut input_applies: Vec<u64> = Vec::new();
        let mut moves = DriftMoves::default();
        {
            let mut inner = rc.borrow_mut();
            let by_module: HashMap<u32, (u32, u8)> = inner
                .sink_inputs
                .values()
                .filter_map(|e| e.owner_module.map(|m| (m, (e.index, e.channels))))
                .collect();
            let so_by_module: HashMap<u32, u32> = inner
                .source_outputs
                .iter()
                .filter_map(|(&idx, e)| e.owner_module.map(|m| (m, idx)))
                .collect();
            let ids: Vec<u64> = inner.channels.keys().copied().collect();
            for &id in &ids {
                let Some(rt) = inner.channels.get_mut(&id) else {
                    continue;
                };
                for l in rt.sends.values_mut().chain([&mut rt.input_loop]) {
                    Self::match_loopback(l, &by_module, &so_by_module);
                }
            }
            for rt in inner.mixes.values_mut() {
                Self::match_loopback(&mut rt.out, &by_module, &so_by_module);
            }

            // Detect drift between the server state and our desired state:
            // wrong volume/mute is re-applied, a loopback attached to the
            // wrong sink or capture source is moved back to its target.
            let cfg = inner.config.borrow();
            let sink_names: HashMap<u32, &str> = inner
                .sinks
                .iter()
                .map(|(i, e)| (*i, e.name.as_str()))
                .collect();
            let source_names: HashMap<u32, &str> = inner
                .sources
                .iter()
                .map(|s| (s.index, s.name.as_str()))
                .collect();
            for c in &cfg.channels {
                let Some(rt) = inner.channels.get(&c.id) else {
                    continue;
                };
                for (&mix, l) in &rt.sends {
                    let Some((vol, mute)) = cfg.send_levels(c.id, mix) else {
                        continue;
                    };
                    Self::check_drift(&inner, l, vol, mute, &sink_names, &source_names, &mut moves)
                        .then(|| applies.push((c.id, mix)));
                }
                // The FX input loopback always runs at unity gain.
                if Self::check_drift(
                    &inner,
                    &rt.input_loop,
                    1.0,
                    false,
                    &sink_names,
                    &source_names,
                    &mut moves,
                ) {
                    input_applies.push(c.id);
                }
            }
            for m in cfg.mixes.iter().filter(|m| m.is_output()) {
                let Some(rt) = inner.mixes.get(&m.id) else {
                    continue;
                };
                if Self::check_drift(
                    &inner,
                    &rt.out,
                    m.volume,
                    m.muted,
                    &sink_names,
                    &source_names,
                    &mut moves,
                ) {
                    master_applies.push(m.id);
                }
            }
        }
        // Capture first: a playback stream moved back onto a card whose
        // capture stream is being moved back in the same pass (a re-plugged
        // Wave) waits for the next refresh, which re-detects the drift once
        // capture is attached again.
        let held_sinks = {
            let inner = rc.borrow();
            let before = moves.sinks.len();
            moves.sinks.retain(|(_, sink)| {
                !moves
                    .sources
                    .iter()
                    .any(|(_, source)| Self::same_card(&inner, sink, source))
            });
            moves.sinks.len() != before
        };
        if (!moves.sinks.is_empty() || !moves.sources.is_empty())
            && let Some(mut intro) = Self::introspect(rc) {
                for (so, source) in moves.sources {
                    let _ = intro.move_source_output_by_name(so, &source, None);
                }
                for (si, sink) in moves.sinks {
                    let _ = intro.move_sink_input_by_name(si, &sink, None);
                }
            }
        if held_sinks {
            let weak = Rc::downgrade(rc);
            glib::timeout_add_local_once(Duration::from_millis(500), move || {
                if let Some(rc) = weak.upgrade() {
                    Self::schedule_refresh(&rc);
                }
            });
        }
        for (id, mix) in applies {
            Self::apply_channel_mix_inner(rc, id, mix);
        }
        for mix in master_applies {
            Self::apply_output_master(rc, mix);
        }
        for id in input_applies {
            Self::apply_input_loop_inner(rc, id);
        }
    }

    /// Fast path after a loopback module loads: look up only the sink-input
    /// it created and apply the configured volume/mute right away instead of
    /// waiting for the debounced full refresh — the shorter the window where
    /// the stream plays at its default level, the smaller the audible pop
    /// when a channel is (re)wired. No reconciliation happens here:
    /// list-wide healing (drift moves, app stream moves) must only ever run
    /// on a consistent snapshot of all lists, i.e. in finish_refresh.
    fn apply_new_loopback(rc: &Rc<RefCell<Inner>>, which: LoopbackRef, module: u32) {
        let Some(intro) = Self::introspect(rc) else {
            return;
        };
        let weak = Rc::downgrade(rc);
        let found: Rc<Cell<Option<(u32, u8)>>> = Rc::default();
        let _ = intro.get_sink_input_info_list(move |res| match res {
            ListResult::Item(si) => {
                if si.owner_module == Some(module) {
                    found.set(Some((si.index, si.volume.len())));
                }
            }
            ListResult::End | ListResult::Error => {
                let Some(rc) = weak.upgrade() else {
                    return;
                };
                let Some((si, chans)) = found.get() else {
                    return;
                };
                {
                    let mut inner = rc.borrow_mut();
                    let l = match which {
                        LoopbackRef::Send(id, mix) => inner
                            .channels
                            .get_mut(&id)
                            .and_then(|rt| rt.sends.get_mut(&mix)),
                        LoopbackRef::Input(id) => {
                            inner.channels.get_mut(&id).map(|rt| &mut rt.input_loop)
                        }
                        LoopbackRef::Out(mix) => inner.mixes.get_mut(&mix).map(|rt| &mut rt.out),
                    };
                    // The loopback may have been rebuilt meanwhile.
                    let Some(l) = l.filter(|l| l.module == Some(module)) else {
                        return;
                    };
                    l.sink_input = Some(si);
                    l.channels = chans;
                }
                match which {
                    LoopbackRef::Send(id, mix) => Self::apply_channel_mix_inner(&rc, id, mix),
                    LoopbackRef::Input(id) => Self::apply_input_loop_inner(&rc, id),
                    LoopbackRef::Out(mix) => Self::apply_output_master(&rc, mix),
                }
            }
        });
    }

    fn match_loopback(
        l: &mut Loopback,
        by_module: &HashMap<u32, (u32, u8)>,
        so_by_module: &HashMap<u32, u32>,
    ) {
        if let (Some(m), None) = (l.module, l.sink_input)
            && let Some(&(si, chans)) = by_module.get(&m) {
                l.sink_input = Some(si);
                l.channels = chans;
            }
        if let (Some(m), None) = (l.module, l.source_output)
            && let Some(&so) = so_by_module.get(&m) {
                l.source_output = Some(so);
            }
    }

    /// Re-assert unity gain on a channel's FX input loopback.
    fn apply_input_loop_inner(rc: &Rc<RefCell<Inner>>, id: u64) {
        let params = {
            let inner = rc.borrow();
            inner
                .channels
                .get(&id)
                .and_then(|rt| rt.input_loop.sink_input.map(|si| (si, rt.input_loop.channels)))
        };
        let Some((si, chans)) = params else {
            return;
        };
        let Some(mut intro) = Self::introspect(rc) else {
            return;
        };
        let cv = volume_cv(chans, 1.0);
        let _ = intro.set_sink_input_volume(si, &cv, None);
        let _ = intro.set_sink_input_mute(si, false, None);
    }

    /// Returns true when volume/mute must be re-applied; queues a move when
    /// the loopback sits on the wrong sink, or its capture stream on the
    /// wrong source (only when the intended source actually exists — after
    /// a device replug the stream may briefly point nowhere).
    fn check_drift(
        inner: &Inner,
        l: &Loopback,
        vol: f64,
        mute: bool,
        sink_names: &HashMap<u32, &str>,
        source_names: &HashMap<u32, &str>,
        moves: &mut DriftMoves,
    ) -> bool {
        // The device may have come back under a ".N" dedup name, which a
        // capture stream left unlinked by its disconnect (CAPTURE_STAY_PUT)
        // would never find by itself.
        if !l.source_target.is_empty()
            && let Some(so) = l.source_output
            && let Some(entry) = inner.source_outputs.get(&so)
            && let Some(target) = inner.source_named(&l.source_target)
            && source_names.get(&entry.source).copied() != Some(target.name.as_str())
        {
            moves.sources.push((so, target.name.clone()));
        }
        let Some(si) = l.sink_input else {
            return false;
        };
        let Some(entry) = inner.sink_inputs.get(&si) else {
            return false;
        };
        if !l.target.is_empty()
            && sink_names.get(&entry.sink).copied() != Some(l.target.as_str())
        {
            moves.sinks.push((si, l.target.clone()));
        }
        let desired = volume_cv(l.channels, vol).avg().0;
        entry.volume_raw.abs_diff(desired) > 1 || entry.mute != mute
    }

    /// Move application streams into the private sink of the channel that
    /// claims them: the first `App` channel whose match rules fit, or else
    /// the catch-all channel. Streams the user deliberately pointed at one of
    /// Crossfade's own devices are left alone by the catch-all.
    fn reconcile_apps(rc: &Rc<RefCell<Inner>>) {
        let moves: Vec<(u32, String)> = {
            let inner = rc.borrow();
            let cfg = inner.config.borrow();
            let sink_name_by_index: HashMap<u32, &str> = inner
                .sinks
                .iter()
                .map(|(i, e)| (*i, e.name.as_str()))
                .collect();
            // A channel can only take streams once its null sink is up.
            let ready_sink = |id: u64| -> Option<String> {
                inner.channels.get(&id).and_then(|rt| rt.sink_module)?;
                let target = channel_sink_name(id);
                inner
                    .sinks
                    .iter()
                    .any(|(_, e)| e.name == target)
                    .then_some(target)
            };
            let mut rules: Vec<(&[String], String)> = Vec::new();
            let mut catch_all: Option<String> = None;
            for c in &cfg.channels {
                match &c.assignment {
                    Some(a @ Assignment::App { .. }) => {
                        if let Some(target) = ready_sink(c.id) {
                            rules.push((a.apps(), target));
                        }
                    }
                    Some(Assignment::CatchAll) if catch_all.is_none() => {
                        catch_all = ready_sink(c.id);
                    }
                    _ => {}
                }
            }
            let mut moves = Vec::new();
            for si in inner.sink_inputs.values() {
                if si
                    .owner_module
                    .is_some_and(|m| inner.owned_modules.contains(&m))
                {
                    continue;
                }
                let Some(app) = si.app_name.as_deref().filter(|n| !n.is_empty()) else {
                    continue;
                };
                // Belt and braces next to the owned-module check above: never
                // let the catch-all swallow one of Crossfade's own streams —
                // their media.name starts with "Crossfade", the client's
                // application.name with "Gleem Crossfade".
                if app.starts_with("Crossfade") || app.starts_with("Gleem Crossfade") {
                    continue;
                }
                let current = sink_name_by_index.get(&si.sink).copied().unwrap_or("");
                let target = rules
                    .iter()
                    .find(|(apps, _)| apps.iter().any(|rule| config::app_matches(rule, app)))
                    .map(|(_, target)| target.as_str())
                    .or_else(|| {
                        // A stream already sitting on one of our channels was
                        // put there deliberately (from the app's own output
                        // picker) — unless that channel simply is the system
                        // default output, which is where everything nobody
                        // claims ends up anyway.
                        let deliberate = current.starts_with(OWN_PREFIX)
                            && Some(current) != inner.default_sink.as_deref();
                        catch_all.as_deref().filter(|_| !deliberate)
                    });
                if let Some(target) = target.filter(|t| *t != current) {
                    moves.push((si.index, target.to_string()));
                }
            }
            moves
        };
        if moves.is_empty() {
            return;
        }
        let Some(mut intro) = Self::introspect(rc) else {
            return;
        };
        for (idx, sink) in moves {
            let _ = intro.move_sink_input_by_name(idx, &sink, None);
        }
    }

    fn rebuild_channel_inner(rc: &Rc<RefCell<Inner>>, id: u64) {
        let (channel_cfg, generation_id, to_unload, active) = {
            let mut inner = rc.borrow_mut();
            let rt = inner.channels.entry(id).or_default();
            rt.generation += 1;
            let generation_id = rt.generation;
            rt.pending_wire = None;
            rt.pending_source = None;
            rt.source_seen = None;
            rt.wired_source = None;
            rt.cond_map = None;
            rt.meter_input = None;
            rt.meter_post = None;
            rt.vst_wired = false;
            let mut to_unload: Vec<u32> = rt.sends.values().filter_map(|l| l.module).collect();
            rt.sends.clear();
            if let Some(m) = rt.input_loop.module.take() {
                to_unload.push(m);
            }
            rt.input_loop = Loopback::default();
            if let Some(m) = rt.vstin_module.take() {
                to_unload.push(m);
            }
            if let Some(m) = rt.sink_module.take() {
                to_unload.push(m);
            }
            for m in &to_unload {
                inner.owned_modules.remove(m);
            }
            if let Some(s) = inner.peaks.remove(&LevelTarget::Channel(id)) {
                Self::drop_peak(&s);
            }
            let channel_cfg = inner
                .config
                .borrow()
                .channel(id)
                .map(|c| (c.assignment.clone(), c.name.clone()));
            if channel_cfg.is_none() {
                // Channel was removed; stale module callbacks detect the
                // missing runtime entry and clean up after themselves.
                inner.channels.remove(&id);
                inner.fx.remove_channel(id);
            }
            let active = inner.ready && !inner.shutting_down;
            (channel_cfg, generation_id, to_unload, active)
        };
        Self::emit(rc, AudioEvent::Level(LevelTarget::Channel(id), vec![0.0]));
        if let Some(mut intro) = Self::introspect(rc) {
            for m in to_unload {
                let _ = intro.unload_module(m, |_| {});
            }
        }
        if !active {
            return;
        }
        let Some((assignment, channel_name)) = channel_cfg else {
            return;
        };
        match assignment {
            None => {
                let mut inner = rc.borrow_mut();
                inner.fx.ensure_chain(id, None);
                inner.fx.kill_vst(id);
            }
            Some(Assignment::Source { name }) => {
                let present = rc.borrow().source_named(&name).map(|s| s.name.clone());
                if let Some(actual) = present {
                    Self::wire_channel_input(rc, id, generation_id, &actual);
                } else {
                    // Not on the server (yet): USB mics can enumerate
                    // seconds after login. Park the channel;
                    // check_pending_sources wires it when the device
                    // shows up.
                    if let Some(rt) = rc.borrow_mut().channels.get_mut(&id) {
                        rt.pending_source = Some(name);
                    }
                }
            }
            // App, catch-all and standalone virtual channels all expose a
            // selectable device named after the channel; apps can be routed
            // into it by Crossfade (App/CatchAll) or from the app's own
            // output device picker / OBS audio capture (all three).
            Some(Assignment::App { .. } | Assignment::CatchAll | Assignment::Virtual) => {
                let sink_name = channel_sink_name(id);
                let desc = channel_sink_description(id, &channel_name);
                let args = format!(
                    "sink_name={sink_name} sink_properties='device.description=\"{desc}\"'"
                );
                let Some(mut intro) = Self::introspect(rc) else {
                    return;
                };
                let weak = Rc::downgrade(rc);
                let _ = intro.load_module("module-null-sink", &args, move |idx| {
                    let Some(rc) = weak.upgrade() else {
                        return;
                    };
                    if idx == INVALID_INDEX {
                        return;
                    }
                    let stale = {
                        let inner = rc.borrow();
                        inner
                            .channels
                            .get(&id)
                            .is_none_or(|rt| rt.generation != generation_id)
                            || inner.shutting_down
                    };
                    if stale {
                        if let Some(mut intro) = Self::introspect(&rc) {
                            let _ = intro.unload_module(idx, |_| {});
                        }
                        return;
                    }
                    {
                        let mut inner = rc.borrow_mut();
                        inner.owned_modules.insert(idx);
                        if let Some(rt) = inner.channels.get_mut(&id) {
                            rt.sink_module = Some(idx);
                        }
                    }
                    let monitor = format!("{sink_name}.monitor");
                    Self::wire_channel_input(&rc, id, generation_id, &monitor);
                    Self::schedule_refresh(&rc);
                });
            }
        }
    }

    /// Route a channel's input either straight into the mix loopbacks or
    /// through its FX bridge (Carla rack and/or LV2 filter chain). `source`
    /// is the channel's real input: a capture source or `<sink>.monitor`.
    fn wire_channel_input(rc: &Rc<RefCell<Inner>>, id: u64, generation_id: u64, source: &str) {
        // The first lv2::catalog() call scans every installed bundle, far too
        // slow for the main loop. While the startup warm-up scan is still
        // running, park FX channels until it lands instead of blocking.
        let needs_catalog = {
            let inner = rc.borrow();
            let cfg = inner.config.borrow();
            cfg.channel(id).is_some_and(|c| !c.effects.is_empty())
        };
        if needs_catalog && lv2::scan_pending() {
            let weak = Rc::downgrade(rc);
            let source = source.to_owned();
            lv2::when_ready(move || {
                let Some(rc) = weak.upgrade() else {
                    return;
                };
                let stale = {
                    let inner = rc.borrow();
                    inner.shutting_down
                        || inner
                            .channels
                            .get(&id)
                            .is_none_or(|rt| rt.generation != generation_id)
                };
                if !stale {
                    Self::wire_channel_input(&rc, id, generation_id, &source);
                }
            });
            return;
        }
        let (conf, channel_cfg) = {
            let inner = rc.borrow();
            let cfg = inner.config.borrow();
            let Some(c) = cfg.channel(id) else {
                return;
            };
            // Only touch the catalog when there are effects: for everyone
            // else this must never wait on the warm-up scan.
            let catalog = if c.effects.is_empty() {
                None
            } else {
                lv2::catalog()
            };
            (fx::chain_conf(id, c, catalog.as_deref()), c.clone())
        };
        let Some(conf) = conf else {
            // No active effects: the classic direct wiring.
            {
                let mut inner = rc.borrow_mut();
                inner.fx.ensure_chain(id, None);
                inner.fx.kill_vst(id);
            }
            Self::create_channel_loopbacks(rc, id, generation_id, source);
            Self::set_meter_sources(rc, id, generation_id, source, source);
            return;
        };
        let use_vst = {
            let mut inner = rc.borrow_mut();
            let use_vst = inner.fx.ensure_vst_host(id, &channel_cfg);
            inner.fx.ensure_chain(id, Some(conf));
            if let Some(rt) = inner.channels.get_mut(&id) {
                if rt.generation != generation_id {
                    return;
                }
                rt.pending_wire = Some(PendingWire {
                    source: source.to_string(),
                    use_vst,
                });
                // Every chain starts with the conditioning stage.
                rt.cond_map = Some(channel_cfg.input_map);
            }
            use_vst
        };
        if use_vst {
            Self::create_vstin_sink(rc, id, generation_id);
        }
        // The bridge nodes appear asynchronously; check_pending_wires picks
        // the channel up on the next device refresh.
        Self::schedule_refresh(rc);
    }

    /// Null sink whose monitor feeds the Carla rack (via pw-link).
    fn create_vstin_sink(rc: &Rc<RefCell<Inner>>, id: u64, generation_id: u64) {
        let Some(mut intro) = Self::introspect(rc) else {
            return;
        };
        let sink_name = fx::vstin_sink_name(id);
        let args = format!(
            "sink_name={sink_name} sink_properties='device.description=\"Crossfade Ch {id} VST In (internal)\"'"
        );
        let weak = Rc::downgrade(rc);
        let _ = intro.load_module("module-null-sink", &args, move |idx| {
            let Some(rc) = weak.upgrade() else {
                return;
            };
            if idx == INVALID_INDEX {
                return;
            }
            let stale = {
                let inner = rc.borrow();
                inner
                    .channels
                    .get(&id)
                    .is_none_or(|rt| rt.generation != generation_id)
                    || inner.shutting_down
            };
            if stale {
                if let Some(mut intro) = Self::introspect(&rc) {
                    let _ = intro.unload_module(idx, |_| {});
                }
                return;
            }
            let mut inner = rc.borrow_mut();
            inner.owned_modules.insert(idx);
            if let Some(rt) = inner.channels.get_mut(&id) {
                rt.vstin_module = Some(idx);
            }
            drop(inner);
            Self::schedule_refresh(&rc);
        });
    }

    /// Wire every channel whose FX bridge nodes have appeared on the server
    /// (or whose chain has died, in which case it falls back to the direct
    /// path so the channel is never left silent).
    fn check_pending_wires(rc: &Rc<RefCell<Inner>>) {
        struct Ready {
            id: u64,
            generation: u64,
            source: String,
            use_vst: bool,
            direct: bool,
        }
        let ready: Vec<Ready> = {
            let inner = rc.borrow();
            if !inner.ready || inner.shutting_down {
                return;
            }
            let sink_set: HashSet<&str> =
                inner.sinks.iter().map(|(_, e)| e.name.as_str()).collect();
            let source_set: HashSet<&str> =
                inner.sources.iter().map(|s| s.name.as_str()).collect();
            let mut v = Vec::new();
            for (&id, rt) in &inner.channels {
                let Some(p) = &rt.pending_wire else {
                    continue;
                };
                if inner.fx.chain_failed(id) {
                    v.push(Ready {
                        id,
                        generation: rt.generation,
                        source: p.source.clone(),
                        use_vst: false,
                        direct: true,
                    });
                    continue;
                }
                if !sink_set.contains(fx::chain_sink_name(id).as_str())
                    || !source_set.contains(fx::chain_source_name(id).as_str())
                {
                    continue;
                }
                let use_vst = p.use_vst && inner.fx.vst_running(id);
                if use_vst && !sink_set.contains(fx::vstin_sink_name(id).as_str()) {
                    continue;
                }
                v.push(Ready {
                    id,
                    generation: rt.generation,
                    source: p.source.clone(),
                    use_vst,
                    direct: false,
                });
            }
            v
        };
        for r in ready {
            {
                let mut inner = rc.borrow_mut();
                let Some(rt) = inner.channels.get_mut(&r.id) else {
                    continue;
                };
                if rt.generation != r.generation {
                    continue;
                }
                rt.pending_wire = None;
                rt.vst_wired = r.use_vst;
            }
            if r.direct {
                if let Some(rt) = rc.borrow_mut().channels.get_mut(&r.id) {
                    rt.cond_map = None;
                }
                Self::create_channel_loopbacks(rc, r.id, r.generation, &r.source);
                Self::set_meter_sources(rc, r.id, r.generation, &r.source, &r.source);
                continue;
            }
            let bridge_in = if r.use_vst {
                fx::vstin_sink_name(r.id)
            } else {
                fx::chain_sink_name(r.id)
            };
            let post = fx::chain_source_name(r.id);
            Self::create_input_loopback(rc, r.id, r.generation, &r.source, &bridge_in);
            Self::create_channel_loopbacks(rc, r.id, r.generation, &post);
            Self::set_meter_sources(rc, r.id, r.generation, &r.source, &post);
            if r.use_vst {
                rc.borrow_mut().fx.start_vst_links(r.id);
            }
        }
    }

    /// Unity-gain loopback feeding the channel input into the FX bridge.
    fn create_input_loopback(
        rc: &Rc<RefCell<Inner>>,
        id: u64,
        generation_id: u64,
        source: &str,
        sink: &str,
    ) {
        let Some(mut intro) = Self::introspect(rc) else {
            return;
        };
        let tag = format!("Crossfade ch{id} fx-in");
        // On the way to every mix, hardware outputs included: it runs at
        // the monitoring latency.
        let latency = rc.borrow().config.borrow().linux_audio.monitoring_latency_ms();
        let args = loopback_args(source, sink, &tag, latency);
        // Registered right away (like a send) so a reload can find and
        // supersede a load still in flight.
        let request = Self::next_request(rc);
        if let Some(rt) = rc.borrow_mut().channels.get_mut(&id) {
            rt.input_loop = Loopback {
                target: sink.to_string(),
                source_target: source.to_string(),
                latency,
                request,
                ..Loopback::default()
            };
        }
        let weak = Rc::downgrade(rc);
        let _ = intro.load_module("module-loopback", &args, move |idx| {
            let Some(rc) = weak.upgrade() else {
                return;
            };
            if idx == INVALID_INDEX {
                return;
            }
            let stale = {
                let inner = rc.borrow();
                inner
                    .channels
                    .get(&id)
                    .is_none_or(|rt| {
                        rt.generation != generation_id || rt.input_loop.request != request
                    })
                    || inner.shutting_down
            };
            if stale {
                if let Some(mut intro) = Self::introspect(&rc) {
                    let _ = intro.unload_module(idx, |_| {});
                }
                return;
            }
            {
                let mut inner = rc.borrow_mut();
                inner.owned_modules.insert(idx);
                if let Some(rt) = inner.channels.get_mut(&id) {
                    rt.input_loop.module = Some(idx);
                }
            }
            Self::apply_new_loopback(&rc, LoopbackRef::Input(id), idx);
            Self::schedule_refresh(&rc);
        });
    }

    /// Wire a channel's sends into every mix bus that is up. Mixes whose bus
    /// is still loading add the send from `wired_source` once it lands.
    fn create_channel_loopbacks(rc: &Rc<RefCell<Inner>>, id: u64, generation_id: u64, source: &str) {
        let mixes: Vec<MixId> = {
            let mut inner = rc.borrow_mut();
            match inner.channels.get_mut(&id) {
                Some(rt) if rt.generation == generation_id => {
                    rt.wired_source = Some(source.to_string());
                }
                _ => return,
            }
            let cfg = inner.config.borrow();
            cfg.mixes
                .iter()
                .filter(|m| {
                    inner
                        .mixes
                        .get(&m.id)
                        .is_some_and(|rt| rt.bus_module.is_some())
                })
                .map(|m| m.id)
                .collect()
        };
        for mix in mixes {
            Self::create_send(rc, id, generation_id, source, mix);
        }
    }

    /// One channel's send into one mix bus.
    fn create_send(rc: &Rc<RefCell<Inner>>, id: u64, generation_id: u64, source: &str, mix: MixId) {
        let Some(mut intro) = Self::introspect(rc) else {
            return;
        };
        let sink = bus_sink_name(mix);
        let tag = format!("Crossfade ch{id} {}", mix_tag(mix));
        let latency = rc.borrow().config.borrow().send_latency_ms(id, mix);
        let args = loopback_args(source, &sink, &tag, latency);
        // Mark the load as in flight (a non-empty target with no module):
        // mix_bus_ready uses this to avoid double-creating a send whose
        // module callback has not landed yet. A send reloaded meanwhile
        // (new latency) replaces the entry and with it the request token.
        let request = Self::next_request(rc);
        let replaced = {
            let mut inner = rc.borrow_mut();
            let old = inner.channels.get_mut(&id).and_then(|rt| {
                rt.sends.insert(
                    mix,
                    Loopback {
                        target: sink.clone(),
                        source_target: source.to_string(),
                        latency,
                        request,
                        ..Loopback::default()
                    },
                )
            });
            let module = old.and_then(|l| l.module);
            if let Some(m) = module {
                inner.owned_modules.remove(&m);
            }
            module
        };
        if let Some(m) = replaced {
            let _ = intro.unload_module(m, |_| {});
        }
        let weak = Rc::downgrade(rc);
        let _ = intro.load_module("module-loopback", &args, move |idx| {
            let Some(rc) = weak.upgrade() else {
                return;
            };
            if idx == INVALID_INDEX {
                return;
            }
            let stale = {
                let inner = rc.borrow();
                inner
                    .channels
                    .get(&id)
                    .is_none_or(|rt| rt.generation != generation_id)
                    || inner.shutting_down
                    // The mix may have been removed (and its bus unloaded)
                    // while this load was in flight.
                    || !inner.mixes.contains_key(&mix)
                    // Or the send was reloaded with another latency.
                    || inner.channels.get(&id).and_then(|rt| rt.sends.get(&mix))
                        .is_none_or(|l| l.request != request)
            };
            if stale {
                Self::unload_stale(&rc, idx);
                return;
            }
            {
                let mut inner = rc.borrow_mut();
                inner.owned_modules.insert(idx);
                if let Some(l) = inner.channels.get_mut(&id).and_then(|rt| rt.sends.get_mut(&mix)) {
                    l.module = Some(idx);
                }
            }
            Self::apply_new_loopback(&rc, LoopbackRef::Send(id, mix), idx);
            Self::schedule_refresh(&rc);
        });
    }

    /// (Re)create a hardware-output mix's loopback from its bus to the
    /// configured sink, falling back to the default output while the
    /// configured one is absent.
    fn setup_mix_output_inner(rc: &Rc<RefCell<Inner>>, mix: MixId) {
        let (generation_id, old, target) = {
            let mut inner = rc.borrow_mut();
            if !inner.ready || inner.shutting_down {
                return;
            }
            // Not (or no longer) a hardware output.
            if !inner.config.borrow().mix(mix).is_some_and(MixConfig::is_output) {
                return;
            }
            // An explicit (re)route means the user wants to hear it now.
            inner.outputs_deferred = false;
            let target = Self::output_target(&inner, mix);
            let Some(rt) = inner.mixes.get_mut(&mix) else {
                return;
            };
            if rt.bus_module.is_none() {
                return;
            }
            rt.out_generation += 1;
            rt.out_pending = false;
            rt.hold_since = None;
            rt.out_since = Some(Instant::now());
            let old = rt.out.module.take();
            rt.out.sink_input = None;
            rt.out.source_output = None;
            let generation_id = rt.out_generation;
            if let Some(m) = old {
                inner.owned_modules.remove(&m);
            }
            (generation_id, old, target)
        };
        let Some(mut intro) = Self::introspect(rc) else {
            return;
        };
        if let Some(m) = old {
            let _ = intro.unload_module(m, |_| {});
        }
        let Some(target) = target else {
            return;
        };
        if let Some(rt) = rc.borrow_mut().mixes.get_mut(&mix) {
            rt.out_pending = true;
        }
        let tag = format!("Crossfade {}-out", mix_tag(mix));
        let latency = rc.borrow().config.borrow().linux_audio.monitoring_latency_ms();
        if let Some(rt) = rc.borrow_mut().mixes.get_mut(&mix) {
            rt.out_latency = latency;
        }
        let args = loopback_args(&bus_monitor(mix), &target, &tag, latency);
        let weak = Rc::downgrade(rc);
        let _ = intro.load_module("module-loopback", &args, move |idx| {
            let Some(rc) = weak.upgrade() else {
                return;
            };
            let stale = {
                let mut inner = rc.borrow_mut();
                let shutting_down = inner.shutting_down;
                match inner.mixes.get_mut(&mix) {
                    Some(rt) => {
                        rt.out_pending = false;
                        rt.out_generation != generation_id || shutting_down
                    }
                    None => true,
                }
            };
            if idx == INVALID_INDEX {
                return;
            }
            if stale {
                Self::unload_stale(&rc, idx);
                return;
            }
            {
                let mut inner = rc.borrow_mut();
                inner.owned_modules.insert(idx);
                if let Some(rt) = inner.mixes.get_mut(&mix) {
                    rt.out = Loopback {
                        module: Some(idx),
                        target: target.clone(),
                        source_target: bus_monitor(mix),
                        ..Loopback::default()
                    };
                }
            }
            Self::apply_new_loopback(&rc, LoopbackRef::Out(mix), idx);
            Self::schedule_refresh(&rc);
        });
    }

    fn apply_channel_mix_inner(rc: &Rc<RefCell<Inner>>, id: u64, mix: MixId) {
        let params = {
            let inner = rc.borrow();
            let cfg = inner.config.borrow();
            let Some((vol, mute)) = cfg.send_levels(id, mix) else {
                return;
            };
            let Some(rt) = inner.channels.get(&id) else {
                return;
            };
            rt.sends
                .get(&mix)
                .and_then(|l| l.sink_input.map(|si| (si, l.channels, vol, mute)))
        };
        let Some((si, chans, vol, mute)) = params else {
            return;
        };
        let Some(mut intro) = Self::introspect(rc) else {
            return;
        };
        let cv = volume_cv(chans, vol);
        let _ = intro.set_sink_input_volume(si, &cv, None);
        let _ = intro.set_sink_input_mute(si, mute, None);
    }

    fn apply_master_inner(rc: &Rc<RefCell<Inner>>, mix: MixId) {
        let output = rc
            .borrow()
            .config
            .borrow()
            .mix(mix)
            .map(MixConfig::is_output);
        match output {
            Some(true) => Self::apply_output_master(rc, mix),
            Some(false) => {
                let ids: Vec<u64> = rc.borrow().channels.keys().copied().collect();
                for id in ids {
                    Self::apply_channel_mix_inner(rc, id, mix);
                }
            }
            None => {}
        }
    }

    /// Master level of a hardware-output mix, on its device loopback.
    fn apply_output_master(rc: &Rc<RefCell<Inner>>, mix: MixId) {
        let params = {
            let inner = rc.borrow();
            let cfg = inner.config.borrow();
            let Some(m) = cfg.mix(mix) else {
                return;
            };
            inner
                .mixes
                .get(&mix)
                .and_then(|rt| rt.out.sink_input.map(|si| (si, rt.out.channels, m.volume, m.muted)))
        };
        let Some((si, chans, vol, mute)) = params else {
            return;
        };
        let Some(mut intro) = Self::introspect(rc) else {
            return;
        };
        let cv = volume_cv(chans, vol);
        let _ = intro.set_sink_input_volume(si, &cv, None);
        let _ = intro.set_sink_input_mute(si, mute, None);
    }

    /// Attach a low-rate peak-detect record stream (the pavucontrol trick) to
    /// `source` and forward its levels as events. The source's channel count
    /// is looked up first so stereo inputs are metered per channel — a mono
    /// peek stream would average the channels and under-read panned signals.
    fn create_peak(rc: &Rc<RefCell<Inner>>, target: LevelTarget, source: &str) {
        let Some(intro) = Self::introspect(rc) else {
            return;
        };
        let weak = Rc::downgrade(rc);
        let source_owned = source.to_string();
        intro.get_source_info_by_name(source, move |res| {
            if let ListResult::Item(info) = res {
                let channels = info.sample_spec.channels.clamp(1, 2);
                if let Some(rc) = weak.upgrade() {
                    Self::create_peak_stream(&rc, target, &source_owned, channels);
                }
            }
        });
    }

    fn create_peak_stream(
        rc: &Rc<RefCell<Inner>>,
        target: LevelTarget,
        source: &str,
        channels: u8,
    ) {
        let stream = {
            let mut inner = rc.borrow_mut();
            if !inner.ready || inner.shutting_down {
                return;
            }
            if let Some(old) = inner.peaks.remove(&target) {
                Self::drop_peak(&old);
            }
            let Some(ctx) = inner.context.as_mut() else {
                return;
            };
            let spec = Spec {
                format: Format::FLOAT32NE,
                channels,
                rate: 25,
            };
            // Unique media.name per meter plus restore opt-outs; otherwise
            // WirePlumber remembers one shared "Peak Detect" entry and moves
            // every meter onto the same source.
            let name = match target {
                LevelTarget::Channel(i) => format!("Crossfade meter ch{i}"),
                LevelTarget::Mix(mix) => format!("Crossfade meter {}", mix_tag(mix)),
            };
            let mut props = Proplist::new().expect("proplist");
            let _ = props.set_str("media.name", &name);
            let _ = props.set_str("state.restore-props", "false");
            let _ = props.set_str("state.restore-target", "false");
            // Like the loopbacks' capture side (CAPTURE_STAY_PUT): a meter
            // whose device vanished must read silence, not another mic.
            let _ = props.set_str("node.dont-fallback", "true");
            let _ = props.set_str("node.linger", "true");
            match Stream::new_with_proplist(ctx, &name, &spec, None, &mut props) {
                Some(s) => s,
                None => return,
            }
        };
        let stream = Rc::new(RefCell::new(stream));
        let weak_stream = Rc::downgrade(&stream);
        let weak_inner = Rc::downgrade(rc);
        stream
            .borrow_mut()
            .set_read_callback(Some(Box::new(move |_len| {
                let Some(s) = weak_stream.upgrade() else {
                    return;
                };
                let n = usize::from(channels);
                let mut peaks = [0.0f32; 2];
                let mut got_data = false;
                {
                    let mut st = s.borrow_mut();
                    loop {
                        match st.peek() {
                            Ok(PeekResult::Data(data)) => {
                                for frame in data.chunks_exact(4 * n) {
                                    for (i, chunk) in frame.as_chunks::<4>().0.iter().enumerate() {
                                        let v = f32::from_ne_bytes(*chunk).abs();
                                        if v > peaks[i] {
                                            peaks[i] = v;
                                        }
                                    }
                                }
                                got_data = true;
                                let _ = st.discard();
                            }
                            Ok(PeekResult::Hole(_)) => {
                                got_data = true;
                                let _ = st.discard();
                            }
                            Ok(PeekResult::Empty) | Err(_) => break,
                        }
                    }
                }
                if got_data
                    && let Some(rc) = weak_inner.upgrade() {
                        // Post-fader channel meters: scale by the send.
                        let gain = match target {
                            LevelTarget::Channel(id) => rc
                                .try_borrow()
                                .ok()
                                .and_then(|inner| {
                                    inner.config.try_borrow().ok().map(|c| c.meter_gain(id))
                                })
                                .unwrap_or(1.0),
                            LevelTarget::Mix(_) => 1.0,
                        };
                        let levels = peaks[..n]
                            .iter()
                            .map(|p| (f64::from(*p) * gain).clamp(0.0, 1.0))
                            .collect();
                        Self::emit(&rc, AudioEvent::Level(target, levels));
                    }
            })));
        let attr = BufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: 4 * u32::from(channels),
        };
        let ok = stream
            .borrow_mut()
            .connect_record(
                Some(source),
                Some(&attr),
                StreamFlagSet::PEAK_DETECT
                    | StreamFlagSet::ADJUST_LATENCY
                    | StreamFlagSet::DONT_INHIBIT_AUTO_SUSPEND,
            )
            .is_ok();
        if ok {
            rc.borrow_mut().peaks.insert(target, stream);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{device_stem, fallback_device, resolve_device, FallbackSink, BLUETOOTH_SETTLE};
    use std::time::{Duration, Instant};

    fn sink(name: &str, priority: i32, unplugged: bool) -> FallbackSink {
        FallbackSink {
            name: name.to_string(),
            priority,
            unplugged,
            bluetooth: name == "bluetooth",
            usable_since: None,
        }
    }

    #[test]
    fn fallback_device_prefers_plugged_in_then_bluetooth_then_priority() {
        let now = Instant::now();
        let mut sinks = vec![sink("hdmi", 696, false), sink("usb", 1109, true)];
        assert_eq!(fallback_device(&sinks, None, now), Some("hdmi"));
        sinks.push(sink("analog", 1009, false));
        assert_eq!(fallback_device(&sinks, None, now), Some("analog"));
        sinks.push(sink("bluetooth", 1000, false));
        assert_eq!(fallback_device(&sinks, None, now), Some("bluetooth"));
        // A device that says it's unplugged still beats silence.
        assert_eq!(fallback_device(&[sink("usb", 1109, true)], None, now), Some("usb"));
        assert_eq!(fallback_device(&[], None, now), None);
    }

    #[test]
    fn fallback_device_moves_only_to_a_better_device_connected_later() {
        let start = Instant::now();
        let later = start + Duration::from_secs(10);
        let on_hdmi = Some(("hdmi", start));
        let mut sinks = vec![sink("hdmi", 696, false), sink("usb", 1109, false)];
        assert_eq!(fallback_device(&sinks, on_hdmi, later), Some("hdmi"));
        sinks[1].usable_since = Some(start + Duration::from_secs(1));
        assert_eq!(fallback_device(&sinks, on_hdmi, later), Some("usb"));
        // Bluetooth wins even if it was connected first, but is kept itself.
        sinks[1].usable_since = None;
        sinks.push(sink("bluetooth", 600, false));
        assert_eq!(fallback_device(&sinks, on_hdmi, later), Some("bluetooth"));
        let on_bluetooth = Some(("bluetooth", start));
        assert_eq!(fallback_device(&sinks, on_bluetooth, later), Some("bluetooth"));
        sinks.pop();
        // Gone or unplugged: nothing to keep.
        sinks[0].unplugged = true;
        assert_eq!(fallback_device(&sinks, on_hdmi, later), Some("usb"));
        assert_eq!(fallback_device(&sinks, Some(("gone", start)), later), Some("usb"));
    }

    #[test]
    fn bluetooth_settles_before_it_is_used() {
        let now = Instant::now();
        let usb = || sink("usb", 1109, false);
        let on_usb = Some(("usb", now));
        let mut headset = sink("bluetooth", 1010, false);
        headset.track(&[usb()], now);
        let listed = [usb(), headset];
        assert_eq!(fallback_device(&listed, on_usb, now), Some("usb"));
        // The next listing doesn't start the wait over.
        let mut headset = sink("bluetooth", 1010, false);
        headset.track(&listed, now + Duration::from_secs(2));
        let listed = [usb(), headset];
        let settled = now + BLUETOOTH_SETTLE;
        assert_eq!(fallback_device(&listed, on_usb, settled), Some("bluetooth"));
    }

    #[test]
    fn resolve_device_accepts_wireplumbers_dedup_suffix() {
        let out = "alsa_output.usb-Elgato_Systems_Elgato_Wave_XLR_DS30M2A03783-00.analog-stereo";
        let dup = "alsa_output.usb-Elgato_Systems_Elgato_Wave_XLR_DS30M2A03783-00.analog-stereo.2";
        assert_eq!(resolve_device(out, [dup]), Some(dup));
        // The exact name wins over a suffixed one, whatever the order.
        assert_eq!(resolve_device(out, [dup, out]), Some(out));
        // Only a pure numeric suffix counts.
        assert_eq!(resolve_device(out, [format!("{out}-x").as_str()]), None);
        assert_eq!(resolve_device(out, [format!("{out}.").as_str()]), None);
        assert_eq!(resolve_device(out, [format!("{out}.monitor").as_str()]), None);
        assert_eq!(resolve_device(out, ["Crossfade_Monitor"]), None);
    }

    #[test]
    fn device_stem_pairs_a_cards_sinks_and_sources() {
        let out = "alsa_output.usb-Elgato_Systems_Elgato_Wave_XLR_DS30M2A03783-00.analog-stereo";
        let mic = "alsa_input.usb-Elgato_Systems_Elgato_Wave_XLR_DS30M2A03783-00.mono-fallback";
        assert_eq!(device_stem(out), Some("usb-Elgato_Systems_Elgato_Wave_XLR_DS30M2A03783-00"));
        assert_eq!(device_stem(out), device_stem(mic));
        // Dots inside the card part (PCI addresses) stay with the stem.
        assert_eq!(
            device_stem("alsa_input.pci-0000_0b_00.4.analog-stereo"),
            Some("pci-0000_0b_00.4")
        );
        assert_ne!(
            device_stem("alsa_output.pci-0000_0b_00.4.iec958-stereo"),
            device_stem(mic)
        );
        // A re-enumerated sink keeps pairing with its card's source.
        assert_eq!(device_stem(&format!("{out}.2")), device_stem(mic));
        assert_eq!(device_stem("Crossfade_Monitor"), None);
        assert_eq!(device_stem("bluez_output.AA_BB.1"), None);
    }
}
