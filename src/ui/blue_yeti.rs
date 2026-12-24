//! Blue Yeti settings: gain, hardware mute, sidetone and headphone volume
//! (see `crate::yeti`). The sidetone is stored and re-applied whenever the
//! mic appears; the audio server remembers the two volumes by itself.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::glib;

use crate::audio::AudioManager;
use crate::config::Config;
use crate::yeti::{self, Controls};

/// How often the open dialog picks up changes made on the mic itself.
const POLL: Duration = Duration::from_millis(500);

pub struct YetiDeps {
    pub config: Rc<RefCell<Config>>,
    pub manager: AudioManager,
    /// Called after the sidetone settings were written into the config.
    pub on_changed: Rc<dyn Fn()>,
}

fn report(what: &str, r: alsa::Result<()>) {
    if let Err(e) = r {
        eprintln!("gleem-crossfade: could not set the Blue Yeti's {what}: {e}");
    }
}

fn format_db(db: f64) -> String {
    // Avoid "-0.0 dB".
    let db = if db.abs() < 0.05 { 0.0 } else { db };
    if db > 0.0 { format!("+{db:.1} dB") } else { format!("{db:.1} dB") }
}

/// The audio server's volume percentage, with the hardware gain it stands
/// for when the top of the range is known (cubic taper, 100 % = maximum).
fn format_volume(percent: f64, max_db: Option<f64>) -> String {
    match max_db {
        Some(max) if percent > 0.0 => format!(
            "{percent:.0}% · {}",
            format_db(max + 60.0 * (percent / 100.0).log10())
        ),
        _ => format!("{percent:.0}%"),
    }
}

/// A row with a slider whose subtitle shows the formatted value.
fn slider_row(
    title: &str,
    (min, max, step): (f64, f64, f64),
    initial: f64,
    format: impl Fn(f64) -> String + 'static,
) -> (adw::ActionRow, gtk::Scale) {
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle(format(initial))
        .use_markup(false)
        .build();
    let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, min, max, step);
    scale.set_draw_value(false);
    scale.set_width_request(200);
    scale.set_valign(gtk::Align::Center);
    scale.set_value(initial);
    scale.update_property(&[gtk::accessible::Property::Label(title)]);
    {
        let row = row.downgrade();
        scale.connect_value_changed(move |s| {
            if let Some(row) = row.upgrade() {
                row.set_subtitle(&format(s.value()));
            }
        });
    }
    row.add_suffix(&scale);
    (row, scale)
}

fn missing_page() -> adw::StatusPage {
    let page = adw::StatusPage::builder()
        .icon_name("audio-input-microphone-symbolic")
        .title("No Blue Yeti Detected")
        .description("Connect a Blue Yeti microphone and open this dialog again.")
        .build();
    page.set_size_request(-1, 320);
    page
}

pub fn open(parent: &impl IsA<gtk::Widget>, deps: YetiDeps) {
    let dialog = adw::Dialog::builder()
        .title("Blue Yeti")
        .content_width(480)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    dialog.set_child(Some(&toolbar));

    let found = yeti::find().and_then(|y| match Controls::open(&y) {
        Ok(c) => Some((y, Rc::new(c))),
        Err(e) => {
            eprintln!("gleem-crossfade: could not open the Blue Yeti's mixer: {e}");
            None
        }
    });
    let Some((mic, controls)) = found else {
        toolbar.set_content(Some(&missing_page()));
        dialog.present(Some(parent));
        return;
    };

    let deps = Rc::new(deps);
    let state = controls.state();
    // Set while the poll below moves widgets, so that isn't written back.
    let syncing = Rc::new(Cell::new(false));

    let content = gtk::Box::new(gtk::Orientation::Vertical, 18);
    content.set_margin_top(12);
    content.set_margin_bottom(24);
    content.set_margin_start(16);
    content.set_margin_end(16);

    // ---- Microphone ----------------------------------------------------------
    let group = adw::PreferencesGroup::builder()
        .title("Microphone")
        .description("The polar pattern can only be changed with the knob on the microphone.")
        .build();
    if let Some(src) = deps
        .manager
        .sources()
        .into_iter()
        .find(|s| !s.is_monitor && mic.owns(&s.name))
    {
        let max = controls.max_gain_db();
        let (row, scale) = slider_row(
            "Gain",
            (0.0, 100.0, 1.0),
            src.volume.clamp(0.0, 100.0),
            move |v| format_volume(v, max),
        );
        let deps = deps.clone();
        scale.connect_value_changed(move |s| deps.manager.set_source_volume(&src.name, s.value()));
        group.add(&row);
    }
    let mute_row = state.muted.map(|muted| {
        let row = adw::SwitchRow::builder()
            .title("Mute")
            .subtitle("Mutes the microphone itself, for every mix and app")
            .active(muted)
            .build();
        let (controls, syncing) = (controls.clone(), syncing.clone());
        row.connect_active_notify(move |r| {
            if !syncing.get() {
                report("mute", controls.set_muted(r.is_active()));
            }
        });
        group.add(&row);
        row
    });
    content.append(&group);

    // ---- Sidetone ------------------------------------------------------------
    let sidetone_row = state.sidetone.map(|on| {
        let row = adw::SwitchRow::builder()
            .title("Hear Yourself")
            .subtitle("Plays your voice in the microphone’s headphone jack")
            .active(on)
            .build();
        let (controls, syncing, deps) = (controls.clone(), syncing.clone(), deps.clone());
        row.connect_active_notify(move |r| {
            if syncing.get() {
                return;
            }
            report("sidetone", controls.set_sidetone(r.is_active()));
            deps.config.borrow_mut().blue_yeti.sidetone = Some(r.is_active());
            (deps.on_changed)();
        });
        row
    });
    let level = state
        .sidetone_db
        .zip(controls.sidetone_range())
        .map(|(db, (min, max))| {
            let (row, scale) = slider_row("Level", (min, max, 0.5), db, format_db);
            let (controls, syncing, deps) = (controls.clone(), syncing.clone(), deps.clone());
            scale.connect_value_changed(move |s| {
                if syncing.get() {
                    return;
                }
                report("sidetone level", controls.set_sidetone_db(s.value()));
                deps.config.borrow_mut().blue_yeti.sidetone_db = Some(s.value());
                (deps.on_changed)();
            });
            (row, scale)
        });
    if sidetone_row.is_some() || level.is_some() {
        let group = adw::PreferencesGroup::builder()
            .title("Sidetone")
            .description("Applied again whenever the microphone is connected.")
            .build();
        if let Some(row) = &sidetone_row {
            group.add(row);
        }
        if let Some((row, _)) = &level {
            if let Some(switch) = &sidetone_row {
                switch.bind_property("active", row, "sensitive").sync_create().build();
            }
            group.add(row);
        }
        content.append(&group);
    }

    // ---- Headphones ----------------------------------------------------------
    if let Some(sink) = deps.manager.output_sinks().into_iter().find(|s| mic.owns(&s.name)) {
        let group = adw::PreferencesGroup::builder().title("Headphone Jack").build();
        let (row, scale) = slider_row(
            "Volume",
            (0.0, 100.0, 1.0),
            sink.volume.clamp(0.0, 100.0),
            |v| format_volume(v, None),
        );
        let deps = deps.clone();
        scale.connect_value_changed(move |s| deps.manager.set_sink_volume(&sink.name, s.value()));
        group.add(&row);
        content.append(&group);
    }

    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .child(&content)
        .build();
    toolbar.set_content(Some(&scroller));

    // Follow the mic's own buttons while the dialog is open.
    let poll = {
        let toolbar = toolbar.downgrade();
        glib::timeout_add_local(POLL, move || {
            let Some(toolbar) = toolbar.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if controls.refresh().is_err() || yeti::find().as_ref() != Some(&mic) {
                toolbar.set_content(Some(&missing_page()));
                return glib::ControlFlow::Break;
            }
            let now = controls.state();
            syncing.set(true);
            if let (Some(row), Some(muted)) = (&mute_row, now.muted) {
                row.set_active(muted);
            }
            if let (Some(row), Some(on)) = (&sidetone_row, now.sidetone) {
                row.set_active(on);
            }
            // The mic rounds levels to its own steps (about 1.5 dB); only
            // follow real changes, or the slider would jump under the user.
            if let (Some((_, scale)), Some(db)) = (&level, now.sidetone_db)
                && (scale.value() - db).abs() > 2.0
            {
                scale.set_value(db);
            }
            syncing.set(false);
            glib::ControlFlow::Continue
        })
    };
    let poll = Cell::new(Some(poll));
    dialog.connect_closed(move |_| {
        // Already gone if the mic was unplugged; removing it again panics.
        if let Some(id) = poll.take()
            && let Some(source) = glib::MainContext::default().find_source_by_id(&id)
        {
            source.destroy();
        }
    });
    dialog.present(Some(parent));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_read_naturally() {
        assert_eq!(format_db(-0.01), "0.0 dB");
        assert_eq!(format_db(12.0), "+12.0 dB");
        assert_eq!(format_db(-17.62), "-17.6 dB");
        assert_eq!(format_volume(100.0, Some(21.0)), "100% · +21.0 dB");
        assert_eq!(format_volume(0.0, Some(21.0)), "0%");
        assert_eq!(format_volume(40.0, None), "40%");
    }
}
