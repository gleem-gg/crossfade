use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;

use crate::audio::MixId;
use crate::config::{Config, MidiTarget, MixConfig, MixKind};

use super::{label_factory, meter_pair, mix_class, mix_icon, mute_button, MeterPair};

/// Device choices of the output selectors: (label, sink name; `None` =
/// system default).
pub type SinkItems = Vec<(String, Option<String>)>;

type DeviceHook = Rc<dyn Fn(MixId, Option<String>)>;

/// Callbacks for user edits in the outputs panel.
#[derive(Default)]
pub struct OutputHooks {
    pub volume: Option<Rc<dyn Fn(MixId, f64)>>,
    pub mute: Option<Rc<dyn Fn(MixId, bool)>>,
    /// A hardware-output mix's device was picked (`None` = system default).
    pub device: Option<DeviceHook>,
    pub learn: Option<Rc<dyn Fn(MidiTarget)>>,
    /// The "more mixes" row asks for Advanced view.
    pub show_advanced: Option<Rc<dyn Fn()>>,
}

struct OutputRow {
    mix: MixId,
    row: gtk::ListBoxRow,
    level: MeterPair,
    scale: gtk::Scale,
    mute: gtk::ToggleButton,
    device: Option<gtk::DropDown>,
    /// Labels the drop-down model was last built from.
    labels: RefCell<Vec<String>>,
}

/// The Outputs section of Simple view: one row per mix shown there, each
/// with level meter, master volume and master mute; hardware-output mixes
/// also get a device selector. Mixes only Advanced view shows are summed up
/// in a last row.
pub struct OutputsPanel {
    pub root: gtk::ListBox,
    rows: RefCell<Vec<OutputRow>>,
    more_row: adw::ActionRow,
    pub hooks: Rc<RefCell<OutputHooks>>,
    guard: Rc<Cell<bool>>,
    sinks: Rc<RefCell<SinkItems>>,
    /// Keep every row's columns equally wide.
    titles_group: gtk::SizeGroup,
    middle_group: gtk::SizeGroup,
}

fn master_scale(mix: MixId, tooltip: &str) -> gtk::Scale {
    let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
    scale.set_draw_value(false);
    scale.set_hexpand(true);
    scale.set_tooltip_text(Some(tooltip));
    scale.add_css_class(&mix_class(mix));
    scale
}

/// What a mix is for, as a one-line explanation below its name.
pub fn mix_subtitle(mix: &MixConfig) -> String {
    match (&mix.kind, mix.id) {
        (MixKind::Output { .. }, MixId::MONITOR) => "What you hear locally".to_string(),
        (MixKind::Output { .. }, _) => "Played on another output device".to_string(),
        (MixKind::VirtualMic, MixId::VOD) => format!(
            "Select “{}” as a second audio track for recordings",
            mix.mic_description()
        ),
        (MixKind::VirtualMic, _) => format!(
            "Select “{}” as microphone in OBS, Discord, etc.",
            mix.mic_description()
        ),
    }
}

/// Right-click on a widget runs the learn hook for a target.
pub fn attach_learn(
    widget: &impl IsA<gtk::Widget>,
    hook: impl Fn() -> Option<Rc<dyn Fn(MidiTarget)>> + 'static,
    target: MidiTarget,
) {
    let gesture = gtk::GestureClick::new();
    gesture.set_button(gtk::gdk::BUTTON_SECONDARY);
    gesture.connect_pressed(move |_, _, _, _| {
        if let Some(learn) = hook() {
            learn(target);
        }
    });
    widget.add_controller(gesture);
}

impl OutputsPanel {
    pub fn new() -> Self {
        let root = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let hooks: Rc<RefCell<OutputHooks>> = Rc::default();
        let more_row = adw::ActionRow::builder()
            .activatable(true)
            .visible(false)
            .build();
        more_row.add_prefix(&gtk::Image::from_icon_name("view-grid-symbolic"));
        more_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        {
            let hooks = hooks.clone();
            more_row.connect_activated(move |_| {
                let hook = hooks.borrow().show_advanced.clone();
                if let Some(hook) = hook {
                    hook();
                }
            });
        }
        Self {
            root,
            rows: RefCell::new(Vec::new()),
            more_row,
            hooks,
            guard: Rc::new(Cell::new(false)),
            sinks: Rc::new(RefCell::new(vec![("System Default".to_string(), None)])),
            titles_group: gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal),
            middle_group: gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal),
        }
    }

    /// Recreate the rows for the mixes Simple view shows.
    pub fn rebuild(&self, cfg: &Config) {
        for r in self.rows.borrow_mut().drain(..) {
            self.root.remove(&r.row);
        }
        if self.more_row.parent().is_some() {
            self.root.remove(&self.more_row);
        }
        let mut rows = Vec::new();
        for mix in cfg.simple_mixes() {
            let r = self.build_row(mix);
            self.root.append(&r.row);
            rows.push(r);
        }
        let hidden: Vec<&str> = cfg
            .mixes
            .iter()
            .filter(|m| !m.show_in_simple)
            .map(|m| m.name.as_str())
            .collect();
        self.more_row.set_visible(!hidden.is_empty());
        if !hidden.is_empty() {
            let title = match hidden.len() {
                1 => "1 More Mix".to_string(),
                n => format!("{n} More Mixes"),
            };
            self.more_row.set_title(&title);
            self.more_row.set_subtitle(&gtk::glib::markup_escape_text(&format!(
                "{} — shown in Advanced view",
                hidden.join(", ")
            )));
        }
        self.root.append(&self.more_row);
        *self.rows.borrow_mut() = rows;
        self.sync_devices(cfg);
        self.load_config(cfg);
    }

    fn build_row(&self, mix: &MixConfig) -> OutputRow {
        let id = mix.id;
        let hbox = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(12)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();

        let image = gtk::Image::from_icon_name(mix_icon(mix));
        image.add_css_class("dim-label");
        hbox.append(&image);

        let titles = gtk::Box::new(gtk::Orientation::Vertical, 2);
        titles.set_width_request(190);
        titles.set_valign(gtk::Align::Center);
        let title_label = gtk::Label::builder().label(&mix.name).xalign(0.0).build();
        title_label.add_css_class("heading");
        let subtitle = mix_subtitle(mix);
        let subtitle_label = gtk::Label::builder()
            .label(&subtitle)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(30)
            .tooltip_text(&subtitle)
            .build();
        subtitle_label.add_css_class("caption");
        subtitle_label.add_css_class("dim-label");
        titles.append(&title_label);
        titles.append(&subtitle_label);
        self.titles_group.add_widget(&titles);
        hbox.append(&titles);

        let device = mix.is_output().then(|| {
            let dd = gtk::DropDown::builder()
                .valign(gtk::Align::Center)
                .tooltip_text(format!("Device the {} is played on", mix.name))
                .build();
            dd.set_factory(Some(&label_factory(18, true)));
            dd.set_list_factory(Some(&label_factory(44, false)));
            let hooks = self.hooks.clone();
            let guard = self.guard.clone();
            let sinks = self.sinks.clone();
            dd.connect_selected_notify(move |dd| {
                if guard.get() {
                    return;
                }
                let device = sinks
                    .borrow()
                    .get(dd.selected() as usize)
                    .and_then(|(_, n)| n.clone());
                let hook = hooks.borrow().device.clone();
                if let Some(hook) = hook {
                    hook(id, device);
                }
            });
            dd
        });
        let middle: gtk::Widget = match &device {
            Some(dd) => dd.clone().upcast(),
            None => gtk::Box::new(gtk::Orientation::Horizontal, 0).upcast(),
        };
        middle.set_size_request(230, -1);
        self.middle_group.add_widget(&middle);
        hbox.append(&middle);

        let level = meter_pair();
        let scale = master_scale(id, &format!("{} master volume", mix.name));
        let mute = mute_button(super::mix_mute_icon(mix), &format!("Mute the {}", mix.name));
        let meters = gtk::Box::new(gtk::Orientation::Vertical, 6);
        meters.set_hexpand(true);
        meters.set_valign(gtk::Align::Center);
        meters.append(&level.root);
        meters.append(&scale);
        hbox.append(&meters);
        hbox.append(&mute);

        {
            let hooks = self.hooks.clone();
            let guard = self.guard.clone();
            scale.connect_value_changed(move |scale| {
                if guard.get() {
                    return;
                }
                let hook = hooks.borrow().volume.clone();
                if let Some(hook) = hook {
                    hook(id, scale.value());
                }
            });
        }
        {
            let hooks = self.hooks.clone();
            let guard = self.guard.clone();
            mute.connect_toggled(move |btn| {
                if guard.get() {
                    return;
                }
                let hook = hooks.borrow().mute.clone();
                if let Some(hook) = hook {
                    hook(id, btn.is_active());
                }
            });
        }
        let learn = {
            let hooks = self.hooks.clone();
            move || hooks.borrow().learn.clone()
        };
        attach_learn(&scale, learn.clone(), MidiTarget::MasterVolume { mix: id });
        attach_learn(&mute, learn, MidiTarget::MasterMute { mix: id });

        let row = gtk::ListBoxRow::builder()
            .activatable(false)
            .selectable(false)
            .child(&hbox)
            .build();
        OutputRow {
            mix: id,
            row,
            level,
            scale,
            mute,
            device,
            labels: RefCell::new(Vec::new()),
        }
    }

    /// Push master levels into the widgets without firing the handlers.
    pub fn load_config(&self, cfg: &Config) {
        self.guard.set(true);
        for r in self.rows.borrow().iter() {
            if let Some(m) = cfg.mix(r.mix) {
                r.scale.set_value(m.volume);
                r.mute.set_active(m.muted);
            }
        }
        self.guard.set(false);
    }

    pub fn set_levels(&self, mix: MixId, values: &[f64]) {
        if let Some(r) = self.rows.borrow().iter().find(|r| r.mix == mix) {
            r.level.set_levels(values);
        }
    }

    /// Refresh the device selectors against the sinks on the server.
    pub fn set_output_sinks(&self, items: &[(String, Option<String>)], cfg: &Config) {
        *self.sinks.borrow_mut() = items.to_vec();
        self.sync_devices(cfg);
    }

    fn sync_devices(&self, cfg: &Config) {
        let sinks = self.sinks.borrow();
        let labels: Vec<String> = sinks.iter().map(|(l, _)| l.clone()).collect();
        for r in self.rows.borrow().iter() {
            let Some(dd) = &r.device else {
                continue;
            };
            let current = match cfg.mix(r.mix).map(|m| &m.kind) {
                Some(MixKind::Output { device }) => device.clone(),
                _ => None,
            };
            let selected = sinks.iter().position(|(_, n)| *n == current).unwrap_or(0) as u32;
            if *r.labels.borrow() == labels && dd.selected() == selected {
                continue;
            }
            self.guard.set(true);
            let strs: Vec<&str> = labels.iter().map(String::as_str).collect();
            dd.set_model(Some(&gtk::StringList::new(&strs)));
            dd.set_selected(selected);
            self.guard.set(false);
            *r.labels.borrow_mut() = labels.clone();
        }
    }
}
