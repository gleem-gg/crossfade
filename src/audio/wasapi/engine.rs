//! The real-time mixing engine: one thread that pulls every channel's input
//! from WASAPI, mixes one bus per configured mix and delivers each — to a
//! hardware output (the Monitor mix, and any other hardware-output mix) or
//! to one of the Crossfade driver's virtual microphones (the Stream mix and
//! any other microphone mix).
//!
//! The mix clock is the performance counter, which is also what the virtual
//! driver's endpoints run on, so the microphones never drift against the
//! mix. Hardware devices run on their own crystals; each one is decoupled by
//! an elastic FIFO that drops or repeats a single frame now and then to
//! track the drift (~1 frame per second at typical crystal tolerances —
//! inaudible, unlike periodic buffer resets).
//!
//! The main thread talks to the engine through `Command`s and receives
//! `EngineEvent`s (meter levels, warnings) through a channel it polls.

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient,
    IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
use windows::core::{HSTRING, PCWSTR, w};

use super::driver::{DriverRole, MicFeed};
use super::fxhost::{self, FxLink};
use crate::audio::{LevelTarget, MixId};

pub const RATE: u32 = 48_000;
const TICK: Duration = Duration::from_millis(5);
/// WASAPI buffer requested for every stream (100 ns units: 100 ms).
const BUFFER_HNS: i64 = 1_000_000;
/// Capture FIFO slack aimed for, in frames (5 ms): headroom for scheduling
/// jitter beyond the 10 ms packet cadence of shared-mode capture.
const INPUT_TARGET: usize = 240;
/// Frames kept queued in an output device's own buffer (20 ms).
const OUTPUT_PADDING: u32 = 960;
/// Output FIFO slack aimed for (5 ms).
const OUTPUT_TARGET: usize = 240;
/// Never produce more than this per tick, even after a stall (100 ms).
const MAX_BLOCK: usize = 4800;
/// How long one tick waits for the channels' plugin hosts, all together.
const FX_DEADLINE: Duration = Duration::from_millis(3);
/// Consecutive blocks a plugin host may miss before it is given up on
/// (about a second).
const FX_STALL_BLOCKS: u32 = 200;
const LEVEL_INTERVAL: Duration = Duration::from_millis(50);
const RETRY_INTERVAL: Duration = Duration::from_secs(2);

pub type Frame = [f32; 2];

/// Where a channel's audio comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputSpec {
    /// A capture endpoint (microphone, line in).
    Capture(String),
    /// Loopback recording of a render endpoint — a hardware output's
    /// "monitor", or one of the driver's Crossfade Channel endpoints.
    Loopback(String),
}

/// Where a mix bus goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MixOut {
    /// A hardware render endpoint (`None` = nowhere right now, e.g. the
    /// configured device is unplugged and there is no usable default).
    Output(Option<String>),
    /// One of the driver's virtual microphones (0-based mic slot).
    Mic(u8),
}

/// Per-channel input conditioning and lip-sync delay, applied to the
/// channel's input before it is sent into the mixes.
#[derive(Clone, Debug, PartialEq)]
pub struct Processing {
    /// Feed both sides from one input side: 0 = left, 1 = right.
    pub mono_from: Option<usize>,
    /// Linear gain per side: input gain, balance and polarity.
    pub gains: [f32; 2],
    /// Lip-sync delay in frames, for the mixes listed in `delayed`.
    pub delay: usize,
    pub delayed: Vec<MixId>,
    /// Meter the raw input instead of the conditioned signal.
    pub meter_input: bool,
}

impl Default for Processing {
    fn default() -> Self {
        Self {
            mono_from: None,
            gains: [1.0; 2],
            delay: 0,
            delayed: Vec::new(),
            meter_input: false,
        }
    }
}

impl Processing {
    /// Condition one block in place.
    fn apply(&self, block: &mut [Frame]) {
        if self.mono_from.is_none() && self.gains == [1.0; 2] {
            return;
        }
        for f in block {
            if let Some(side) = self.mono_from {
                *f = [f[side]; 2];
            }
            f[0] *= self.gains[0];
            f[1] *= self.gains[1];
        }
    }
}

/// Fold a block into a channel's peak meter.
fn meter(peak: &mut [f32; 2], block: &[Frame]) {
    for f in block {
        peak[0] = peak[0].max(f[0].abs());
        peak[1] = peak[1].max(f[1].abs());
    }
}

/// Delay `block` through `line`, which holds exactly `delay` frames
/// between calls (a changed delay drops or pads the oldest audio).
fn delay_block(line: &mut VecDeque<Frame>, delay: usize, block: &[Frame], out: &mut Vec<Frame>) {
    while line.len() > delay {
        line.pop_front();
    }
    while line.len() < delay {
        line.push_front([0.0; 2]);
    }
    line.extend(block.iter().copied());
    out.clear();
    out.extend(line.drain(..block.len()));
}

pub enum Command {
    SetInput { id: u64, input: Option<InputSpec> },
    SetProcessing { id: u64, processing: Processing },
    /// Linear send gains into each mix; mixes not listed get silence.
    SetGains { id: u64, gains: Vec<(MixId, f32)> },
    Remove(u64),
    /// Every mix and where it goes. Buses not listed are dropped; buses
    /// whose destination did not change keep their streams.
    SetMixes(Vec<(MixId, MixOut)>),
    /// Master gain of a hardware-output mix (microphone mixes have their
    /// master folded into the send gains).
    SetMasterGain { mix: MixId, gain: f32 },
    /// Route a channel through its plugin host (`None` = play it dry).
    SetFx { id: u64, fx: Option<FxLink> },
    Shutdown,
}

pub enum EngineEvent {
    Levels(Vec<(LevelTarget, Vec<f64>)>),
    Warning(String),
    /// A channel's plugin host stopped answering; the channel plays dry.
    FxStalled(u64),
}

pub struct Engine {
    tx: Sender<Command>,
    rx: Receiver<EngineEvent>,
    thread: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn start() -> Self {
        let (tx, cmd_rx) = mpsc::channel();
        let (ev_tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("crossfade-engine".into())
            .spawn(move || run(cmd_rx, ev_tx))
            .expect("spawn audio engine thread");
        Self {
            tx,
            rx,
            thread: Some(thread),
        }
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.tx.send(cmd);
    }

    pub fn events(&self) -> Vec<EngineEvent> {
        self.rx.try_iter().collect()
    }

    /// Stop the engine and wait for its streams to be released.
    pub fn stop(&mut self) {
        let _ = self.tx.send(Command::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---- Elastic FIFO ---------------------------------------------------------------

/// A FIFO between two clocks. The reader asks for exactly what it needs.
///
/// WASAPI moves audio in bursts (one device period, usually 10 ms), so the
/// fill level saw-tooths and its average says little. What matters is the
/// *slack*: the lowest fill seen after a read over a window. Slack that
/// keeps growing means the writer is faster (drop a frame), slack that
/// shrinks towards zero means the reader is faster (repeat a frame). One
/// correction per window tracks crystal drift (tens of ppm, ~1 frame/s).
struct Elastic {
    buf: VecDeque<Frame>,
    /// Slack aimed for, in frames.
    target: usize,
    /// Waiting for `target` frames before the first (or post-underrun) read.
    primed: bool,
    window_min: usize,
    window_pulls: u32,
}

/// Reads per drift decision (~0.5 s at the engine tick).
const WINDOW_PULLS: u32 = 100;

impl Elastic {
    fn new(target: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(target * 8),
            target,
            primed: false,
            window_min: usize::MAX,
            window_pulls: 0,
        }
    }

    fn clear(&mut self) {
        self.buf.clear();
        self.primed = false;
        self.window_min = usize::MAX;
        self.window_pulls = 0;
    }

    fn push(&mut self, frames: impl IntoIterator<Item = Frame>) {
        self.buf.extend(frames);
        // A reader that stopped (device gone, consumer stalled) must not
        // let the queue grow without bound.
        if self.buf.len() > MAX_BLOCK * 2 {
            let excess = self.buf.len() - self.target;
            self.buf.drain(..excess);
        }
    }

    /// Fill `out` with exactly `n` frames.
    fn pull(&mut self, n: usize, out: &mut Vec<Frame>) {
        out.clear();
        if !self.primed {
            if self.buf.len() >= self.target + n {
                self.primed = true;
                self.window_min = usize::MAX;
                self.window_pulls = 0;
            } else {
                out.resize(n, [0.0; 2]);
                return;
            }
        }
        let avail = n.min(self.buf.len());
        out.extend(self.buf.drain(..avail));
        if out.len() < n {
            // Underrun: pad with silence and re-prime.
            out.resize(n, [0.0; 2]);
            self.primed = false;
            return;
        }
        self.window_min = self.window_min.min(self.buf.len());
        self.window_pulls += 1;
        if self.window_pulls < WINDOW_PULLS {
            return;
        }
        let slack = self.window_min;
        self.window_min = usize::MAX;
        self.window_pulls = 0;
        if slack > self.target * 6 {
            // Far off (startup burst, a stall that queued up audio): cut
            // back in one go rather than over minutes.
            self.buf.drain(..slack - self.target);
        } else if slack > self.target * 2 {
            // Writer is fast: skip one frame.
            self.buf.pop_front();
        } else if slack < self.target / 2
            && let Some(&last) = out.last()
        {
            // Reader is fast: repeat one frame.
            self.buf.push_front(last);
        }
    }
}

// ---- WASAPI streams ---------------------------------------------------------------

fn float_format(channels: u16, mask: u32) -> WAVEFORMATEXTENSIBLE {
    let block = channels * 4;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: channels,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * u32::from(block),
            nBlockAlign: block,
            wBitsPerSample: 32,
            cbSize: (std::mem::size_of::<WAVEFORMATEXTENSIBLE>()
                - std::mem::size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: mask,
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

/// Activate and initialize a shared-mode client on an endpoint in our
/// float/48 kHz format, keeping the device's channel layout (the engine
/// up/down-mixes to stereo itself, so mono mics stay centered).
unsafe fn open_client(
    enumerator: &IMMDeviceEnumerator,
    id: &str,
    loopback: bool,
) -> windows::core::Result<(IAudioClient, usize)> {
    // SAFETY: the caller's thread is COM-initialized; the mix format
    // pointer is freed after its fields are copied.
    unsafe {
        let wide = HSTRING::from(id);
        let device = enumerator.GetDevice(PCWSTR(wide.as_ptr()))?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let mix = client.GetMixFormat()?;
        let channels = (*mix).nChannels.max(1);
        let mask = if (*mix).wFormatTag == WAVE_FORMAT_EXTENSIBLE as u16 {
            (*(mix as *const WAVEFORMATEXTENSIBLE)).dwChannelMask
        } else {
            0
        };
        CoTaskMemFree(Some(mix as *const _));
        let format = float_format(channels, mask);
        let mut flags =
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if loopback {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            BUFFER_HNS,
            0,
            &format.Format,
            None,
        )?;
        Ok((client, channels as usize))
    }
}

struct CaptureStream {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    channels: usize,
}

impl CaptureStream {
    fn open(enumerator: &IMMDeviceEnumerator, spec: &InputSpec) -> windows::core::Result<Self> {
        let (id, loopback) = match spec {
            InputSpec::Capture(id) => (id, false),
            InputSpec::Loopback(id) => (id, true),
        };
        // SAFETY: engine thread is COM-initialized.
        unsafe {
            let (client, channels) = open_client(enumerator, id, loopback)?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self {
                client,
                capture,
                channels,
            })
        }
    }

    /// Move every pending packet into the FIFO as stereo frames.
    fn drain(&self, fifo: &mut Elastic) -> windows::core::Result<()> {
        // SAFETY: buffers are only touched between GetBuffer/ReleaseBuffer.
        unsafe {
            loop {
                if self.capture.GetNextPacketSize()? == 0 {
                    return Ok(());
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let n = frames as usize;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    fifo.push(std::iter::repeat_n([0.0; 2], n));
                } else {
                    let samples = std::slice::from_raw_parts(data as *const f32, n * self.channels);
                    fifo.push(samples.chunks_exact(self.channels).map(to_stereo));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
    }
}

impl Drop for CaptureStream {
    fn drop(&mut self) {
        // SAFETY: stopping a started client.
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

fn to_stereo(frame: &[f32]) -> Frame {
    match frame.len() {
        1 => [frame[0], frame[0]],
        _ => [frame[0], frame[1]],
    }
}

struct RenderStream {
    client: IAudioClient,
    render: IAudioRenderClient,
    channels: usize,
    buffer_frames: u32,
}

impl RenderStream {
    fn open(enumerator: &IMMDeviceEnumerator, id: &str) -> windows::core::Result<Self> {
        // SAFETY: engine thread is COM-initialized.
        unsafe {
            let (client, channels) = open_client(enumerator, id, false)?;
            let render: IAudioRenderClient = client.GetService()?;
            let buffer_frames = client.GetBufferSize()?;
            client.Start()?;
            Ok(Self {
                client,
                render,
                channels,
                buffer_frames,
            })
        }
    }

    /// How many frames the device wants to stay `OUTPUT_PADDING` ahead.
    fn wanted(&self) -> windows::core::Result<usize> {
        // SAFETY: plain getter.
        let padding = unsafe { self.client.GetCurrentPadding()? };
        let space = self.buffer_frames.saturating_sub(padding);
        Ok(OUTPUT_PADDING.saturating_sub(padding).min(space) as usize)
    }

    fn write(&self, frames: &[Frame]) -> windows::core::Result<()> {
        if frames.is_empty() {
            return Ok(());
        }
        let n = frames.len();
        // SAFETY: we write exactly `n * channels` samples into the buffer
        // WASAPI handed out, then release it.
        unsafe {
            let data = self.render.GetBuffer(n as u32)?;
            let out = std::slice::from_raw_parts_mut(data as *mut f32, n * self.channels);
            for (dst, src) in out.chunks_exact_mut(self.channels).zip(frames) {
                match self.channels {
                    1 => dst[0] = (src[0] + src[1]) * 0.5,
                    _ => {
                        dst[0] = src[0];
                        dst[1] = src[1];
                        dst[2..].fill(0.0);
                    }
                }
            }
            self.render.ReleaseBuffer(n as u32, 0)?;
        }
        Ok(())
    }
}

impl Drop for RenderStream {
    fn drop(&mut self) {
        // SAFETY: stopping a started client.
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

// ---- Engine state -------------------------------------------------------------------

struct Input {
    spec: Option<InputSpec>,
    stream: Option<CaptureStream>,
    retry_at: Instant,
    /// Last error reported for this input, so retries stay quiet.
    failed: bool,
    fifo: Elastic,
    /// Current and requested send gain per mix; ramped per block (no
    /// zipper noise).
    sends: HashMap<MixId, SendGain>,
    peak: [f32; 2],
    processing: Processing,
    delay_line: VecDeque<Frame>,
    /// This tick's audio: the input, then the plugins' output, then
    /// conditioned.
    block: Vec<Frame>,
    fx: Option<FxLink>,
    /// The current block went to the plugin host.
    fx_submitted: bool,
    /// Consecutive blocks the host missed.
    fx_misses: u32,
}

#[derive(Clone, Copy, Default)]
struct SendGain {
    gain: f32,
    target: f32,
}

impl Input {
    fn new() -> Self {
        Self {
            spec: None,
            stream: None,
            retry_at: Instant::now(),
            failed: false,
            fifo: Elastic::new(INPUT_TARGET),
            sends: HashMap::new(),
            peak: [0.0; 2],
            processing: Processing::default(),
            delay_line: VecDeque::new(),
            block: Vec::with_capacity(MAX_BLOCK),
            fx: None,
            fx_submitted: false,
            fx_misses: 0,
        }
    }
}

/// A bus delivered to a hardware output.
struct Output {
    device: Option<String>,
    stream: Option<RenderStream>,
    retry_at: Instant,
    failed: bool,
    fifo: Elastic,
}

impl Output {
    fn new(device: Option<String>) -> Self {
        Self {
            device,
            stream: None,
            retry_at: Instant::now(),
            failed: false,
            fifo: Elastic::new(OUTPUT_TARGET),
        }
    }
}

enum BusOut {
    Output(Output),
    Mic(Mic),
}

impl BusOut {
    fn new(out: &MixOut) -> Self {
        match out {
            MixOut::Output(device) => BusOut::Output(Output::new(device.clone())),
            MixOut::Mic(slot) => BusOut::Mic(Mic::new(DriverRole::Mic(*slot))),
        }
    }

    fn matches(&self, out: &MixOut) -> bool {
        match (self, out) {
            (BusOut::Output(o), MixOut::Output(device)) => o.device == *device,
            (BusOut::Mic(m), MixOut::Mic(slot)) => m.role == DriverRole::Mic(*slot),
            _ => false,
        }
    }
}

/// One mix: its sum for the current block, destination and master gain.
struct Bus {
    id: MixId,
    out: BusOut,
    buf: Vec<Frame>,
    gain: f32,
    gain_target: f32,
    peak: [f32; 2],
}

struct Mic {
    role: DriverRole,
    feed: Option<MicFeed>,
    retry_at: Instant,
}

impl Mic {
    fn new(role: DriverRole) -> Self {
        Self {
            role,
            feed: None,
            retry_at: Instant::now(),
        }
    }

    fn push(&mut self, frames: &[Frame], now: Instant) {
        if self.feed.is_none() && now >= self.retry_at {
            self.feed = MicFeed::open(self.role);
            self.retry_at = now + RETRY_INTERVAL;
        }
        if let Some(feed) = &mut self.feed
            && !feed.push(frames.as_flattened())
        {
            self.feed = None;
        }
    }
}

struct State {
    enumerator: IMMDeviceEnumerator,
    events: Sender<EngineEvent>,
    inputs: HashMap<u64, Input>,
    buses: Vec<Bus>,
    /// Bounds the wait for plugin hosts precisely (see `FxLink::collect`).
    fx_timer: Option<HANDLE>,
}

impl State {
    fn warn(&self, msg: String) {
        let _ = self.events.send(EngineEvent::Warning(msg));
    }

    fn apply(&mut self, cmd: Command) {
        match cmd {
            Command::SetInput { id, input } => {
                let entry = self.inputs.entry(id).or_insert_with(Input::new);
                if entry.spec != input {
                    entry.spec = input;
                    entry.stream = None;
                    entry.failed = false;
                    entry.retry_at = Instant::now();
                    entry.fifo.clear();
                }
            }
            Command::SetGains { id, gains } => {
                let input = self.inputs.entry(id).or_insert_with(Input::new);
                for send in input.sends.values_mut() {
                    send.target = 0.0;
                }
                for (mix, gain) in gains {
                    input.sends.entry(mix).or_default().target = gain;
                }
            }
            Command::SetProcessing { id, processing } => {
                let input = self.inputs.entry(id).or_insert_with(Input::new);
                if processing.delay == 0 {
                    input.delay_line = VecDeque::new();
                }
                input.processing = processing;
            }
            Command::Remove(id) => {
                self.inputs.remove(&id);
            }
            Command::SetMixes(mixes) => {
                let mut old: Vec<Bus> = std::mem::take(&mut self.buses);
                for (id, out) in mixes {
                    let bus = match old.iter().position(|b| b.id == id) {
                        Some(i) => {
                            let mut bus = old.swap_remove(i);
                            if !bus.out.matches(&out) {
                                bus.out = BusOut::new(&out);
                            }
                            bus
                        }
                        None => Bus {
                            id,
                            out: BusOut::new(&out),
                            buf: Vec::new(),
                            gain: 0.0,
                            gain_target: 1.0,
                            peak: [0.0; 2],
                        },
                    };
                    self.buses.push(bus);
                }
                // Sends are kept even for mixes without a bus: a microphone
                // mix that only gets its bus later (a driver with more
                // microphones appeared) must play at the levels already
                // sent. Sends into removed mixes go silent with the next
                // SetGains, which no longer lists them.
            }
            Command::SetMasterGain { mix, gain } => {
                if let Some(bus) = self.buses.iter_mut().find(|b| b.id == mix) {
                    bus.gain_target = gain;
                }
            }
            Command::SetFx { id, fx } => {
                let input = self.inputs.entry(id).or_insert_with(Input::new);
                input.fx = fx;
                input.fx_submitted = false;
                input.fx_misses = 0;
            }
            Command::Shutdown => {}
        }
    }

    /// (Re)open streams that are configured but not running.
    fn reconnect(&mut self, now: Instant) {
        let mut warnings = Vec::new();
        for input in self.inputs.values_mut() {
            let Some(spec) = &input.spec else {
                continue;
            };
            if input.stream.is_some() || now < input.retry_at {
                continue;
            }
            input.retry_at = now + RETRY_INTERVAL;
            match CaptureStream::open(&self.enumerator, spec) {
                Ok(s) => {
                    input.stream = Some(s);
                    input.failed = false;
                    input.fifo.clear();
                }
                Err(e) => {
                    if !input.failed {
                        warnings.push(format!("could not open input {spec:?}: {e}"));
                    }
                    input.failed = true;
                }
            }
        }
        for bus in &mut self.buses {
            let BusOut::Output(m) = &mut bus.out else {
                continue;
            };
            let Some(device) = &m.device else {
                continue;
            };
            if m.stream.is_some() || now < m.retry_at {
                continue;
            }
            m.retry_at = now + RETRY_INTERVAL;
            match RenderStream::open(&self.enumerator, device) {
                Ok(s) => {
                    m.stream = Some(s);
                    m.failed = false;
                    m.fifo.clear();
                }
                Err(e) => {
                    if !m.failed {
                        warnings.push(format!("could not open output {device}: {e}"));
                    }
                    m.failed = true;
                }
            }
        }
        for w in warnings {
            self.warn(w);
        }
    }

    /// Produce `n` frames of every bus and deliver them.
    fn process(&mut self, n: usize, now: Instant, scratch: &mut Scratch) {
        for bus in &mut self.buses {
            bus.buf.clear();
            bus.buf.resize(n, [0.0; 2]);
        }
        // Every input's block first, handed to its plugin host right away so
        // the hosts all work in parallel...
        for input in self.inputs.values_mut() {
            if let Some(stream) = &input.stream
                && stream.drain(&mut input.fifo).is_err()
            {
                // Device unplugged or invalidated: reopen later.
                input.stream = None;
                input.fifo.clear();
                input.retry_at = now + RETRY_INTERVAL;
            }
            input.fifo.pull(n, &mut input.block);
            // The raw input meter reads the block before the plugins.
            if input.processing.meter_input {
                meter(&mut input.peak, &input.block);
            }
            input.fx_submitted = input.fx.as_mut().is_some_and(|fx| fx.submit(&input.block));
        }
        // ...then their results, all against one deadline.
        let deadline = Instant::now() + FX_DEADLINE;
        let mut stalled = Vec::new();
        for (id, input) in &mut self.inputs {
            let Some(fx) = input.fx.as_mut() else {
                continue;
            };
            let ok =
                input.fx_submitted && fx.collect(&mut input.block, self.fx_timer, deadline);
            if ok {
                input.fx_misses = 0;
                continue;
            }
            // Late (or gone): this block is lost. Silence, not the dry
            // signal: a noise gate or suppressor that briefly lets
            // everything through is worse than a dropout.
            input.block.fill([0.0; 2]);
            input.fx_misses += 1;
            if input.fx_misses >= FX_STALL_BLOCKS {
                input.fx = None;
                input.fx_misses = 0;
                stalled.push(*id);
            }
        }
        for id in stalled {
            let _ = self.events.send(EngineEvent::FxStalled(id));
        }

        // Conditioning comes after the plugins, as on Linux, where the
        // VST rack feeds the filter chain that starts with it.
        for input in self.inputs.values_mut() {
            input.processing.apply(&mut input.block);
            if !input.processing.meter_input {
                meter(&mut input.peak, &input.block);
            }
            if input.processing.delay > 0 {
                delay_block(&mut input.delay_line, input.processing.delay, &input.block, &mut scratch.delayed);
            }
            for bus in &mut self.buses {
                let Some(send) = input.sends.get_mut(&bus.id) else {
                    continue;
                };
                let block = if input.processing.delay > 0 && input.processing.delayed.contains(&bus.id) {
                    &scratch.delayed
                } else {
                    &input.block
                };
                let (from, to) = (send.gain, send.target);
                send.gain = to;
                if from == 0.0 && to == 0.0 {
                    continue;
                }
                let step = (to - from) / n as f32;
                for (i, (dst, src)) in bus.buf.iter_mut().zip(block).enumerate() {
                    let g = from + step * i as f32;
                    dst[0] += src[0] * g;
                    dst[1] += src[1] * g;
                }
            }
        }

        for bus in &mut self.buses {
            for f in &bus.buf {
                bus.peak[0] = bus.peak[0].max(f[0].abs());
                bus.peak[1] = bus.peak[1].max(f[1].abs());
            }
            match &mut bus.out {
                // Hardware output: master gain, then out through the
                // device's FIFO.
                BusOut::Output(m) => {
                    let (from, to) = (bus.gain, bus.gain_target);
                    bus.gain = to;
                    if m.stream.is_none() {
                        continue;
                    }
                    let step = (to - from) / n as f32;
                    m.fifo.push(bus.buf.iter().enumerate().map(|(i, f)| {
                        let g = from + step * i as f32;
                        [f[0] * g, f[1] * g]
                    }));
                    let result = m.stream.as_ref().map(|s| -> windows::core::Result<()> {
                        let want = s.wanted()?;
                        if want > 0 {
                            m.fifo.pull(want, &mut scratch.block);
                            s.write(&scratch.block)?;
                        }
                        Ok(())
                    });
                    if let Some(Err(_)) = result {
                        m.stream = None;
                        m.retry_at = now + RETRY_INTERVAL;
                    }
                }
                BusOut::Mic(mic) => mic.push(&bus.buf, now),
            }
        }
    }

    fn report_levels(&mut self) {
        let mut levels = Vec::with_capacity(self.inputs.len() + self.buses.len());
        for (id, input) in &mut self.inputs {
            let mono = input.stream.as_ref().is_some_and(|s| s.channels == 1);
            let v = if mono {
                vec![f64::from(input.peak[0])]
            } else {
                vec![f64::from(input.peak[0]), f64::from(input.peak[1])]
            };
            levels.push((LevelTarget::Channel(*id), v));
            input.peak = [0.0; 2];
        }
        for bus in &mut self.buses {
            let p = bus.peak;
            levels.push((LevelTarget::Mix(bus.id), vec![f64::from(p[0]), f64::from(p[1])]));
            bus.peak = [0.0; 2];
        }
        let _ = self.events.send(EngineEvent::Levels(levels));
    }
}

#[derive(Default)]
struct Scratch {
    block: Vec<Frame>,
    /// The current input's block through its lip-sync delay.
    delayed: Vec<Frame>,
}

fn run(commands: Receiver<Command>, events: Sender<EngineEvent>) {
    // SAFETY: per-thread COM and MMCSS registration.
    let enumerator: IMMDeviceEnumerator = unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let mut task = 0u32;
        let _ = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task);
        match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
            Ok(e) => e,
            Err(e) => {
                let _ = events.send(EngineEvent::Warning(format!(
                    "audio engine could not start: {e}"
                )));
                CoUninitialize();
                return;
            }
        }
    };
    let mut state = State {
        enumerator,
        events,
        inputs: HashMap::new(),
        buses: Vec::new(),
        fx_timer: fxhost::deadline_timer(),
    };
    let mut scratch = Scratch::default();
    let start = Instant::now();
    let mut produced: u64 = 0;
    let mut last_levels = start;

    'outer: loop {
        loop {
            match commands.try_recv() {
                Ok(Command::Shutdown) | Err(TryRecvError::Disconnected) => break 'outer,
                Ok(cmd) => state.apply(cmd),
                Err(TryRecvError::Empty) => break,
            }
        }
        let now = Instant::now();
        state.reconnect(now);

        let due = (now - start).as_nanos() as u64 * u64::from(RATE) / 1_000_000_000;
        let mut n = due.saturating_sub(produced) as usize;
        if n > MAX_BLOCK {
            // We were descheduled for a long time; skip ahead instead of
            // bursting stale audio.
            produced = due - MAX_BLOCK as u64;
            n = MAX_BLOCK;
        }
        if n > 0 {
            state.process(n, now, &mut scratch);
            produced += n as u64;
        }

        if now - last_levels >= LEVEL_INTERVAL {
            last_levels = now;
            state.report_levels();
        }
        std::thread::sleep(TICK);
    }

    let timer = state.fx_timer.take();
    drop(state);
    if let Some(timer) = timer {
        // SAFETY: created by `deadline_timer`, no longer used.
        unsafe {
            let _ = CloseHandle(timer);
        }
    }
    // SAFETY: balanced with the CoInitializeEx above.
    unsafe { CoUninitialize() };
}
