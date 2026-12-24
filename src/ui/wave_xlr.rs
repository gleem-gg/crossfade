//! Elgato Wave XLR settings. The device's own switches (Linux) are in
//! `wave_xlr_controls`; here, the microphone gain and headphone output
//! volume stored here are re-applied every time Crossfade starts, working
//! around a firmware bug where the device occasionally forgets its levels.
//!
//! The subtitle previews follow the device's LED ring: PipeWire's software
//! volume is a cubic taper (dB = 60·log10(percent/100)) and the ring maps
//! dB to lit segments through separate empirical curves for the mic input
//! and the output (see wave-xlr.md).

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
    /// Mic input: LED ≈ 0.321·dB + 24.6
    Source,
    /// Output: LED ≈ 0.416·dB + 25.0
    Sink,
}

fn percent_to_db(percent: f64) -> f64 {
    60.0 * (percent / 100.0).log10()
}

#[cfg(target_os = "linux")]
fn db_to_percent(db: f64) -> f64 {
    100.0 * 10f64.powf(db / 60.0)
}

fn leds(curve: LedCurve, percent: f64) -> u32 {
    if percent <= 0.0 {
        return 0;
    }
    let db = percent_to_db(percent);
    let l = match curve {
        LedCurve::Source => 0.321 * db + 24.6,
        LedCurve::Sink => 0.416 * db + 25.0,
    };
    l.round().clamp(0.0, 25.0) as u32
}

/// `max_db` is what 100 % stands for on the device.
fn detail(curve: LedCurve, percent: f64, max_db: f64) -> String {
    if percent <= 0.0 {
        return "0% · silent · ring dark".to_string();
    }
    format!(
        "{:.0}% · {:.1} dB · {} of 25 LEDs",
        percent,
        percent_to_db(percent) + max_db,
        leds(curve, percent)
    )
}

/// How long a slider the user moved ignores what the device reports: a
/// change through the audio server takes a moment to get there.
#[cfg(target_os = "linux")]
const FOLLOW_PAUSE: std::time::Duration = std::time::Duration::from_millis(1500);

/// One volume row: title, live detail subtitle and a percent slider.
struct VolumeRow {
    row: adw::ActionRow,
    #[cfg(target_os = "linux")]
    scale: gtk::Scale,
    /// Set while `follow` moves the slider, so that isn't written back.
    #[cfg(target_os = "linux")]
    following: Rc<Cell<bool>>,
    #[cfg(target_os = "linux")]
    touched: Rc<Cell<Option<Instant>>>,
    #[cfg(target_os = "linux")]
    curve: LedCurve,
    #[cfg(target_os = "linux")]
    max_db: f64,
}

impl VolumeRow {
    fn new(
        title: &str,
        device: &str,
        (min, initial): (f64, f64),
        curve: LedCurve,
        max_db: f64,
        on_value: impl Fn(f64) + 'static,
    ) -> Self {
        let row = adw::ActionRow::builder()
            .title(title)
            .subtitle(detail(curve, initial, max_db))
            .use_markup(false)
            .tooltip_text(device)
            .build();
        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, min, 100.0, 1.0);
        scale.set_draw_value(false);
        scale.set_width_request(200);
        scale.set_valign(gtk::Align::Center);
        scale.set_value(initial);
        let following = Rc::new(Cell::new(false));
        let touched = Rc::new(Cell::new(None));
        {
            let row = row.downgrade();
            let (following, touched) = (following.clone(), touched.clone());
            scale.connect_value_changed(move |s| {
                let v = s.value();
                if let Some(row) = row.upgrade() {
                    row.set_subtitle(&detail(curve, v, max_db));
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
            curve,
            #[cfg(target_os = "linux")]
            max_db,
        }
    }

    /// Show the level the device reports (its dial moves it too).
    #[cfg(target_os = "linux")]
    fn follow(&self, percent: f64) {
        if self.touched.get().is_some_and(|t| t.elapsed() < FOLLOW_PAUSE) {
            return;
        }
        self.following.set(true);
        self.scale.set_value(percent);
        self.following.set(false);
        // Also when the slider was already there and said nothing.
        self.row
            .set_subtitle(&detail(self.curve, self.scale.value(), self.max_db));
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
            (0.0, initial),
            LedCurve::Source,
            max_gain_db,
            move |v| {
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
            (0.0, initial),
            LedCurve::Sink,
            0.0,
            move |v| {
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
        let settings = super::wave_xlr_controls::group(&dialog, &session, move |now| {
            if let Some(row) = &mic_row {
                row.follow(db_to_percent(now.gain_db - max_gain_db));
            }
            if let Some(row) = &output_row {
                row.follow(db_to_percent(now.headphone_db));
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
    let min = db_to_percent(MIN_HEADPHONE_DB);
    let (deps, session) = (deps.clone(), session.clone());
    let row = VolumeRow::new(
        "Headphone Volume",
        &sink.description,
        (min, min),
        LedCurve::Sink,
        0.0,
        move |v| {
            let db = percent_to_db(v);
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
        let mic = db_to_percent(55.5 - 75.0);
        assert_eq!(detail(LedCurve::Source, mic, 75.0), "47% · 55.5 dB · 18 of 25 LEDs");
        let out = db_to_percent(-23.5);
        assert_eq!(detail(LedCurve::Sink, out, 0.0), "41% · -23.5 dB · 15 of 25 LEDs");
        assert!((db_to_percent(-60.0) - 10.0).abs() < 1e-9);
    }
}
