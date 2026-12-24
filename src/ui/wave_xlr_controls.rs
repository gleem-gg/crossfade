//! The Wave XLR dialog's "Device Settings" (Linux): switches for what only
//! the device's own USB protocol reaches (see `crate::wave::xlr`). Nothing
//! here is stored; the rows show what the device reports.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::glib;

use crate::wave::xlr::{self, Change, Session, Settings};

/// How often results of the USB worker are picked up.
const TICK: Duration = Duration::from_millis(100);

const DESCRIPTION: &str = "Set on the Wave XLR itself, which may reset them when it loses power.";

/// Start talking to the device, if a supported Wave XLR is connected.
pub fn connect() -> Option<Rc<RefCell<Session>>> {
    xlr::find().map(|_| Rc::new(RefCell::new(Session::start())))
}

/// The group. Until `dialog` closes, `on_state` gets everything the device
/// reports, for the volume rows above.
pub fn group(
    dialog: &adw::Dialog,
    session: &Rc<RefCell<Session>>,
    on_state: impl Fn(&Settings) + 'static,
) -> adw::PreferencesGroup {
    // Set while rows are moved to the device's state, so that isn't sent back.
    let syncing = Rc::new(Cell::new(false));

    let group = adw::PreferencesGroup::builder()
        .title("Device Settings")
        .description(DESCRIPTION)
        // Until the first answer there is nothing to show.
        .sensitive(false)
        .build();

    let switch = |title: &str, subtitle: &str, change: fn(bool) -> Change| {
        let row = adw::SwitchRow::builder().title(title).subtitle(subtitle).build();
        let (session, syncing) = (session.clone(), syncing.clone());
        row.connect_active_notify(move |r| {
            if !syncing.get() {
                session.borrow_mut().set(change(r.is_active()));
            }
        });
        group.add(&row);
        row
    };
    let mute = switch(
        "Mute",
        "Mutes the microphone itself, for every mix and app",
        Change::Muted,
    );
    let clipguard = switch("Clipguard", "Prevents distortion when you get loud", Change::Clipguard);
    let low_impedance = switch(
        "Low Impedance Headphones",
        "For sensitive headphones and in-ears",
        Change::LowImpedance,
    );

    let mix_row = adw::ActionRow::builder()
        .title("Headphone Mix")
        .subtitle(format_mix(0.0))
        .build();
    let mix = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 1.0);
    mix.set_draw_value(false);
    // A balance, not a level: no filled part.
    mix.set_has_origin(false);
    // With its icons as wide as the volume sliders.
    mix.set_width_request(156);
    mix.set_valign(gtk::Align::Center);
    mix.update_property(&[gtk::accessible::Property::Label("Headphone Mix")]);
    {
        let (session, syncing, row) = (session.clone(), syncing.clone(), mix_row.downgrade());
        mix.connect_value_changed(move |s| {
            if let Some(row) = row.upgrade() {
                row.set_subtitle(&format_mix(s.value()));
            }
            if !syncing.get() {
                session.borrow_mut().set(Change::MicMix(s.value()));
            }
        });
    }
    let side = |icon: &str, tooltip: &str| {
        let image = gtk::Image::from_icon_name(icon);
        image.set_tooltip_text(Some(tooltip));
        image
    };
    let mix_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    mix_box.append(&side("computer-symbolic", "Computer"));
    mix_box.append(&mix);
    mix_box.append(&side("audio-input-microphone-symbolic", "Microphone"));
    mix_row.add_suffix(&mix_box);
    group.add(&mix_row);

    let phantom = adw::SwitchRow::builder()
        .title("48V Phantom Power")
        .subtitle("Only for condenser microphones that need it")
        .build();
    {
        let (session, syncing) = (session.clone(), syncing.clone());
        phantom.connect_active_notify(move |row| {
            if syncing.get() {
                return;
            }
            if !row.is_active() {
                session.borrow_mut().set(Change::Phantom(false));
                return;
            }
            // Stay off until confirmed; the device's answer turns it on.
            syncing.set(true);
            row.set_active(false);
            syncing.set(false);
            let session = session.clone();
            confirm_phantom(row, move || session.borrow_mut().set(Change::Phantom(true)));
        });
    }
    group.add(&phantom);

    let timer = {
        let group = group.downgrade();
        let session = session.clone();
        glib::timeout_add_local(TICK, move || {
            let Some(group) = group.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let update = session.borrow().poll();
            match update {
                Some(Ok(now)) => {
                    on_state(&now);
                    syncing.set(true);
                    mute.set_active(now.muted);
                    clipguard.set_active(now.clipguard);
                    low_impedance.set_active(now.low_impedance);
                    mix.set_value(now.mic_mix);
                    phantom.set_active(now.phantom);
                    syncing.set(false);
                    group.set_description(Some(DESCRIPTION));
                    group.set_sensitive(true);
                }
                Some(Err(why)) => {
                    group.set_description(Some(&glib::markup_escape_text(&why)));
                    group.set_sensitive(false);
                }
                None => {}
            }
            glib::ControlFlow::Continue
        })
    };
    // Dropping the timer and the rows' handlers drops the session, which
    // ends its worker.
    let timer = Cell::new(Some(timer));
    dialog.connect_closed(move |_| {
        if let Some(timer) = timer.take() {
            timer.remove();
        }
    });
    group
}

fn format_mix(percent: f64) -> String {
    match percent.round() as i32 {
        0 => "Computer only".to_string(),
        100 => "Microphone only".to_string(),
        p => format!("{p}% microphone · {}% computer", 100 - p),
    }
}

fn confirm_phantom(parent: &impl IsA<gtk::Widget>, enable: impl Fn() + 'static) {
    let dialog = adw::AlertDialog::new(
        Some("Turn On Phantom Power?"),
        Some(
            "48V can damage ribbon microphones and other equipment not made for it. \
             Check your microphone’s manual and turn down your headphones first.",
        ),
    );
    dialog.add_responses(&[("cancel", "_Cancel"), ("enable", "_Turn On")]);
    dialog.set_response_appearance("enable", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.connect_response(Some("enable"), move |_, _| enable());
    dialog.present(Some(parent));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mix_reads_naturally() {
        assert_eq!(format_mix(0.2), "Computer only");
        assert_eq!(format_mix(30.0), "30% microphone · 70% computer");
        assert_eq!(format_mix(100.0), "Microphone only");
    }
}
