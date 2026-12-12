//! The New Mix / Edit Mix dialog.

use std::cell::RefCell;
use std::f64::consts::PI;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use crate::audio::MixId;
use crate::config::{parse_color, Config, MixKind, MAX_SIMPLE_MIXES, MIX_COLORS};

use super::outputs::SinkItems;

/// What the user asked for.
#[derive(Clone, Debug)]
pub struct MixRequest {
    pub name: String,
    pub color: String,
    pub kind: MixKind,
    /// New mixes only: copy every channel's send level from this mix.
    pub copy_from: Option<MixId>,
    /// New microphone mixes only: mute the channels capturing the app the
    /// mix is named after.
    pub echo_protection: bool,
    pub show_in_simple: bool,
}

pub struct MixDialogDeps {
    /// The mix being edited; `None` creates one.
    pub editing: Option<MixId>,
    /// Snapshot of the config the dialog is based on.
    pub config: Config,
    /// Output devices to choose from.
    pub sinks: SinkItems,
    /// Whether one more microphone mix can be created (Windows has a fixed
    /// number of virtual microphone endpoints).
    pub mic_available: bool,
    pub on_apply: Box<dyn Fn(MixRequest)>,
}

/// A round color choice. The selected one is drawn as a ring around a
/// smaller dot (like GNOME Settings' accent colors): a flat toggle button's
/// own checked background would hide behind the color.
fn swatch(hex: &str) -> gtk::ToggleButton {
    let rgb = parse_color(Some(hex)).unwrap_or((128, 128, 128));
    let area = gtk::DrawingArea::new();
    area.set_content_width(26);
    area.set_content_height(26);
    let btn = gtk::ToggleButton::builder()
        .child(&area)
        .valign(gtk::Align::Center)
        .tooltip_text(hex)
        .build();
    btn.add_css_class("flat");
    btn.add_css_class("circular");
    btn.add_css_class("mix-swatch");
    let weak = btn.downgrade();
    area.set_draw_func(move |_, cr, w, h| {
        let selected = weak.upgrade().is_some_and(|b| b.is_active());
        let (w, h) = (f64::from(w), f64::from(h));
        let (cx, cy, r) = (w / 2.0, h / 2.0, w.min(h) / 2.0);
        cr.set_source_rgb(
            f64::from(rgb.0) / 255.0,
            f64::from(rgb.1) / 255.0,
            f64::from(rgb.2) / 255.0,
        );
        if selected {
            cr.set_line_width(2.0);
            cr.arc(cx, cy, r - 1.0, 0.0, 2.0 * PI);
            let _ = cr.stroke();
            cr.arc(cx, cy, r - 5.0, 0.0, 2.0 * PI);
        } else {
            cr.arc(cx, cy, r - 2.0, 0.0, 2.0 * PI);
        }
        let _ = cr.fill();
    });
    btn.connect_toggled(move |_| area.queue_draw());
    btn
}

fn radio_row(title: &str, subtitle: &str, icon: &str, group: Option<&gtk::CheckButton>) -> (adw::ActionRow, gtk::CheckButton) {
    let check = gtk::CheckButton::builder().valign(gtk::Align::Center).build();
    if let Some(group) = group {
        check.set_group(Some(group));
    }
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle(subtitle)
        .activatable_widget(&check)
        .build();
    row.add_prefix(&check);
    row.add_suffix(&gtk::Image::from_icon_name(icon));
    (row, check)
}

/// Present the dialog.
pub fn open(parent: &impl IsA<gtk::Widget>, deps: MixDialogDeps) {
    let cfg = &deps.config;
    let editing = deps.editing.and_then(|id| cfg.mix(id)).cloned();
    let creating = editing.is_none();

    let dialog = adw::Dialog::builder()
        .title(if creating { "New Mix" } else { "Edit Mix" })
        .content_width(520)
        .build();
    let cancel = gtk::Button::with_label("Cancel");
    let apply = gtk::Button::builder()
        .label(if creating { "Create" } else { "Save" })
        .css_classes(["suggested-action"])
        .build();
    let header = adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build();
    header.pack_start(&cancel);
    header.pack_end(&apply);

    // ---- Name and color ----
    let name = adw::EntryRow::builder().title("Name").build();
    name.set_text(editing.as_ref().map_or("", |m| m.name.as_str()));
    let color_row = adw::ActionRow::builder().title("Color").build();
    let swatches = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    let chosen_color = Rc::new(RefCell::new(String::new()));
    let initial_color = editing
        .as_ref()
        .and_then(|m| m.color.clone())
        .or_else(|| {
            MIX_COLORS
                .iter()
                .find(|c| !cfg.mixes.iter().any(|m| m.color.as_deref() == Some(**c)))
                .map(|c| c.to_string())
        })
        .unwrap_or_else(|| MIX_COLORS[0].to_string());
    let mut first: Option<gtk::ToggleButton> = None;
    let mut colors: Vec<String> = MIX_COLORS.iter().map(|c| c.to_string()).collect();
    if !colors.contains(&initial_color) {
        colors.push(initial_color.clone());
    }
    for hex in colors {
        let btn = swatch(&hex);
        if let Some(first) = &first {
            btn.set_group(Some(first));
        } else {
            first = Some(btn.clone());
        }
        if hex == initial_color {
            btn.set_active(true);
            *chosen_color.borrow_mut() = hex.clone();
        }
        let chosen = chosen_color.clone();
        btn.connect_toggled(move |b| {
            if b.is_active() {
                *chosen.borrow_mut() = hex.clone();
            }
        });
        swatches.append(&btn);
    }
    color_row.add_suffix(&swatches);
    let basics = adw::PreferencesGroup::new();
    basics.add(&name);
    basics.add(&color_row);

    // ---- Output kind ----
    let (mic_row, mic_check) = radio_row(
        "Virtual Microphone",
        "",
        "audio-input-microphone-symbolic",
        None,
    );
    let (out_row, out_check) = radio_row(
        "Hardware Output",
        "Send to speakers, a second headset or a capture card",
        "audio-speakers-symbolic",
        Some(&mic_check),
    );
    let current_device = match editing.as_ref().map(|m| &m.kind) {
        Some(MixKind::Output { device }) => device.clone(),
        _ => None,
    };
    // A configured device that is unplugged right now stays a choice, so
    // saving other edits does not silently move the mix to the default.
    let mut sinks = deps.sinks.clone();
    if current_device.is_some() && !sinks.iter().any(|(_, n)| *n == current_device) {
        sinks.push(("Configured Device (Disconnected)".to_string(), current_device.clone()));
    }
    let labels: Vec<&str> = sinks.iter().map(|(l, _)| l.as_str()).collect();
    let device_row = adw::ComboRow::builder()
        .title("Device")
        .model(&gtk::StringList::new(&labels))
        .build();
    device_row.set_selected(
        sinks
            .iter()
            .position(|(_, n)| *n == current_device)
            .unwrap_or(0) as u32,
    );
    let is_output = editing.as_ref().is_some_and(|m| m.is_output());
    out_check.set_active(is_output);
    mic_check.set_active(!is_output);
    // Mixes that already are microphones keep their endpoint; only new
    // microphones need a free one.
    if !deps.mic_available && (creating || is_output) {
        mic_row.set_sensitive(false);
        mic_row.set_subtitle("Every virtual microphone is in use");
        if creating {
            out_check.set_active(true);
        }
    }
    if let Some(m) = &editing
        && m.permanent()
    {
        mic_row.set_sensitive(false);
        out_row.set_sensitive(false);
    }
    let output = adw::PreferencesGroup::builder().title("Output").build();
    output.add(&mic_row);
    output.add(&out_row);
    output.add(&device_row);
    {
        let device_row = device_row.clone();
        let sync = move |out: &gtk::CheckButton| device_row.set_visible(out.is_active());
        sync(&out_check);
        out_check.connect_toggled(sync);
    }

    // ---- Starting levels (new mixes) ----
    let copy_ids: Vec<Option<MixId>> = std::iter::once(None)
        .chain(cfg.mixes.iter().map(|m| Some(m.id)))
        .collect();
    let copy_labels: Vec<String> = std::iter::once("None — start muted".to_string())
        .chain(cfg.mixes.iter().map(|m| m.name.clone()))
        .collect();
    let copy_strs: Vec<&str> = copy_labels.iter().map(String::as_str).collect();
    let copy_row = adw::ComboRow::builder()
        .title("Copy Levels From")
        .subtitle("Every channel starts at the same level as in that mix")
        .model(&gtk::StringList::new(&copy_strs))
        .build();
    copy_row.set_selected(
        copy_ids
            .iter()
            .position(|id| *id == Some(MixId::STREAM))
            .unwrap_or(0) as u32,
    );
    let echo_row = adw::SwitchRow::builder()
        .title("Echo Protection")
        .active(true)
        .build();
    let levels = adw::PreferencesGroup::builder()
        .title("Starting Levels")
        .visible(creating)
        .build();
    levels.add(&copy_row);
    levels.add(&echo_row);

    // ---- Simple view ----
    let shown_elsewhere = cfg
        .mixes
        .iter()
        .filter(|m| m.show_in_simple && Some(m.id) != editing.as_ref().map(|e| e.id))
        .count();
    let simple_row = adw::SwitchRow::builder()
        .title("Show in Simple View")
        .active(editing.as_ref().is_some_and(|m| m.show_in_simple))
        .build();
    if editing.as_ref().is_some_and(|m| m.permanent()) {
        simple_row.set_sensitive(false);
        simple_row.set_subtitle("Monitor and Stream are always shown");
    } else if shown_elsewhere >= MAX_SIMPLE_MIXES {
        simple_row.set_sensitive(false);
        simple_row.set_active(false);
        simple_row.set_subtitle(&format!(
            "Simple view fits {MAX_SIMPLE_MIXES} mixes, and all of them are taken"
        ));
    } else {
        simple_row.set_subtitle(&format!(
            "Simple view fits up to {MAX_SIMPLE_MIXES} mixes. Monitor and Stream are shown already."
        ));
    }
    let simple = adw::PreferencesGroup::builder().title("Simple View").build();
    simple.add(&simple_row);

    // Live texts that depend on the name and kind.
    let refresh: Rc<dyn Fn()> = {
        let name = name.clone();
        let mic_row = mic_row.clone();
        let mic_check = mic_check.clone();
        let echo_row = echo_row.clone();
        let apply = apply.clone();
        let cfg = deps.config.clone();
        let mic_available = deps.mic_available || !creating && !is_output;
        // Linux has to recreate a renamed microphone (Windows renames its
        // endpoint in place); apps using it may fall back to another one.
        let old_mic = editing
            .as_ref()
            .filter(|m| cfg!(target_os = "linux") && !m.is_output())
            .map(|m| m.mic_description());
        Rc::new(move || {
            let text = name.text().trim().to_string();
            apply.set_sensitive(!text.is_empty());
            let probe = crate::config::MixConfig {
                name: if text.is_empty() { "New Mix".to_string() } else { text.clone() },
                ..crate::config::MixConfig::default()
            };
            if mic_available {
                let mut subtitle = format!(
                    "Appears as “{}” in Discord, OBS and other apps",
                    probe.mic_description()
                );
                if old_mic.as_ref().is_some_and(|old| *old != probe.mic_description()) {
                    subtitle.push_str(
                        ". Renaming recreates the microphone: apps using it may need to select it again.",
                    );
                }
                mic_row.set_subtitle(&glib::markup_escape_text(&subtitle));
            }
            let echo: Vec<String> = cfg
                .echo_channels(&text)
                .iter()
                .filter_map(|id| cfg.channel(*id).map(|c| c.name.clone()))
                .collect();
            let mic = mic_check.is_active();
            echo_row.set_visible(mic);
            echo_row.set_sensitive(!echo.is_empty());
            echo_row.set_subtitle(&glib::markup_escape_text(&if echo.is_empty() {
                "Mutes the channel capturing the app that uses this microphone. \
                 No channel captures an app named like this mix."
                    .to_string()
            } else {
                format!(
                    "Mutes the channel capturing the app that uses this microphone. \
                     {} will be muted in this mix.",
                    echo.join(", ")
                )
            }));
        })
    };
    refresh();
    {
        let refresh = refresh.clone();
        name.connect_changed(move |_| refresh());
    }
    {
        let refresh = refresh.clone();
        mic_check.connect_toggled(move |_| refresh());
    }

    let page = adw::PreferencesPage::new();
    page.add(&basics);
    page.add(&output);
    page.add(&levels);
    page.add(&simple);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&page));
    dialog.set_child(Some(&toolbar));
    dialog.set_default_widget(Some(&apply));
    name.set_activates_default(true);

    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| {
            dialog.close();
        });
    }
    {
        let dialog = dialog.clone();
        let on_apply = deps.on_apply;
        apply.connect_clicked(move |_| {
            let text = name.text().trim().to_string();
            if text.is_empty() {
                return;
            }
            let kind = if out_check.is_active() {
                MixKind::Output {
                    device: sinks
                        .get(device_row.selected() as usize)
                        .and_then(|(_, n)| n.clone()),
                }
            } else {
                MixKind::VirtualMic
            };
            let echo = echo_row.is_visible() && echo_row.is_sensitive() && echo_row.is_active();
            on_apply(MixRequest {
                name: text,
                color: chosen_color.borrow().clone(),
                kind,
                copy_from: copy_ids
                    .get(copy_row.selected() as usize)
                    .copied()
                    .flatten(),
                echo_protection: echo,
                show_in_simple: simple_row.is_active(),
            });
            dialog.close();
        });
    }
    dialog.present(Some(parent));
}
