//! Elgato Wave XLR settings. The device's own switches (Linux) are in
//! `wave_xlr_controls`; here, the microphone gain and headphone output
//! volume stored here are re-applied every time Crossfade starts, working
//! around a firmware bug where the device occasionally forgets its levels.
//!
//! The sliders are linear in dB, like the device's dial and its LED ring;
//! volumes in percent are a cubic taper (dB = 60·log10(percent/100)). The
//! ring has 25 segments over the range of what the dial controls (see
//! wave-xlr.md). It shows only that, so where the dial's mode can be read,
//! only that row says how many are lit.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use adw::prelude::*;

use crate::audio::AudioManager;
use crate::config::Config;

pub struct XlrDeps {
    pub config: Rc<RefCell<Config>>,
    pub manager: AudioManager,
    /// Called after a volume change was written into the config.
    pub on_changed: Rc<dyn Fn()>,
}

#[derive(Clone, Copy)]
enum LedCurve {
    /// Mic input: 3 dB per segment, 75 dB in all.
    Source,
    /// Output: 2.4 dB per segment, 60 dB in all.
    Sink,
}

fn percent_to_db(percent: f64) -> f64 {
    60.0 * (percent / 100.0).log10()
}

fn db_to_percent(db: f64) -> f64 {
    100.0 * 10f64.powf(db / 60.0)
}

impl LedCurve {
    fn db_per_led(self) -> f64 {
        match self {
            LedCurve::Source => 3.0,
            LedCurve::Sink => 2.4,
        }
    }

    /// The lowest level, in dB below the highest.
    fn min_db(self) -> f64 {
        -25.0 * self.db_per_led()
    }

    /// Lit segments at `db` below the highest level.
    fn leds(self, db: f64) -> u32 {
        (25.0 + db / self.db_per_led()).round().clamp(0.0, 25.0) as u32
    }

    /// The bottom of the headphone range is off, as on the dial; that of the
    /// gain is just no gain.
    fn silent(self, db: f64) -> bool {
        matches!(self, LedCurve::Sink) && db <= self.min_db()
    }

    /// The volume to set for `db` below the highest level.
    fn percent(self, db: f64) -> f64 {
        if self.silent(db) { 0.0 } else { db_to_percent(db) }
    }
}

/// `db` is below the highest level, which is `max_db` on the device;
/// `on_ring` is whether the LED ring shows this level.
fn detail(curve: LedCurve, db: f64, max_db: f64, on_ring: bool) -> String {
    let level = if curve.silent(db) {
        "Silent".to_string()
    } else {
        format!("{:.1} dB", db + max_db)
    };
    match curve.leds(db) {
        _ if !on_ring => level,
        0 => format!("{level} · ring dark"),
        n => format!("{level} · {n} of 25 LEDs"),
    }
}

/// How long a slider the user moved ignores what the device reports: a
/// change through the audio server takes a moment to get there.
#[cfg(target_os = "linux")]
const FOLLOW_PAUSE: std::time::Duration = std::time::Duration::from_millis(1500);

/// One volume row: title, live detail subtitle and a slider in dB
/// below the highest level.
struct VolumeRow {
    row: adw::ActionRow,
    #[cfg(target_os = "linux")]
    scale: gtk::Scale,
    /// Set while `follow` moves the slider, so that isn't written back.
    #[cfg(target_os = "linux")]
    following: Rc<Cell<bool>>,
    #[cfg(target_os = "linux")]
    touched: Rc<Cell<Option<Instant>>>,
    /// Assumed until the device says what its dial controls.
    #[cfg(target_os = "linux")]
    on_ring: Rc<Cell<bool>>,
    #[cfg(target_os = "linux")]
    curve: LedCurve,
    #[cfg(target_os = "linux")]
    max_db: f64,
}

impl VolumeRow {
    fn new(
        title: &str,
        device: &str,
        initial: f64,
        curve: LedCurve,
        max_db: f64,
        on_value: impl Fn(f64) + 'static,
    ) -> Self {
        let row = adw::ActionRow::builder()
            .title(title)
            .subtitle(detail(curve, initial.max(curve.min_db()), max_db, true))
            .use_markup(false)
            .tooltip_text(device)
            .build();
        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, curve.min_db(), 0.0, 0.5);
        scale.set_draw_value(false);
        scale.set_width_request(200);
        scale.set_valign(gtk::Align::Center);
        scale.set_value(initial);
        let following = Rc::new(Cell::new(false));
        let touched = Rc::new(Cell::new(None));
        let on_ring = Rc::new(Cell::new(true));
        {
            let row = row.downgrade();
            let (following, touched) = (following.clone(), touched.clone());
            let on_ring = on_ring.clone();
            scale.connect_value_changed(move |s| {
                let v = s.value();
                if let Some(row) = row.upgrade() {
                    row.set_subtitle(&detail(curve, v, max_db, on_ring.get()));
                }
                if !following.get() {
                    touched.set(Some(Instant::now()));
                    on_value(v);
                }
            });
        }
        row.add_suffix(&scale);
        Self {
            row,
            #[cfg(target_os = "linux")]
            scale,
            #[cfg(target_os = "linux")]
            following,
            #[cfg(target_os = "linux")]
            touched,
            #[cfg(target_os = "linux")]
            on_ring,
            #[cfg(target_os = "linux")]
            curve,
            #[cfg(target_os = "linux")]
            max_db,
        }
    }

    /// Show the level the device reports (its dial moves it too).
    #[cfg(target_os = "linux")]
    fn follow(&self, db: f64, on_ring: bool) {
        self.on_ring.set(on_ring);
        if self.touched.get().is_some_and(|t| t.elapsed() < FOLLOW_PAUSE) {
            return;
        }
        self.following.set(true);
        self.scale.set_value(db);
        self.following.set(false);
        // Also when the slider was already there and said nothing, or doesn't
        // go as low as the dial.
        self.row
            .set_subtitle(&detail(self.curve, db, self.max_db, on_ring));
    }
}

pub fn open(parent: &impl IsA<gtk::Widget>, deps: XlrDeps) -> adw::Dialog {
    let deps = Rc::new(deps);
    let source = deps.manager.wave_xlr_source();
    let sink = deps.manager.wave_xlr_sink();

    let dialog = adw::Dialog::builder()
        .title("Wave XLR")
        .content_width(480)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());

    if source.is_none() && sink.is_none() {
        let page = adw::StatusPage::builder()
            .icon_name("audio-card-symbolic")
            .title("No Wave XLR Detected")
            .description("Connect an Elgato Wave XLR and open this dialog again.")
            .build();
        page.set_size_request(-1, 320);
        toolbar.set_content(Some(&page));
        dialog.set_child(Some(&toolbar));
        dialog.present(Some(parent));
        return dialog;
    }

    let group = adw::PreferencesGroup::builder()
        .title("Startup Volumes")
        .description(
            "Applied again every time Crossfade starts — the Wave XLR \
             occasionally resets its volume settings on its own.",
        )
        .build();

    // The device's own view, where it can be read: the audio server doesn't
    // notice the dial, and may not control the headphone level at all.
    #[cfg(target_os = "linux")]
    let session = super::wave_xlr_controls::connect();
    #[cfg(target_os = "linux")]
    let max_gain_db = if session.is_some() { crate::wave::xlr::MAX_GAIN_DB } else { 0.0 };
    #[cfg(not(target_os = "linux"))]
    let max_gain_db = 0.0;

    let mic_row = source.map(|src| {
        let initial = deps
            .config
            .borrow()
            .wave_xlr
            .mic_volume
            .unwrap_or(src.volume)
            .clamp(0.0, 100.0);
        let deps = deps.clone();
        let name = src.name.clone();
        let row = VolumeRow::new(
            "Microphone Gain",
            &src.description,
            percent_to_db(initial),
            LedCurve::Source,
            max_gain_db,
            move |v| {
                let v = LedCurve::Source.percent(v);
                deps.manager.set_source_volume(&name, v);
                deps.config.borrow_mut().wave_xlr.mic_volume = Some(v);
                (deps.on_changed)();
            },
        );
        group.add(&row.row);
        row
    });

    let output_row = sink.map(|snk| {
        #[cfg(target_os = "linux")]
        if let Some(session) = session.as_ref().filter(|_| !snk.hw_volume) {
            let row = device_headphone_row(&deps, session, &snk);
            group.add(&row.row);
            return row;
        }
        let initial = deps
            .config
            .borrow()
            .wave_xlr
            .output_volume
            .unwrap_or(snk.volume)
            .clamp(0.0, 100.0);
        let deps = deps.clone();
        let name = snk.name.clone();
        let row = VolumeRow::new(
            "Headphone Volume",
            &snk.description,
            percent_to_db(initial),
            LedCurve::Sink,
            0.0,
            move |v| {
                let v = LedCurve::Sink.percent(v);
                deps.manager.set_sink_volume(&name, v);
                deps.config.borrow_mut().wave_xlr.output_volume = Some(v);
                (deps.on_changed)();
            },
        );
        group.add(&row.row);
        row
    });
    #[cfg(not(target_os = "linux"))]
    let _ = (mic_row, output_row);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 18);
    content.set_margin_top(12);
    content.set_margin_bottom(24);
    content.set_margin_start(16);
    content.set_margin_end(16);
    content.append(&group);
    #[cfg(target_os = "linux")]
    if let Some(session) = session {
        use crate::wave::xlr::Dial;
        let settings = super::wave_xlr_controls::group(&dialog, &session, move |now| {
            if let Some(row) = &mic_row {
                row.follow(now.gain_db - max_gain_db, now.dial == Dial::Gain);
            }
            if let Some(row) = &output_row {
                row.follow(now.headphone_db, now.dial == Dial::Headphones);
                row.row.set_sensitive(true);
            }
        });
        content.append(&settings);
    }

    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .child(&content)
        .build();
    toolbar.set_content(Some(&scroller));
    dialog.set_child(Some(&toolbar));
    dialog.present(Some(parent));
    dialog
}

/// The headphone row while the audio server only has a software volume for
/// the jack: sets the device's own level, and stores that instead.
#[cfg(target_os = "linux")]
fn device_headphone_row(
    deps: &Rc<XlrDeps>,
    session: &Rc<RefCell<crate::wave::xlr::Session>>,
    sink: &crate::audio::SinkEntry,
) -> VolumeRow {
    use crate::wave::xlr::{Change, MIN_HEADPHONE_DB};
    let (deps, session) = (deps.clone(), session.clone());
    let row = VolumeRow::new(
        "Headphone Volume",
        &sink.description,
        MIN_HEADPHONE_DB,
        LedCurve::Sink,
        0.0,
        move |db| {
            session.borrow_mut().set(Change::HeadphoneDb(db));
            deps.config.borrow_mut().wave_xlr.headphone_db = Some(db);
            (deps.on_changed)();
        },
    );
    // Until the device has said what its level is.
    row.row.set_subtitle("Reading from the device…");
    row.row.set_sensitive(false);
    row
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn details_match_the_device() {
        // What a real one reported: 55.5 dB of gain, headphones at -23.5 dB.
        assert_eq!(
            detail(LedCurve::Source, 55.5 - 75.0, 75.0, true),
            "55.5 dB · 19 of 25 LEDs"
        );
        assert_eq!(detail(LedCurve::Sink, -23.5, 0.0, true), "-23.5 dB · 15 of 25 LEDs");
        // While the dial is on something else.
        assert_eq!(detail(LedCurve::Sink, 0.0, 0.0, false), "0.0 dB");
        // The dial all the way down.
        assert_eq!(detail(LedCurve::Sink, -128.0, 0.0, true), "Silent · ring dark");
        assert_eq!(detail(LedCurve::Source, -75.0, 75.0, true), "0.0 dB · ring dark");
    }

    /// Counted on a real one (firmware 1.31) while turning its dial.
    #[test]
    fn leds_match_the_ring() {
        for (gain, lit) in [(14.25, 5), (29.25, 10), (44.25, 15), (59.25, 20), (75.0, 25)] {
            assert_eq!(LedCurve::Source.leds(gain - 75.0), lit, "{gain}");
        }
        for (db, lit) in [(-48.6, 5), (-36.6, 10), (-24.6, 15), (-12.6, 20), (0.0, 25)] {
            assert_eq!(LedCurve::Sink.leds(db), lit, "{db}");
        }
    }

    #[test]
    fn sliders_span_the_device_range() {
        use crate::wave::xlr::{MAX_GAIN_DB, MIN_HEADPHONE_DB};
        assert_eq!(LedCurve::Source.min_db(), -MAX_GAIN_DB);
        assert_eq!(LedCurve::Sink.min_db(), MIN_HEADPHONE_DB);
        for curve in [LedCurve::Source, LedCurve::Sink] {
            assert_eq!(curve.percent(0.0), 100.0);
            assert!((percent_to_db(curve.percent(-30.0)) + 30.0).abs() < 1e-9);
        }
        assert_eq!(LedCurve::Sink.percent(-60.0), 0.0);
        assert!(LedCurve::Source.percent(-75.0) > 0.0);
    }
}
