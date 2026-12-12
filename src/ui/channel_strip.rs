use std::cell::{Cell, RefCell};
use std::f64::consts::PI;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, gio};

use crate::audio::MixId;
use crate::config::{ChannelConfig, Config, MidiTarget};

use super::input_picker::{InputOptions, InputPicker};
use super::{level_text, meter_pair, mix_class, mute_button, MeterPair};

/// Fixed width of every channel strip (and the add-channel card).
pub const STRIP_WIDTH: i32 = 150;
/// Wider strip for three fader columns, and in Advanced view.
const STRIP_WIDTH_WIDE: i32 = 200;

/// How a strip presents the channel's sends.
#[derive(Clone, PartialEq, Debug)]
pub enum StripLayout {
    /// Simple view: one fader column per mix shown.
    Columns(Vec<MixId>),
    /// Advanced view: a big fader for the focused mix, compact send rows
    /// (which switch the focus when clicked) for every other mix.
    Focus { focus: MixId, others: Vec<MixId> },
}

/// Callbacks the strip's send widgets invoke on user edits.
#[derive(Default)]
pub struct StripHooks {
    pub volume: Option<Rc<dyn Fn(MixId, f64)>>,
    pub mute: Option<Rc<dyn Fn(MixId, bool)>>,
    /// A send row was clicked: focus that mix.
    pub focus: Option<Rc<dyn Fn(MixId)>>,
    /// Right-click on a fader or mute: learn a MIDI control for it.
    pub learn: Option<Rc<dyn Fn(MidiTarget)>>,
}

/// The widgets showing one send; which exist depends on the layout.
struct SendWidgets {
    mix: MixId,
    scale: Option<gtk::Scale>,
    mute: Option<gtk::ToggleButton>,
    value: Option<gtk::Label>,
    bar: Option<gtk::LevelBar>,
}

/// Slot for the handler invoked with a newly picked channel color
/// ("#rrggbb"; `None` = color removed).
type ColorHandler = Rc<RefCell<Option<Rc<dyn Fn(Option<String>)>>>>;

/// Preset channel colors offered in the picker popover (GNOME palette hues).
const PRESET_COLORS: [(&str, &str); 10] = [
    ("Blue", "#3584e4"),
    ("Teal", "#2190a4"),
    ("Green", "#2ec27e"),
    ("Yellow", "#f5c211"),
    ("Orange", "#ff7800"),
    ("Red", "#e01b24"),
    ("Rose", "#f66fa8"),
    ("Purple", "#9141ac"),
    ("Brown", "#986a44"),
    ("Slate", "#6f8396"),
];

/// One vertical input strip: rename label, input selector, level meter and
/// the channel's sends into the mixes (see [`StripLayout`]), with a single
/// link toggle that ties all of them together.
pub struct ChannelStrip {
    id: u64,
    pub root: gtk::Box,
    pub name: gtk::EditableLabel,
    pub remove: gtk::Button,
    pub fx: gtk::Button,
    /// Color-bar button opening the channel color picker; also the
    /// right-click anchor for binding a color pad on a MIDI controller.
    pub color: gtk::MenuButton,
    color_swatch: gtk::DrawingArea,
    color_value: Rc<RefCell<Option<gdk::RGBA>>>,
    color_changed: ColorHandler,
    pub input: InputPicker,
    level: MeterPair,
    pub link: gtk::ToggleButton,
    /// Container of the send widgets, rebuilt by `set_layout`.
    faders: gtk::Box,
    layout: RefCell<Option<StripLayout>>,
    sends: RefCell<Vec<SendWidgets>>,
    pub hooks: Rc<RefCell<StripHooks>>,
    /// Set while the strip is being updated programmatically so signal
    /// handlers know not to write back into the config.
    pub guard: Rc<Cell<bool>>,
}

fn fader(mix: MixId) -> gtk::Scale {
    let scale = gtk::Scale::with_range(gtk::Orientation::Vertical, 0.0, 1.0, 0.01);
    scale.set_inverted(true);
    scale.set_draw_value(false);
    scale.set_vexpand(true);
    scale.set_halign(gtk::Align::Center);
    scale.add_css_class("fader");
    scale.add_css_class(&mix_class(mix));
    scale
}

/// Icon of a mix's mute button in Simple view.
fn mix_mute_icon(cfg: &Config, mix: MixId) -> &'static str {
    cfg.mix(mix).map_or("audio-volume-muted-symbolic", super::mix_mute_icon)
}

/// One row of the fader block. Homogeneous, so every row splits the strip
/// into equal columns and the scales, mute buttons and captions line up —
/// also when the VOD column is hidden and the rows fall back to two columns.
fn mix_row() -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    row.set_homogeneous(true);
    row
}

fn caption_label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("caption");
    label.add_css_class("dim-label");
    label
}

fn pill_path(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64) {
    let r = h / 2.0;
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -PI / 2.0, PI / 2.0);
    cr.arc(x + r, y + r, r, PI / 2.0, 1.5 * PI);
    cr.close_path();
}

/// Round color swatch for the picker popover.
fn swatch_button(rgba: gdk::RGBA, tooltip: &str) -> gtk::Button {
    let area = gtk::DrawingArea::new();
    area.set_content_width(18);
    area.set_content_height(18);
    area.set_draw_func(move |_, cr, w, h| {
        let (w, h) = (w as f64, h as f64);
        cr.arc(w / 2.0, h / 2.0, w.min(h) / 2.0, 0.0, 2.0 * PI);
        cr.set_source_rgb(rgba.red() as f64, rgba.green() as f64, rgba.blue() as f64);
        let _ = cr.fill();
    });
    let btn = gtk::Button::builder()
        .child(&area)
        .tooltip_text(tooltip)
        .build();
    btn.add_css_class("flat");
    btn
}

impl ChannelStrip {
    pub fn new(id: u64) -> Self {
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(10)
            .width_request(STRIP_WIDTH)
            .css_classes(["card", "channel-strip"])
            .build();

        let name = gtk::EditableLabel::builder()
            .text("")
            .xalign(0.0)
            .hexpand(true)
            .max_width_chars(12)
            .tooltip_text("Rename channel")
            .build();
        name.add_css_class("heading");

        let remove = gtk::Button::builder()
            .icon_name("user-trash-symbolic")
            .tooltip_text("Remove channel")
            .valign(gtk::Align::Center)
            .build();
        remove.add_css_class("flat");
        remove.add_css_class("circular");

        let fx = gtk::Button::builder()
            .icon_name("sound-wave-symbolic")
            .tooltip_text("Effects")
            .valign(gtk::Align::Center)
            .build();
        fx.add_css_class("flat");
        fx.add_css_class("circular");
        // Effect chains (LV2 via PipeWire, VST via Carla) are Linux-only.

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        header.append(&name);
        header.append(&fx);
        header.append(&remove);

        // ---- Channel color: a color-bar button opening a swatch popover ----
        let color_value: Rc<RefCell<Option<gdk::RGBA>>> = Rc::new(RefCell::new(None));
        let color_changed: ColorHandler = Rc::new(RefCell::new(None));

        let color_swatch = gtk::DrawingArea::new();
        color_swatch.set_content_height(12);
        color_swatch.set_hexpand(true);
        // Center it so the chip keeps exactly this height instead of being
        // stretched to the button's allocation.
        color_swatch.set_valign(gtk::Align::Center);
        {
            let value = color_value.clone();
            color_swatch.set_draw_func(move |area, cr, w, h| {
                let (w, h) = (w as f64, h as f64);
                if let Some(c) = &*value.borrow() {
                    pill_path(cr, 0.0, 0.0, w, h);
                    cr.set_source_rgb(c.red() as f64, c.green() as f64, c.blue() as f64);
                    let _ = cr.fill();
                } else {
                    // Unset: a dashed outline in the theme foreground color.
                    let fg = area.color();
                    pill_path(cr, 0.5, 0.5, w - 1.0, h - 1.0);
                    cr.set_source_rgba(fg.red() as f64, fg.green() as f64, fg.blue() as f64, 0.4);
                    cr.set_line_width(1.0);
                    cr.set_dash(&[3.0, 3.0], 0.0);
                    let _ = cr.stroke();
                }
            });
        }

        let popover = gtk::Popover::new();
        let color = gtk::MenuButton::builder()
            .tooltip_text("Channel color")
            .popover(&popover)
            .build();
        color.add_css_class("flat");
        color.add_css_class("color-chip");
        color.set_hexpand(true);
        color.set_child(Some(&color_swatch));

        // Applies a pick: updates the swatch and notifies the handler.
        let choose: Rc<dyn Fn(Option<gdk::RGBA>)> = {
            let value = color_value.clone();
            let swatch = color_swatch.clone();
            let changed = color_changed.clone();
            let popover = popover.clone();
            Rc::new(move |c: Option<gdk::RGBA>| {
                popover.popdown();
                let hex = c.as_ref().map(|c| {
                    format!(
                        "#{:02x}{:02x}{:02x}",
                        (c.red() * 255.0).round() as u8,
                        (c.green() * 255.0).round() as u8,
                        (c.blue() * 255.0).round() as u8
                    )
                });
                *value.borrow_mut() = c;
                swatch.queue_draw();
                let changed = changed.borrow().clone();
                if let Some(changed) = changed {
                    changed(hex);
                }
            })
        };

        let grid = gtk::Grid::builder().row_spacing(2).column_spacing(2).build();
        for (i, (label, hex)) in PRESET_COLORS.iter().enumerate() {
            let rgba = gdk::RGBA::parse(*hex).expect("valid preset color");
            let btn = swatch_button(rgba, label);
            let choose = choose.clone();
            btn.connect_clicked(move |_| choose(Some(rgba)));
            grid.attach(&btn, (i % 5) as i32, (i / 5) as i32, 1, 1);
        }

        let custom = gtk::Button::with_label("Custom…");
        custom.add_css_class("flat");
        {
            let choose = choose.clone();
            let value = color_value.clone();
            let popover = popover.clone();
            custom.connect_clicked(move |btn| {
                popover.popdown();
                let dialog = gtk::ColorDialog::builder()
                    .title("Channel Color")
                    .with_alpha(false)
                    .build();
                let initial = value.borrow().unwrap_or_else(|| {
                    gdk::RGBA::parse(PRESET_COLORS[0].1).expect("valid preset color")
                });
                let root = btn.root().and_downcast::<gtk::Window>();
                let choose = choose.clone();
                dialog.choose_rgba(
                    root.as_ref(),
                    Some(&initial),
                    gio::Cancellable::NONE,
                    move |res| {
                        if let Ok(c) = res {
                            choose(Some(c));
                        }
                    },
                );
            });
        }

        let none = gtk::Button::with_label("No Color");
        none.add_css_class("flat");
        {
            let choose = choose.clone();
            none.connect_clicked(move |_| choose(None));
        }

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        actions.set_homogeneous(true);
        actions.append(&custom);
        actions.append(&none);
        let pop_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        pop_box.append(&grid);
        pop_box.append(&actions);
        popover.set_child(Some(&pop_box));

        // Channel settings (input conditioning, delay, meter) open from a
        // button beside the color bar: both are properties of the channel.
        let settings = gtk::Button::builder()
            .icon_name("emblem-system-symbolic")
            .tooltip_text("Channel Settings")
            .action_name("win.channel-settings")
            .action_target(&id.to_variant())
            .valign(gtk::Align::Center)
            .build();
        settings.add_css_class("flat");
        settings.add_css_class("strip-settings");
        let color_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        color_row.append(&color);
        color_row.append(&settings);

        let input = InputPicker::new();

        let level = meter_pair();

        let link = gtk::ToggleButton::builder()
            .icon_name("insert-link-symbolic")
            .tooltip_text("Link the faders: moving one moves the others")
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        link.add_css_class("flat");
        link.add_css_class("circular");

        let faders = gtk::Box::new(gtk::Orientation::Vertical, 6);
        faders.set_vexpand(true);

        root.append(&header);
        root.append(&color_row);
        root.append(&input.root);
        root.append(&level.root);
        root.append(&faders);

        Self {
            id,
            root,
            name,
            remove,
            fx,
            color,
            color_swatch,
            color_value,
            color_changed,
            input,
            level,
            link,
            faders,
            layout: RefCell::new(None),
            sends: RefCell::new(Vec::new()),
            hooks: Rc::new(RefCell::new(StripHooks::default())),
            guard: Rc::new(Cell::new(false)),
        }
    }

    /// Feed measured peaks: one value for mono inputs, two for stereo. The
    /// right meter is shown only while the input reports stereo levels.
    pub fn set_levels(&self, values: &[f64]) {
        self.level.set_levels(values);
    }

    /// Register the handler invoked when the user picks a channel color
    /// (`None` = color removed).
    pub fn connect_color_changed(&self, f: impl Fn(Option<String>) + 'static) {
        *self.color_changed.borrow_mut() = Some(Rc::new(f));
    }

    /// Show a color without invoking the change handler.
    fn set_color(&self, hex: Option<&str>) {
        *self.color_value.borrow_mut() = hex.and_then(|h| gdk::RGBA::parse(h).ok());
        self.color_swatch.queue_draw();
    }

    /// Push the current config values into the widgets without firing the
    /// user-edit handlers. Never steals the name field from the user while
    /// they type in it.
    pub fn load_config(&self, c: &ChannelConfig) {
        self.guard.set(true);
        if !self.name.is_editing() && self.name.text() != c.name {
            self.name.set_text(&c.name);
        }
        self.set_color(c.color.as_deref());
        for w in self.sends.borrow().iter() {
            let send = c.send(w.mix);
            if let Some(scale) = &w.scale {
                scale.set_value(send.volume);
            }
            if let Some(mute) = &w.mute {
                mute.set_active(send.muted);
            }
            if let Some(value) = &w.value {
                value.set_text(&level_text(send.volume, send.muted));
                if send.muted {
                    value.add_css_class("dim-label");
                } else {
                    value.remove_css_class("dim-label");
                }
            }
            if let Some(bar) = &w.bar {
                bar.set_value(if send.muted { 0.0 } else { send.volume });
            }
        }
        self.link.set_active(c.linked);
        self.update_fx_indicator(c);
        self.guard.set(false);
    }

    /// Rebuild the send widgets for a layout (no-op if it is unchanged),
    /// then load the channel's values into them.
    pub fn set_layout(&self, layout: &StripLayout, cfg: &Config) {
        let unchanged = self.layout.borrow().as_ref() == Some(layout);
        if !unchanged {
            *self.layout.borrow_mut() = Some(layout.clone());
            while let Some(child) = self.faders.first_child() {
                self.faders.remove(&child);
            }
            if let Some(parent) = self.link.parent()
                && let Some(parent) = parent.downcast_ref::<gtk::Box>()
            {
                parent.remove(&self.link);
            }
            let sends = match layout {
                StripLayout::Columns(mixes) => self.build_columns(mixes, cfg),
                StripLayout::Focus { focus, others } => self.build_focus(*focus, others, cfg),
            };
            *self.sends.borrow_mut() = sends;
            let wide = match layout {
                StripLayout::Columns(mixes) => mixes.len() > 2,
                StripLayout::Focus { .. } => true,
            };
            self.root
                .set_width_request(if wide { STRIP_WIDTH_WIDE } else { STRIP_WIDTH });
        }
        if let Some(c) = cfg.channel(self.id) {
            self.load_config(c);
        }
    }

    /// Hook a fader up to the strip's callbacks.
    fn wire_scale(&self, scale: &gtk::Scale, mix: MixId) {
        let hooks = self.hooks.clone();
        let guard = self.guard.clone();
        scale.connect_value_changed(move |scale| {
            if guard.get() {
                return;
            }
            let hook = hooks.borrow().volume.clone();
            if let Some(hook) = hook {
                hook(mix, scale.value());
            }
        });
        self.attach_learn(scale, MidiTarget::ChannelVolume { id: self.id, mix });
    }

    fn wire_mute(&self, mute: &gtk::ToggleButton, mix: MixId) {
        let hooks = self.hooks.clone();
        let guard = self.guard.clone();
        mute.connect_toggled(move |btn| {
            if guard.get() {
                return;
            }
            let hook = hooks.borrow().mute.clone();
            if let Some(hook) = hook {
                hook(mix, btn.is_active());
            }
        });
        self.attach_learn(mute, MidiTarget::ChannelMute { id: self.id, mix });
    }

    fn attach_learn(&self, widget: &impl IsA<gtk::Widget>, target: MidiTarget) {
        let gesture = gtk::GestureClick::new();
        gesture.set_button(gdk::BUTTON_SECONDARY);
        let hooks = self.hooks.clone();
        gesture.connect_pressed(move |_, _, _, _| {
            let hook = hooks.borrow().learn.clone();
            if let Some(hook) = hook {
                hook(target);
            }
        });
        widget.add_controller(gesture);
    }

    /// Simple view: a row of faders, the link toggle, a row of mute buttons
    /// and a row of captions, in equal columns so each fader's controls
    /// stack up exactly below it.
    fn build_columns(&self, mixes: &[MixId], cfg: &Config) -> Vec<SendWidgets> {
        let scales_row = mix_row();
        scales_row.set_vexpand(true);
        let mutes_row = mix_row();
        let captions_row = mix_row();
        let mut sends = Vec::new();
        for &mix in mixes {
            let label = cfg.mix(mix).map_or("", |m| m.short_label()).to_string();
            let scale = fader(mix);
            scale.set_tooltip_text(Some(&format!("{label} mix volume")));
            self.wire_scale(&scale, mix);
            let mute = mute_button(mix_mute_icon(cfg, mix), &format!("Mute in the {label} mix"));
            self.wire_mute(&mute, mix);
            let caption = caption_label(&label);
            caption.set_ellipsize(gtk::pango::EllipsizeMode::End);
            scales_row.append(&scale);
            mutes_row.append(&mute);
            captions_row.append(&caption);
            sends.push(SendWidgets {
                mix,
                scale: Some(scale),
                mute: Some(mute),
                value: None,
                bar: None,
            });
        }
        self.faders.append(&scales_row);
        self.faders.append(&self.link);
        self.faders.append(&mutes_row);
        self.faders.append(&captions_row);
        sends
    }

    /// Advanced view: the focused mix's fader with its level and mute, then
    /// one compact row per other mix.
    fn build_focus(&self, focus: MixId, others: &[MixId], cfg: &Config) -> Vec<SendWidgets> {
        let label = cfg.mix(focus).map_or("", |m| m.short_label()).to_string();
        let scale = fader(focus);
        scale.set_tooltip_text(Some(&format!("{label} mix volume")));
        self.wire_scale(&scale, focus);
        let mute = mute_button("audio-volume-muted-symbolic", &format!("Mute in the {label} mix"));
        self.wire_mute(&mute, focus);
        let value = gtk::Label::builder().xalign(0.0).hexpand(true).build();
        value.add_css_class("focus-value");
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        controls.append(&value);
        controls.append(&self.link);
        controls.append(&mute);
        self.faders.append(&scale);
        self.faders.append(&controls);
        let mut sends = vec![SendWidgets {
            mix: focus,
            scale: Some(scale),
            mute: Some(mute),
            value: Some(value),
            bar: None,
        }];
        if others.is_empty() {
            return sends;
        }
        self.faders.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let heading = gtk::Label::builder().label("Other Mixes").xalign(0.0).build();
        heading.add_css_class("caption-heading");
        heading.add_css_class("dim-label");
        self.faders.append(&heading);
        for &mix in others {
            let name = cfg.mix(mix).map_or("", |m| m.short_label()).to_string();
            let title = gtk::Label::builder()
                .label(&name)
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            title.add_css_class("caption");
            let value = gtk::Label::new(None);
            value.add_css_class("caption");
            value.add_css_class("send-value");
            let top = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            top.append(&title);
            top.append(&value);
            let bar = gtk::LevelBar::builder()
                .min_value(0.0)
                .max_value(1.0)
                .build();
            for offset in [gtk::LEVEL_BAR_OFFSET_LOW, gtk::LEVEL_BAR_OFFSET_HIGH, gtk::LEVEL_BAR_OFFSET_FULL] {
                bar.remove_offset_value(Some(offset));
            }
            bar.add_css_class("send-bar");
            bar.add_css_class(&mix_class(mix));
            let content = gtk::Box::new(gtk::Orientation::Vertical, 3);
            content.append(&top);
            content.append(&bar);
            let row = gtk::Button::builder()
                .child(&content)
                .tooltip_text(format!("Show the {name} mix"))
                .build();
            row.add_css_class("flat");
            row.add_css_class("send-row");
            {
                let hooks = self.hooks.clone();
                row.connect_clicked(move |_| {
                    let hook = hooks.borrow().focus.clone();
                    if let Some(hook) = hook {
                        hook(mix);
                    }
                });
            }
            self.attach_learn(&row, MidiTarget::ChannelVolume { id: self.id, mix });
            self.faders.append(&row);
            sends.push(SendWidgets {
                mix,
                scale: None,
                mute: None,
                value: Some(value),
                bar: Some(bar),
            });
        }
        sends
    }

    /// Tint the FX button while the channel processes through effects;
    /// bypassed effects leave it untinted and say so in the tooltip.
    pub fn update_fx_indicator(&self, c: &ChannelConfig) {
        let lv2 = if cfg!(target_os = "linux") {
            c.effects.iter().filter(|e| e.enabled).count()
        } else {
            0
        };
        let vst = c.vst_plugins.iter().filter(|p| p.enabled).count();
        if c.fx_active() {
            self.fx.add_css_class("accent");
        } else {
            self.fx.remove_css_class("accent");
        }
        let mut tip = String::from("Effects");
        let mut parts = Vec::new();
        if vst > 0 {
            parts.push(format!("{vst} VST"));
        }
        if lv2 > 0 {
            parts.push(format!("{lv2} LV2"));
        }
        if !parts.is_empty() {
            tip = if c.effects_bypassed {
                format!("Effects ({} bypassed)", parts.join(" + "))
            } else {
                format!("Effects ({} active)", parts.join(" + "))
            };
        }
        self.fx.set_tooltip_text(Some(&tip));
    }

    /// Refresh the input picker against the devices and applications the
    /// server currently offers.
    pub fn set_input_options(
        &self,
        options: &InputOptions,
        current: &Option<crate::config::Assignment>,
    ) {
        self.input.update(options, current);
    }
}
