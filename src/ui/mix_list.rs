//! Advanced view chrome: the list of mixes on the left (selecting one
//! focuses it) and the header card above the faders showing the focused
//! mix with its master level and the Faders/Matrix switch.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::gio;

use crate::audio::MixId;
use crate::config::{Config, MidiTarget, MixConfig, MAX_MIXES};

use super::{level_text, meter_bar, bus_meter, mix_class, mix_icon, mute_button, Meter, MeterPair};

/// Where a mix can be found, as `window.rs` describes it ("Virtual
/// microphone · “Crossfade Stream Mix”").
pub type MixWhere<'a> = &'a dyn Fn(&MixConfig) -> String;

/// Small rounded "Simple" tag marking mixes Simple view shows.
pub fn simple_tag() -> gtk::Label {
    let tag = gtk::Label::new(Some("Simple"));
    tag.add_css_class("mix-tag");
    tag.set_valign(gtk::Align::Center);
    tag.set_tooltip_text(Some("Shown in Simple view"));
    tag
}

/// The mix's icon on a disc in its accent color.
pub fn mix_badge(mix: &MixConfig) -> gtk::Box {
    let badge = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    badge.add_css_class("mix-badge");
    badge.add_css_class(&mix_class(mix.id));
    badge.set_valign(gtk::Align::Center);
    badge.set_halign(gtk::Align::Center);
    badge.set_size_request(32, 32);
    let icon = gtk::Image::from_icon_name(mix_icon(mix));
    icon.set_halign(gtk::Align::Center);
    icon.set_valign(gtk::Align::Center);
    icon.set_size_request(32, 32);
    badge.append(&icon);
    badge
}

/// Menu of a mix: edit, and remove for the ones that can be removed.
pub fn mix_menu(mix: &MixConfig) -> gio::Menu {
    let menu = gio::Menu::new();
    let edit = gio::MenuItem::new(Some("Edit Mix…"), None);
    edit.set_action_and_target_value(Some("win.edit-mix"), Some(&mix.id.0.to_variant()));
    menu.append_item(&edit);
    if !mix.permanent() {
        let remove = gio::MenuItem::new(Some("Remove Mix"), None);
        remove.set_action_and_target_value(Some("win.remove-mix"), Some(&mix.id.0.to_variant()));
        menu.append_item(&remove);
    }
    menu
}

type FocusSlot = Rc<RefCell<Option<Rc<dyn Fn(MixId)>>>>;

struct MixRow {
    mix: MixId,
    row: gtk::ListBoxRow,
    subtitle: gtk::Label,
    meter: Meter,
}

/// The mixes pane of Advanced view.
pub struct MixList {
    pub root: gtk::Box,
    list: gtk::ListBox,
    rows: RefCell<Vec<MixRow>>,
    add_button: gtk::Button,
    guard: Rc<Cell<bool>>,
    /// The mix whose row is selected (the focused mix).
    current: Rc<Cell<Option<MixId>>>,
    /// Called with the mix the user selected.
    pub on_focus: FocusSlot,
}

impl MixList {
    pub fn new() -> Self {
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .css_classes(["navigation-sidebar", "mix-list"])
            .build();
        let add_button = gtk::Button::builder()
            .child(
                &adw::ButtonContent::builder()
                    .icon_name("list-add-symbolic")
                    .label("Add Mix…")
                    .build(),
            )
            .action_name("win.add-mix")
            .margin_start(6)
            .margin_end(6)
            .margin_top(6)
            .css_classes(["dashed-add"])
            .build();
        // The list and its "Add Mix…" placeholder scroll together; the hint
        // stays at the bottom of the sidebar, below a separator.
        let items = gtk::Box::new(gtk::Orientation::Vertical, 0);
        items.set_margin_start(6);
        items.set_margin_end(6);
        items.set_margin_bottom(6);
        items.append(&list);
        items.append(&add_button);
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&items)
            .build();
        let hint = gtk::Label::builder()
            .label(
                "Mixes marked “Simple” are the ones Simple view shows. \
                 Use a mix’s menu to rename it, change its color or remove it.",
            )
            .wrap(true)
            .max_width_chars(30)
            .xalign(0.0)
            .hexpand(true)
            .build();
        hint.add_css_class("caption");
        hint.add_css_class("dim-label");
        let info = gtk::Image::from_icon_name("help-about-symbolic");
        info.add_css_class("dim-label");
        // Sized and nudged to sit centered on the hint's first line.
        info.set_pixel_size(14);
        info.set_valign(gtk::Align::Start);
        info.set_margin_top(3);
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        footer.add_css_class("mix-hint");
        footer.append(&info);
        footer.append(&hint);
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        root.append(&scroller);
        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        root.append(&footer);

        let on_focus: FocusSlot = Rc::default();
        let guard = Rc::new(Cell::new(false));
        let me = Self {
            root,
            list,
            rows: RefCell::new(Vec::new()),
            add_button,
            guard,
            current: Rc::default(),
            on_focus,
        };
        // Selecting another row (click or arrow keys) focuses its mix. The
        // list re-selects the selected row whenever it gains keyboard focus
        // (e.g. when the window opens); that must not count as picking the
        // mix, so re-selections are ignored, and clicks on the focused mix
        // (which leave Matrix mode for its faders) come through activation.
        {
            let guard = me.guard.clone();
            let current = me.current.clone();
            let on_focus = me.on_focus.clone();
            me.list.connect_row_selected(move |_, row| {
                if guard.get() {
                    return;
                }
                let Some(mix) = row.and_then(row_mix) else {
                    return;
                };
                if current.replace(Some(mix)) == Some(mix) {
                    return;
                }
                let hook = on_focus.borrow().clone();
                if let Some(hook) = hook {
                    hook(mix);
                }
            });
        }
        {
            let on_focus = me.on_focus.clone();
            me.list.connect_row_activated(move |_, row| {
                let Some(mix) = row_mix(row) else {
                    return;
                };
                let hook = on_focus.borrow().clone();
                if let Some(hook) = hook {
                    hook(mix);
                }
            });
        }
        me
    }

    pub fn rebuild(&self, cfg: &Config, where_: MixWhere) {
        self.guard.set(true);
        self.list.remove_all();
        let mut rows = Vec::new();
        for mix in &cfg.mixes {
            let name = gtk::Label::builder()
                .label(&mix.name)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(16)
                .build();
            name.add_css_class("heading");
            let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            top.append(&name);
            if mix.show_in_simple {
                top.append(&simple_tag());
            }
            let subtitle = gtk::Label::builder()
                .label(where_(mix))
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(24)
                .build();
            subtitle.add_css_class("caption");
            subtitle.add_css_class("dim-label");
            let meter = meter_bar();
            let text = gtk::Box::new(gtk::Orientation::Vertical, 3);
            text.set_hexpand(true);
            text.append(&top);
            text.append(&subtitle);
            text.append(&meter.widget);
            let menu = gtk::MenuButton::builder()
                .icon_name("view-more-symbolic")
                .menu_model(&mix_menu(mix))
                .valign(gtk::Align::Center)
                .tooltip_text("Mix Options")
                .build();
            menu.add_css_class("flat");
            let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            hbox.append(&mix_badge(mix));
            hbox.append(&text);
            hbox.append(&menu);
            let row = gtk::ListBoxRow::builder().child(&hbox).build();
            row.set_widget_name(&mix.id.0.to_string());
            self.list.append(&row);
            rows.push(MixRow {
                mix: mix.id,
                row,
                subtitle,
                meter,
            });
        }
        *self.rows.borrow_mut() = rows;
        self.add_button.set_sensitive(cfg.mixes.len() < MAX_MIXES);
        self.add_button.set_tooltip_text(
            (cfg.mixes.len() >= MAX_MIXES)
                .then(|| format!("At most {MAX_MIXES} mixes"))
                .as_deref(),
        );
        self.guard.set(false);
        self.select(cfg.ui.focus_mix);
    }

    /// Refresh the "where" subtitles (devices come and go).
    pub fn update_subtitles(&self, cfg: &Config, where_: MixWhere) {
        for r in self.rows.borrow().iter() {
            if let Some(m) = cfg.mix(r.mix) {
                r.subtitle.set_text(&where_(m));
            }
        }
    }

    pub fn select(&self, mix: MixId) {
        self.current.set(Some(mix));
        self.guard.set(true);
        if let Some(r) = self.rows.borrow().iter().find(|r| r.mix == mix) {
            self.list.select_row(Some(&r.row));
        }
        self.guard.set(false);
    }

    pub fn set_levels(&self, mix: MixId, values: &[f64]) {
        if let Some(r) = self.rows.borrow().iter().find(|r| r.mix == mix) {
            r.meter
                .set_value(values.iter().copied().fold(0.0, f64::max));
        }
    }
}

/// The mix a list row stands for (its widget name is the mix id).
fn row_mix(row: &gtk::ListBoxRow) -> Option<MixId> {
    row.widget_name().parse::<u32>().ok().map(MixId)
}

/// Callbacks of the header card's master controls.
#[derive(Default)]
pub struct HeaderHooks {
    pub volume: Option<Rc<dyn Fn(MixId, f64)>>,
    pub mute: Option<Rc<dyn Fn(MixId, bool)>>,
    pub learn: Option<Rc<dyn Fn(MidiTarget)>>,
}

/// The focused mix above Advanced view's faders and matrix.
pub struct MixHeader {
    pub root: gtk::Box,
    accent: gtk::Box,
    title: gtk::Label,
    subtitle: gtk::Label,
    master_slot: gtk::Stack,
    level: MeterPair,
    scale: gtk::Scale,
    value: gtk::Label,
    mute: gtk::ToggleButton,
    /// Faders / Matrix switch.
    pub view: adw::ToggleGroup,
    /// The mix shown; shared with the controls' handlers, which must act on
    /// whatever mix is shown when they fire.
    mix: Rc<Cell<MixId>>,
    guard: Rc<Cell<bool>>,
    pub hooks: Rc<RefCell<HeaderHooks>>,
}

impl MixHeader {
    pub fn new() -> Self {
        let accent = gtk::Box::new(gtk::Orientation::Vertical, 0);
        accent.add_css_class("mix-accent");
        let title = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        title.add_css_class("title-3");
        let subtitle = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        subtitle.add_css_class("dim-label");
        let titles = gtk::Box::new(gtk::Orientation::Vertical, 2);
        titles.set_valign(gtk::Align::Center);
        titles.set_hexpand(true);
        titles.set_width_request(200);
        titles.append(&title);
        titles.append(&subtitle);

        let level = bus_meter();
        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
        scale.set_draw_value(false);
        scale.set_size_request(180, -1);
        let meters = gtk::Box::new(gtk::Orientation::Vertical, 4);
        meters.set_hexpand(true);
        meters.set_valign(gtk::Align::Center);
        meters.append(&level.root);
        meters.append(&scale);
        let master_label = gtk::Label::new(Some("Master"));
        master_label.add_css_class("dim-label");
        let value = gtk::Label::builder().width_chars(5).xalign(1.0).build();
        value.add_css_class("numeric");
        let mute = mute_button("audio-volume-muted-symbolic", "Mute the mix");
        let master = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        master.set_hexpand(true);
        master.set_width_request(300);
        master.append(&master_label);
        master.append(&meters);
        master.append(&value);
        master.append(&mute);

        let view = adw::ToggleGroup::new();
        view.add(
            adw::Toggle::builder()
                .name("faders")
                .icon_name("faders-symbolic")
                .label("Faders")
                .tooltip("One Mix’s Faders")
                .build(),
        );
        view.add(
            adw::Toggle::builder()
                .name("matrix")
                .icon_name("view-grid-symbolic")
                .label("Matrix")
                .tooltip("Every Channel in Every Mix")
                .build(),
        );
        view.set_valign(gtk::Align::Center);
        // Room for both icons and labels; the titles ellipsize instead.
        view.set_size_request(250, -1);

        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(16)
            .css_classes(["card", "mix-header"])
            .build();
        root.append(&accent);
        root.append(&titles);
        // The routing title hides the master controls but keeps their room,
        // so switching between Faders and Matrix never resizes the header.
        let master_slot = gtk::Stack::new();
        master_slot.add_named(&master, Some("master"));
        master_slot.add_named(&gtk::Box::new(gtk::Orientation::Horizontal, 0), Some("none"));
        root.append(&master_slot);
        root.append(&view);

        let me = Self {
            root,
            accent,
            title,
            subtitle,
            master_slot,
            level,
            scale,
            value,
            mute,
            view,
            mix: Rc::new(Cell::new(MixId::STREAM)),
            guard: Rc::new(Cell::new(false)),
            hooks: Rc::default(),
        };
        {
            let hooks = me.hooks.clone();
            let guard = me.guard.clone();
            let mix = me.mix.clone();
            me.scale.connect_value_changed(move |scale| {
                if guard.get() {
                    return;
                }
                let hook = hooks.borrow().volume.clone();
                if let Some(hook) = hook {
                    hook(mix.get(), scale.value());
                }
            });
        }
        {
            let hooks = me.hooks.clone();
            let guard = me.guard.clone();
            let mix = me.mix.clone();
            me.mute.connect_toggled(move |btn| {
                if guard.get() {
                    return;
                }
                let hook = hooks.borrow().mute.clone();
                if let Some(hook) = hook {
                    hook(mix.get(), btn.is_active());
                }
            });
        }
        for (widget, volume) in [
            (me.scale.clone().upcast::<gtk::Widget>(), true),
            (me.mute.clone().upcast(), false),
        ] {
            let hooks = me.hooks.clone();
            let mix = me.mix.clone();
            let gesture = gtk::GestureClick::new();
            gesture.set_button(gtk::gdk::BUTTON_SECONDARY);
            gesture.connect_pressed(move |_, _, _, _| {
                let hook = hooks.borrow().learn.clone();
                if let Some(hook) = hook {
                    let mix = mix.get();
                    hook(if volume {
                        MidiTarget::MasterVolume { mix }
                    } else {
                        MidiTarget::MasterMute { mix }
                    });
                }
            });
            widget.add_controller(gesture);
        }
        me
    }

    /// Matrix mode: a title for the whole routing table instead of one mix.
    pub fn show_routing(&self) {
        self.root.remove_css_class("card");
        self.root.add_css_class("routing");
        self.accent.set_visible(false);
        self.master_slot.set_visible_child_name("none");
        self.title.set_text("Routing");
        self.subtitle.set_text(
            "Every channel × every mix. Use a cell’s speaker to mute that send, its slider to set the level.",
        );
    }

    /// Show a mix (the focused one).
    pub fn show(&self, cfg: &Config, where_: MixWhere) {
        let Some(mix) = cfg.mix(cfg.ui.focus_mix) else {
            return;
        };
        self.root.add_css_class("card");
        self.root.remove_css_class("routing");
        self.accent.set_visible(true);
        self.master_slot.set_visible_child_name("master");
        let old = self.mix.replace(mix.id);
        for w in [self.accent.upcast_ref::<gtk::Widget>(), self.scale.upcast_ref()] {
            w.remove_css_class(&mix_class(old));
            w.add_css_class(&mix_class(mix.id));
        }
        self.title.set_text(&mix.name);
        let kind = if mix.is_output() {
            "Hardware output"
        } else {
            "Virtual microphone"
        };
        self.subtitle.set_text(&format!("{kind} · {}", where_(mix)));
        self.scale
            .set_tooltip_text(Some(&format!("{} master volume", mix.name)));
        self.mute
            .set_tooltip_text(Some(&format!("Mute the {}", mix.name)));
        self.level.set_levels(&[0.0, 0.0]);
        self.load_config(cfg);
    }

    pub fn load_config(&self, cfg: &Config) {
        let Some(mix) = cfg.mix(self.mix.get()) else {
            return;
        };
        self.guard.set(true);
        self.scale.set_value(mix.volume);
        self.mute.set_active(mix.muted);
        self.value.set_text(&level_text(mix.volume, mix.muted));
        self.guard.set(false);
    }

    pub fn set_levels(&self, mix: MixId, values: &[f64]) {
        if mix == self.mix.get() {
            self.level.set_levels(values);
        }
    }
}

/// Glib names of the Faders/Matrix toggles.
pub fn view_name(matrix: bool) -> &'static str {
    if matrix { "matrix" } else { "faders" }
}
