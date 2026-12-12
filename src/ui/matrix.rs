//! Advanced view's routing matrix: every channel × every mix, one cell per
//! send with its level slider and mute, plus a master row.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use gtk::gio;

use crate::audio::MixId;
use crate::config::{ChannelConfig, Config, MidiTarget, MAX_MIXES};

use super::mix_list::{mix_menu, simple_tag, MixWhere};
use super::outputs::attach_learn;
use super::{level_text, meter_bar, bus_meter, mix_class, Meter, MeterPair};

type SendVolumeHook = Rc<dyn Fn(u64, MixId, f64)>;
type SendMuteHook = Rc<dyn Fn(u64, MixId, bool)>;

/// Callbacks for edits in the matrix.
#[derive(Default)]
pub struct MatrixHooks {
    pub volume: Option<SendVolumeHook>,
    pub mute: Option<SendMuteHook>,
    pub master_volume: Option<Rc<dyn Fn(MixId, f64)>>,
    pub master_mute: Option<Rc<dyn Fn(MixId, bool)>>,
    /// A channel's fader linking was toggled.
    pub link: Option<Rc<dyn Fn(u64, bool)>>,
    pub learn: Option<Rc<dyn Fn(MidiTarget)>>,
}

struct SendCell {
    root: gtk::Box,
    label: gtk::Label,
    mute: gtk::ToggleButton,
    scale: gtk::Scale,
}

struct MasterCell {
    level: MeterPair,
    value: gtk::Label,
    mute: gtk::ToggleButton,
    scale: gtk::Scale,
}

pub struct Matrix {
    pub root: gtk::ScrolledWindow,
    grid: gtk::Grid,
    cells: RefCell<HashMap<(u64, MixId), SendCell>>,
    masters: RefCell<HashMap<MixId, MasterCell>>,
    meters: RefCell<HashMap<u64, Meter>>,
    links: RefCell<HashMap<u64, gtk::ToggleButton>>,
    /// Labels naming each channel's input and each mix's device, which
    /// change when devices appear (see `update_labels`).
    inputs: RefCell<HashMap<u64, (gtk::Label, gtk::Label)>>,
    places: RefCell<HashMap<MixId, gtk::Label>>,
    add_channel: gtk::MenuButton,
    guard: Rc<Cell<bool>>,
    pub hooks: Rc<RefCell<MatrixHooks>>,
}

fn mute_toggle() -> gtk::ToggleButton {
    let btn = gtk::ToggleButton::builder()
        .icon_name("audio-volume-high-symbolic")
        .valign(gtk::Align::Center)
        .build();
    btn.add_css_class("flat");
    btn.add_css_class("circular");
    btn.add_css_class("mute-toggle");
    btn
}

fn set_mute_icon(btn: &gtk::ToggleButton, muted: bool) {
    btn.set_icon_name(if muted {
        "audio-volume-muted-symbolic"
    } else {
        "audio-volume-high-symbolic"
    });
}

impl Matrix {
    /// `add_menu` is the add-channel menu shared with Simple view.
    pub fn new(add_menu: &gio::Menu) -> Self {
        let grid = gtk::Grid::builder()
            .row_spacing(8)
            .column_spacing(8)
            .build();
        let add_channel = gtk::MenuButton::builder()
            .child(
                &adw::ButtonContent::builder()
                    .icon_name("list-add-symbolic")
                    .label("Add Channel")
                    .build(),
            )
            .menu_model(add_menu)
            .halign(gtk::Align::Start)
            .build();
        let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
        card.add_css_class("card");
        card.add_css_class("matrix-card");
        card.set_halign(gtk::Align::Start);
        card.append(&grid);
        let content = gtk::Box::new(gtk::Orientation::Vertical, 16);
        content.append(&card);
        content.append(&add_channel);
        let root = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .vexpand(true)
            .child(&content)
            .build();
        Self {
            root,
            grid,
            cells: RefCell::new(HashMap::new()),
            masters: RefCell::new(HashMap::new()),
            meters: RefCell::new(HashMap::new()),
            links: RefCell::new(HashMap::new()),
            inputs: RefCell::new(HashMap::new()),
            places: RefCell::new(HashMap::new()),
            add_channel,
            guard: Rc::new(Cell::new(false)),
            hooks: Rc::default(),
        }
    }

    fn learn_hook(&self) -> impl Fn() -> Option<Rc<dyn Fn(MidiTarget)>> + Clone + 'static {
        let hooks = self.hooks.clone();
        move || hooks.borrow().learn.clone()
    }

    /// Recreate the grid (channels or mixes changed).
    pub fn rebuild(
        &self,
        cfg: &Config,
        where_: MixWhere,
        describe: &dyn Fn(&ChannelConfig) -> String,
        can_add_channel: bool,
    ) {
        while let Some(child) = self.grid.first_child() {
            self.grid.remove(&child);
        }
        self.cells.borrow_mut().clear();
        self.masters.borrow_mut().clear();
        self.meters.borrow_mut().clear();
        self.links.borrow_mut().clear();
        self.inputs.borrow_mut().clear();
        self.places.borrow_mut().clear();
        self.add_channel.set_visible(can_add_channel);

        let corner = gtk::Label::builder()
            .label("Channels ↓ · Mixes →")
            .xalign(0.0)
            .valign(gtk::Align::End)
            .build();
        corner.add_css_class("caption-heading");
        corner.add_css_class("dim-label");
        self.grid.attach(&corner, 0, 0, 1, 1);

        // ---- Column headers: one per mix, opening its menu ----
        for (col, mix) in cfg.mixes.iter().enumerate() {
            let name = gtk::Label::builder()
                .label(mix.short_label())
                .tooltip_text(&mix.name)
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            name.add_css_class("heading");
            let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            top.append(&gtk::Image::from_icon_name(super::mix_icon(mix)));
            top.append(&name);
            if mix.show_in_simple {
                top.append(&simple_tag());
            }
            let kind = gtk::Label::builder()
                .label(if mix.is_output() {
                    "Hardware output"
                } else {
                    "Virtual microphone"
                })
                .xalign(0.0)
                .build();
            kind.add_css_class("caption");
            kind.add_css_class("dim-label");
            let place = gtk::Label::builder()
                .label(where_(mix))
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(20)
                .build();
            place.add_css_class("caption");
            place.add_css_class("dim-label");
            self.places.borrow_mut().insert(mix.id, place.clone());
            let content = gtk::Box::new(gtk::Orientation::Vertical, 2);
            content.append(&top);
            content.append(&kind);
            content.append(&place);
            let head = gtk::MenuButton::builder()
                .child(&content)
                .menu_model(&mix_menu(mix))
                .always_show_arrow(false)
                .tooltip_text(format!("{} Options", mix.name))
                .build();
            head.add_css_class("flat");
            head.add_css_class("matrix-head");
            head.add_css_class(&mix_class(mix.id));
            self.grid.attach(&head, col as i32 + 1, 0, 1, 1);
        }
        if cfg.mixes.len() < MAX_MIXES {
            let add_content = gtk::Box::new(gtk::Orientation::Vertical, 4);
            add_content.set_valign(gtk::Align::Center);
            add_content.append(&gtk::Image::from_icon_name("list-add-symbolic"));
            add_content.append(&gtk::Label::new(Some("Add Mix")));
            let add = gtk::Button::builder()
                .child(&add_content)
                .action_name("win.add-mix")
                .tooltip_text("Add a Mix")
                .css_classes(["dashed-add"])
                .build();
            self.grid.attach(&add, cfg.mixes.len() as i32 + 1, 0, 1, 1);
        }

        // ---- One row per channel ----
        for (r, ch) in cfg.channels.iter().enumerate() {
            let row = r as i32 + 1;
            let bar = gtk::DrawingArea::new();
            bar.set_content_width(4);
            let rgb = ch.color_rgb();
            bar.set_draw_func(move |area, cr, w, h| {
                let (r, g, b, a) = match rgb {
                    Some((r, g, b)) => (f64::from(r) / 255.0, f64::from(g) / 255.0, f64::from(b) / 255.0, 1.0),
                    None => {
                        let fg = area.color();
                        (f64::from(fg.red()), f64::from(fg.green()), f64::from(fg.blue()), 0.2)
                    }
                };
                let (w, h) = (f64::from(w), f64::from(h));
                let radius = w / 2.0;
                cr.new_sub_path();
                cr.arc(radius, radius, radius, std::f64::consts::PI, 0.0);
                cr.arc(radius, h - radius, radius, 0.0, std::f64::consts::PI);
                cr.close_path();
                cr.set_source_rgba(r, g, b, a);
                let _ = cr.fill();
            });
            let name = gtk::Label::builder()
                .label(&ch.name)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            name.add_css_class("heading");
            let input = gtk::Label::builder()
                .label(describe(ch))
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(22)
                .build();
            input.add_css_class("caption");
            input.add_css_class("dim-label");
            self.inputs.borrow_mut().insert(ch.id, (name.clone(), input.clone()));
            let meter = meter_bar();
            let text = gtk::Box::new(gtk::Orientation::Vertical, 3);
            text.set_hexpand(true);
            text.set_valign(gtk::Align::Center);
            text.append(&name);
            text.append(&input);
            text.append(&meter.widget);
            let head = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            head.add_css_class("matrix-row-head");
            head.set_width_request(220);
            head.append(&bar);
            head.append(&text);
            // Same as the strip's link button: one level for every mix.
            let link = gtk::ToggleButton::builder()
                .icon_name("insert-link-symbolic")
                .valign(gtk::Align::Center)
                .active(ch.linked)
                .tooltip_text(format!("Link {}’s Levels in All Mixes", ch.name))
                .build();
            link.add_css_class("flat");
            link.add_css_class("circular");
            {
                let id = ch.id;
                let guard = self.guard.clone();
                let hooks = self.hooks.clone();
                link.connect_toggled(move |btn| {
                    if guard.get() {
                        return;
                    }
                    let hook = hooks.borrow().link.clone();
                    if let Some(hook) = hook {
                        hook(id, btn.is_active());
                    }
                });
            }
            head.append(&link);
            let settings = gtk::Button::builder()
                .icon_name("emblem-system-symbolic")
                .valign(gtk::Align::Center)
                .action_name("win.channel-settings")
                .action_target(&ch.id.to_variant())
                .tooltip_text(format!("{} Settings", ch.name))
                .build();
            settings.add_css_class("flat");
            settings.add_css_class("circular");
            head.append(&settings);
            self.grid.attach(&head, 0, row, 1, 1);
            self.meters.borrow_mut().insert(ch.id, meter);
            self.links.borrow_mut().insert(ch.id, link);

            for (col, mix) in cfg.mixes.iter().enumerate() {
                let cell = self.build_cell(ch.id, mix.id, &mix.name, &ch.name);
                self.grid.attach(&cell.root, col as i32 + 1, row, 1, 1);
                self.cells.borrow_mut().insert((ch.id, mix.id), cell);
            }
        }

        // ---- Master row ----
        // A line sets the master row apart from the channels.
        let separator = gtk::Separator::new(gtk::Orientation::Horizontal);
        separator.set_margin_top(4);
        separator.set_margin_bottom(4);
        self.grid
            .attach(&separator, 0, cfg.channels.len() as i32 + 1, cfg.mixes.len() as i32 + 1, 1);
        let master_row = cfg.channels.len() as i32 + 2;
        let title = gtk::Label::builder().label("Master").xalign(0.0).build();
        title.add_css_class("heading");
        let subtitle = gtk::Label::builder()
            .label("Mix output level")
            .xalign(0.0)
            .build();
        subtitle.add_css_class("caption");
        subtitle.add_css_class("dim-label");
        let head = gtk::Box::new(gtk::Orientation::Vertical, 2);
        head.set_valign(gtk::Align::Center);
        head.set_margin_start(10);
        head.append(&title);
        head.append(&subtitle);
        self.grid.attach(&head, 0, master_row, 1, 1);
        for (col, mix) in cfg.mixes.iter().enumerate() {
            let id = mix.id;
            let out = gtk::Label::builder().label("Out").xalign(0.0).hexpand(true).build();
            out.add_css_class("caption");
            out.add_css_class("dim-label");
            let value = gtk::Label::new(None);
            value.add_css_class("caption-heading");
            value.add_css_class("numeric");
            let mute = mute_toggle();
            mute.set_tooltip_text(Some(&format!("Mute the {}", mix.name)));
            let top = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            top.append(&out);
            top.append(&value);
            top.append(&mute);
            let level = bus_meter();
            let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
            scale.set_draw_value(false);
            scale.add_css_class(&mix_class(id));
            scale.set_tooltip_text(Some(&format!("{} master volume", mix.name)));
            let cell = gtk::Box::new(gtk::Orientation::Vertical, 4);
            cell.add_css_class("matrix-cell");
            cell.append(&top);
            cell.append(&level.root);
            cell.append(&scale);
            {
                let hooks = self.hooks.clone();
                let guard = self.guard.clone();
                scale.connect_value_changed(move |s| {
                    if guard.get() {
                        return;
                    }
                    let hook = hooks.borrow().master_volume.clone();
                    if let Some(hook) = hook {
                        hook(id, s.value());
                    }
                });
            }
            {
                let hooks = self.hooks.clone();
                let guard = self.guard.clone();
                mute.connect_toggled(move |b| {
                    if guard.get() {
                        return;
                    }
                    let hook = hooks.borrow().master_mute.clone();
                    if let Some(hook) = hook {
                        hook(id, b.is_active());
                    }
                });
            }
            attach_learn(&scale, self.learn_hook(), MidiTarget::MasterVolume { mix: id });
            attach_learn(&mute, self.learn_hook(), MidiTarget::MasterMute { mix: id });
            self.grid.attach(&cell, col as i32 + 1, master_row, 1, 1);
            self.masters.borrow_mut().insert(
                id,
                MasterCell {
                    level,
                    value,
                    mute,
                    scale,
                },
            );
        }
        self.load_config(cfg);
    }

    fn build_cell(&self, id: u64, mix: MixId, mix_name: &str, channel: &str) -> SendCell {
        let label = gtk::Label::builder().xalign(0.0).hexpand(true).build();
        label.add_css_class("caption-heading");
        label.add_css_class("numeric");
        let mute = mute_toggle();
        mute.set_tooltip_text(Some(&format!("Mute {channel} in the {mix_name}")));
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        top.append(&label);
        top.append(&mute);
        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
        scale.set_draw_value(false);
        scale.add_css_class(&mix_class(mix));
        scale.set_tooltip_text(Some(&format!("{channel} in the {mix_name}")));
        let root = gtk::Box::new(gtk::Orientation::Vertical, 2);
        root.add_css_class("matrix-cell");
        root.add_css_class(&mix_class(mix));
        root.append(&top);
        root.append(&scale);
        {
            let hooks = self.hooks.clone();
            let guard = self.guard.clone();
            scale.connect_value_changed(move |s| {
                if guard.get() {
                    return;
                }
                let hook = hooks.borrow().volume.clone();
                if let Some(hook) = hook {
                    hook(id, mix, s.value());
                }
            });
        }
        {
            let hooks = self.hooks.clone();
            let guard = self.guard.clone();
            mute.connect_toggled(move |b| {
                if guard.get() {
                    return;
                }
                let hook = hooks.borrow().mute.clone();
                if let Some(hook) = hook {
                    hook(id, mix, b.is_active());
                }
            });
        }
        attach_learn(&scale, self.learn_hook(), MidiTarget::ChannelVolume { id, mix });
        attach_learn(&mute, self.learn_hook(), MidiTarget::ChannelMute { id, mix });
        SendCell {
            root,
            label,
            mute,
            scale,
        }
    }

    /// Refresh channel, input and device names (renames; devices appeared
    /// or vanished)
    /// without rebuilding the grid under a slider being dragged.
    pub fn update_labels(
        &self,
        cfg: &Config,
        where_: MixWhere,
        describe: &dyn Fn(&ChannelConfig) -> String,
    ) {
        for (id, (name, input)) in self.inputs.borrow().iter() {
            if let Some(ch) = cfg.channel(*id) {
                name.set_text(&ch.name);
                input.set_text(&describe(ch));
            }
        }
        for (mix, label) in self.places.borrow().iter() {
            if let Some(m) = cfg.mix(*mix) {
                label.set_text(&where_(m));
            }
        }
    }

    /// Push the config's levels into the cells without firing handlers.
    pub fn load_config(&self, cfg: &Config) {
        self.load_sends(cfg, None);
        self.load_masters(cfg);
    }

    /// Push one channel's sends and link state (a fader of it moved).
    pub fn load_channel(&self, cfg: &Config, id: u64) {
        self.load_sends(cfg, Some(id));
    }

    /// Sends and link toggles of `only` that channel, or of every one.
    fn load_sends(&self, cfg: &Config, only: Option<u64>) {
        self.guard.set(true);
        for ((id, mix), cell) in self.cells.borrow().iter() {
            if only.is_some_and(|o| o != *id) {
                continue;
            }
            let Some(ch) = cfg.channel(*id) else {
                continue;
            };
            let send = ch.send(*mix);
            cell.scale.set_value(send.volume);
            cell.mute.set_active(send.muted);
            set_mute_icon(&cell.mute, send.muted);
            cell.label.set_text(&if send.muted {
                "Muted".to_string()
            } else {
                level_text(send.volume, false)
            });
            if send.muted {
                cell.root.add_css_class("muted");
            } else {
                cell.root.remove_css_class("muted");
            }
        }
        for (id, link) in self.links.borrow().iter() {
            if only.is_some_and(|o| o != *id) {
                continue;
            }
            if let Some(ch) = cfg.channel(*id) {
                link.set_active(ch.linked);
            }
        }
        self.guard.set(false);
    }

    /// Push the master row (a master level or mute changed).
    pub fn load_masters(&self, cfg: &Config) {
        self.guard.set(true);
        for (mix, cell) in self.masters.borrow().iter() {
            let Some(m) = cfg.mix(*mix) else {
                continue;
            };
            cell.scale.set_value(m.volume);
            cell.mute.set_active(m.muted);
            set_mute_icon(&cell.mute, m.muted);
            cell.value.set_text(&level_text(m.volume, m.muted));
        }
        self.guard.set(false);
    }

    pub fn set_channel_levels(&self, id: u64, values: &[f64]) {
        if let Some(m) = self.meters.borrow().get(&id) {
            m.set_value(values.iter().copied().fold(0.0, f64::max));
        }
    }

    pub fn set_mix_levels(&self, mix: MixId, values: &[f64]) {
        if let Some(c) = self.masters.borrow().get(&mix) {
            c.level.set_levels(values);
        }
    }
}
