pub mod about;
#[cfg(target_os = "linux")]
pub mod blue_yeti;
pub mod channel_settings;
pub mod channel_strip;
pub mod dbus;
pub mod effects;
pub mod input_picker;
pub mod matrix;
pub mod midi;
pub mod mix_dialog;
pub mod mix_list;
pub mod outputs;
pub mod preferences;
pub mod setup;
pub mod sidebar;
#[cfg(target_os = "linux")]
pub mod tray;
#[cfg(windows)]
#[path = "tray_win.rs"]
pub mod tray;
#[cfg(target_os = "linux")]
pub mod wave_watchdog;
pub mod wave_xlr;
#[cfg(target_os = "linux")]
pub mod wave_xlr_controls;
pub mod window;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{cairo, gdk, glib, pango};

const CSS: &str = r#"
.channel-strip {
    padding: 12px;
    min-width: 128px;
}
/* Short enough for Simple view to fit a 700 px high window; the faders grow
   with the window. */
.channel-strip scale.fader {
    min-height: 80px;
}
/* The channel color button: a slim chip, not a full-height button. */
.channel-strip .color-chip {
    min-height: 0;
    padding: 2px 4px;
}
.channel-strip .strip-settings {
    min-height: 0;
    min-width: 0;
    padding: 2px 4px;
}
.meter {
    min-width: 32px;
    min-height: 5px;
}
.mute-toggle:checked {
    color: #e01b24;
    background-color: alpha(#e01b24, 0.12);
}
/* Advanced view: the strip's "other mixes" send rows. */
.channel-strip .send-row {
    padding: 2px 4px;
    min-height: 0;
}
.channel-strip levelbar.send-bar block {
    min-height: 4px;
}
.channel-strip .send-value {
    font-feature-settings: "tnum";
}
.channel-strip .focus-value {
    font-feature-settings: "tnum";
    font-weight: bold;
}
/* Mix list (Advanced view). */
.mix-list row {
    padding: 6px 4px;
}
/* "Add …" placeholders (Add Channel card, Add Mix): a dashed outline. */
button.dashed-add,
menubutton.dashed-add > button {
    background: none;
    border: 1px dashed alpha(currentColor, 0.35);
    border-radius: 12px;
    box-shadow: none;
}
button.dashed-add:hover,
menubutton.dashed-add > button:hover {
    background-color: alpha(currentColor, 0.05);
}
.mix-hint {
    padding: 12px;
}
.mix-swatch {
    padding: 2px;
    min-width: 0;
    min-height: 0;
}
.mix-swatch:checked {
    background: none;
}
.mix-badge {
    border-radius: 9999px;
    min-width: 32px;
    min-height: 32px;
}
.mix-tag {
    font-size: smaller;
    font-weight: bold;
    padding: 0 6px;
    border-radius: 9999px;
    background-color: alpha(currentColor, 0.1);
}
.mix-header {
    padding: 12px 18px;
}
/* Matrix mode: the "Routing" title sits on the page, not in a card. */
.mix-header.routing {
    padding: 6px 0;
}
.matrix-card {
    padding: 12px;
}
.mix-header .mix-accent {
    min-width: 4px;
    border-radius: 2px;
}
/* Routing matrix. */
.matrix-cell {
    padding: 6px 10px;
    border-radius: 9px;
    min-width: 170px;
}
.matrix-cell.muted {
    background-color: transparent;
    outline: 1px dashed alpha(currentColor, 0.25);
    outline-offset: -1px;
}
.matrix-cell.muted scale {
    filter: grayscale(1);
    opacity: 0.6;
}
.matrix-head {
    padding: 8px 10px;
    border-radius: 9px;
    border-top: 3px solid transparent;
    background-color: alpha(currentColor, 0.05);
}
.matrix-row-head {
    padding: 6px 10px;
    border-radius: 9px;
    background-color: alpha(currentColor, 0.05);
}
.matrix-row-head .color-bar {
    min-width: 4px;
    border-radius: 2px;
}
"#;

pub fn load_css() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(CSS);
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        // Make the bundled symbolic icons (registered as a GResource in
        // main) resolvable by name like theme icons.
        gtk::IconTheme::for_display(&display)
            .add_resource_path("/gg/gleem/Crossfade/icons");
    }
}

thread_local! {
    static MIX_CSS: RefCell<Option<gtk::CssProvider>> = const { RefCell::new(None) };
}

/// (Re)generate the per-mix color classes (`mix-<id>`): fader highlights,
/// send bars, badges, matrix cells and headers take the mix's accent color.
/// Called whenever mixes are added, removed or recolored.
pub fn update_mix_css(config: &crate::config::Config) {
    let mut css = String::new();
    for m in &config.mixes {
        let Some((r, g, b)) = m.color_rgb() else {
            continue;
        };
        let c = format!("rgb({r},{g},{b})");
        let n = m.id.0;
        css.push_str(&format!(
            "scale.mix-{n} highlight {{ background-color: {c}; }}\n\
             levelbar.mix-{n} block.filled {{ background-color: {c}; }}\n\
             .mix-badge.mix-{n} {{ background-color: alpha({c}, 0.2); color: {c}; }}\n\
             .mix-accent.mix-{n} {{ background-color: {c}; }}\n\
             .matrix-head.mix-{n} {{ border-top-color: {c}; }}\n\
             .matrix-cell.mix-{n} {{ background-color: alpha({c}, 0.14); }}\n\
             .matrix-cell.mix-{n}.muted {{ background-color: transparent; }}\n"
        ));
    }
    MIX_CSS.with(|cell| {
        let mut cell = cell.borrow_mut();
        let provider = cell.get_or_insert_with(|| {
            let provider = gtk::CssProvider::new();
            if let Some(display) = gdk::Display::default() {
                gtk::style_context_add_provider_for_display(
                    &display,
                    &provider,
                    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
                );
            }
            provider
        });
        provider.load_from_string(&css);
    });
}

/// Symbolic icon standing for a mix: what it is for at a glance.
pub fn mix_icon(mix: &crate::config::MixConfig) -> &'static str {
    use crate::audio::MixId;
    match mix.id {
        MixId::MONITOR => "audio-headphones-symbolic",
        MixId::STREAM => "audio-input-microphone-symbolic",
        MixId::VOD if !mix.is_output() => "camera-video-symbolic",
        _ if mix.is_output() => "audio-speakers-symbolic",
        _ => "audio-input-microphone-symbolic",
    }
}

/// Icon of a mix's mute buttons: the Stream mix keeps its "on air" record
/// dot, every other mix its own icon.
pub fn mix_mute_icon(mix: &crate::config::MixConfig) -> &'static str {
    if mix.id == crate::audio::MixId::STREAM {
        "media-record-symbolic"
    } else {
        mix_icon(mix)
    }
}

/// CSS class carrying a mix's accent color (see `update_mix_css`).
pub fn mix_class(mix: crate::audio::MixId) -> String {
    format!("mix-{}", mix.0)
}

/// The tray's microphone mute (the menu item toggles on the Stream mix's
/// state). Muting silences the microphone channel in every microphone mix
/// it is live in — towards everyone listening — and remembers those mixes
/// in `muted_here`; unmuting brings back only those (and always the Stream
/// mix), so a mix where the user keeps the microphone muted on purpose
/// stays muted. Hardware outputs are left alone: the monitor is the user's
/// own headphones, and the mic is routinely muted there already.
pub fn toggle_mic_mute(
    config: &RefCell<crate::config::Config>,
    perform: &dyn Fn(window::ControlAction),
    channel: u64,
    muted_here: &RefCell<Vec<crate::audio::MixId>>,
) {
    use crate::audio::MixId;
    let (muting, live) = {
        let cfg = config.borrow();
        let Some(ch) = cfg.channel(channel) else {
            return;
        };
        let live: Vec<MixId> = cfg
            .mixes
            .iter()
            .filter(|m| !m.is_output() && !ch.send(m.id).muted)
            .map(|m| m.id)
            .collect();
        (!ch.send(MixId::STREAM).muted, live)
    };
    let mixes = if muting {
        muted_here.replace(live.clone());
        live
    } else {
        let mut mixes = muted_here.take();
        if !mixes.contains(&MixId::STREAM) {
            mixes.push(MixId::STREAM);
        }
        mixes
    };
    for mix in mixes {
        perform(window::ControlAction::SetChannelMute {
            id: channel,
            mix,
            muted: Some(muting),
        });
    }
}

/// A send/master level as shown next to faders: "75 %"-style percent, or
/// "Off" while muted.
pub fn level_text(volume: f64, muted: bool) -> String {
    if muted {
        "Off".to_string()
    } else {
        format!("{}%", (volume * 100.0).round() as i64)
    }
}

/// Meter scale and ballistics: the bar's 0..1 spans METER_MIN_DB..0 dBFS,
/// attack is instant, and the bar falls at METER_DECAY_DB_PER_SEC
/// (PPM-style, close to OBS's fast peak meter).
const METER_MIN_DB: f64 = -60.0;
const METER_DECAY_DB_PER_SEC: f64 = 40.0;

/// Fill colour by *position on the scale*, as (upper bound in dBFS, RGB):
/// green up to -20 dBFS, yellow up to -9 dBFS, red above. The boundaries are
/// hard stops so they stay legible as the dBFS thresholds they are.
const METER_STOPS: [(f64, u32); 3] = [(-20.0, 0x33d17a), (-9.0, 0xf5c211), (0.0, 0xe01b24)];
/// Tint of the unfilled trough, taken from the foreground colour so it
/// follows the theme.
const METER_TROUGH_ALPHA: f64 = 0.15;
const METER_RADIUS: f64 = 3.0;

/// A horizontal audio level meter on a dBFS scale, painted with a fixed
/// green → yellow → red gradient (breaking at -20 / -9 dBFS) that is clipped
/// to the current level — so the body of the signal stays green and only the
/// tip enters yellow or red.
#[derive(Clone)]
pub struct Meter {
    pub widget: gtk::DrawingArea,
    /// Level currently drawn (normalized), between `target` and the last peak.
    value: Rc<Cell<f64>>,
    /// Latest measured level (normalized); the decay tick falls toward it.
    target: Rc<Cell<f64>>,
    animating: Rc<Cell<bool>>,
}

impl Meter {
    /// Feed a linear amplitude peak (0..1) from a peek stream. Rises show
    /// immediately; falls are animated at the decay rate.
    pub fn set_value(&self, linear: f64) {
        let norm = Self::normalize(linear);
        self.target.set(norm);
        if norm >= self.value.get() {
            if self.value.replace(norm) != norm {
                self.widget.queue_draw();
            }
            return;
        }
        if self.animating.replace(true) {
            return;
        }
        let value = self.value.clone();
        let target = self.target.clone();
        let animating = self.animating.clone();
        let last = Cell::new(None::<i64>);
        self.widget.add_tick_callback(move |area, clock| {
            let now = clock.frame_time();
            let dt = last.get().map_or(0.0, |p| (now - p) as f64 / 1_000_000.0);
            last.set(Some(now));
            let step = dt * METER_DECAY_DB_PER_SEC / -METER_MIN_DB;
            let next = (value.get() - step).max(target.get());
            value.set(next);
            area.queue_draw();
            if next <= target.get() {
                animating.set(false);
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }

    /// Map linear amplitude onto the bar's dBFS scale.
    fn normalize(linear: f64) -> f64 {
        if linear <= 0.0 {
            return 0.0;
        }
        let db = 20.0 * linear.log10();
        (1.0 + db / -METER_MIN_DB).clamp(0.0, 1.0)
    }
}

/// Paint the trough, then the scale-wide gradient clipped to `value`.
fn draw_meter(area: &gtk::DrawingArea, cr: &cairo::Context, w: f64, h: f64, value: f64) {
    let radius = METER_RADIUS.min(w / 2.0).min(h / 2.0);
    let fg = area.color();
    meter_outline(cr, w, h, radius);
    cr.set_source_rgba(
        fg.red() as f64,
        fg.green() as f64,
        fg.blue() as f64,
        METER_TROUGH_ALPHA * fg.alpha() as f64,
    );
    let _ = cr.fill();
    if value <= 0.0 {
        return;
    }

    // The gradient spans the whole scale and the clip cuts it to the current
    // level, so a given dBFS value always lands on the same colour.
    meter_outline(cr, w, h, radius);
    cr.clip();
    cr.rectangle(0.0, 0.0, w * value, h);
    cr.clip();
    let channel = |hex: u32, shift: u32| ((hex >> shift) & 0xff) as f64 / 255.0;
    let gradient = cairo::LinearGradient::new(0.0, 0.0, w, 0.0);
    let mut from = 0.0;
    for (db, hex) in METER_STOPS {
        let to = 1.0 + db / -METER_MIN_DB;
        let (r, g, b) = (channel(hex, 16), channel(hex, 8), channel(hex, 0));
        gradient.add_color_stop_rgb(from, r, g, b);
        gradient.add_color_stop_rgb(to, r, g, b);
        from = to;
    }
    let _ = cr.set_source(&gradient);
    let _ = cr.paint();
}

/// The meter's rounded-rectangle outline, as a fresh path.
fn meter_outline(cr: &cairo::Context, w: f64, h: f64, radius: f64) {
    use std::f64::consts::{FRAC_PI_2, PI};
    cr.new_path();
    cr.arc(w - radius, radius, radius, -FRAC_PI_2, 0.0);
    cr.arc(w - radius, h - radius, radius, 0.0, FRAC_PI_2);
    cr.arc(radius, h - radius, radius, FRAC_PI_2, PI);
    cr.arc(radius, radius, radius, PI, 3.0 * FRAC_PI_2);
    cr.close_path();
}

/// Two stacked meter bars for stereo signals. The right bar hides itself
/// while the meter is fed mono levels.
pub struct MeterPair {
    pub root: gtk::Box,
    left: Meter,
    right: Meter,
    /// Always show both bars (mix buses are stereo), so the meter never
    /// changes height and shifts the layout around it.
    always_stereo: bool,
}

impl MeterPair {
    /// Feed measured peaks: one value for mono, two for stereo.
    pub fn set_levels(&self, values: &[f64]) {
        let stereo = self.always_stereo || values.len() >= 2;
        self.right.widget.set_visible(stereo);
        self.left.set_value(values.first().copied().unwrap_or(0.0));
        self.right.set_value(values.get(1).copied().filter(|_| stereo).unwrap_or(0.0));
    }
}

/// A stereo (left/right) audio level meter, dBFS-scaled like `meter_bar`,
/// for a channel: it shows one bar while the source is mono.
pub fn meter_pair() -> MeterPair {
    new_meter_pair(false)
}

/// A mix bus's level meter: always two bars.
pub fn bus_meter() -> MeterPair {
    new_meter_pair(true)
}

fn new_meter_pair(always_stereo: bool) -> MeterPair {
    let left = meter_bar();
    let right = meter_bar();
    right.widget.set_visible(always_stereo);
    let root = gtk::Box::new(gtk::Orientation::Vertical, 2);
    root.append(&left.widget);
    root.append(&right.widget);
    MeterPair {
        root,
        left,
        right,
        always_stereo,
    }
}

/// A horizontal audio level meter carrying a fixed green → yellow → red
/// gradient along its length, clipped to the current level.
pub fn meter_bar() -> Meter {
    let value = Rc::new(Cell::new(0.0));
    let widget = gtk::DrawingArea::builder()
        .valign(gtk::Align::Center)
        .accessible_role(gtk::AccessibleRole::Meter)
        .build();
    widget.add_css_class("meter");
    widget.set_draw_func({
        let value = value.clone();
        move |area, cr, w, h| draw_meter(area, cr, f64::from(w), f64::from(h), value.get())
    });
    Meter {
        widget,
        value,
        target: Rc::new(Cell::new(0.0)),
        animating: Rc::new(Cell::new(false)),
    }
}

/// List-item factory rendering plain strings with end-ellipsizing, for use in
/// drop-downs whose entries can be long device names. With `fixed` the label
/// always requests exactly `chars` characters, so the drop-down (and its
/// container) keeps the same width regardless of the selected item.
pub fn label_factory(chars: i32, fixed: bool) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, obj| {
        let Some(item) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let label = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .max_width_chars(chars)
            .build();
        if fixed {
            label.set_width_chars(chars);
        }
        item.set_child(Some(&label));
    });
    factory.connect_bind(|_, obj| {
        let Some(item) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(label) = item.child().and_downcast::<gtk::Label>() else {
            return;
        };
        let text = item
            .item()
            .and_downcast::<gtk::StringObject>()
            .map(|s| s.string().to_string())
            .unwrap_or_default();
        label.set_text(&text);
        label.set_tooltip_text(Some(&text));
    });
    factory
}

pub fn heading_label(text: &str) -> gtk::Label {
    let label = gtk::Label::builder().label(text).xalign(0.0).build();
    label.add_css_class("heading");
    label
}

pub fn mute_button(icon: &str, tooltip: &str) -> gtk::ToggleButton {
    let btn = gtk::ToggleButton::builder()
        .icon_name(icon)
        .tooltip_text(tooltip)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .build();
    btn.add_css_class("flat");
    btn.add_css_class("circular");
    btn.add_css_class("mute-toggle");
    btn
}
