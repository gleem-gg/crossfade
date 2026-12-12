//! Per-channel settings: input conditioning (input channels, gain,
//! balance, polarity), the effects bypass, the lip-sync delay and what the
//! channel's meter shows.
//!
//! Every edit is written into the config right away and applied through
//! the audio manager; continuous controls (gain, balance, delay) coalesce
//! their server updates so dragging a slider never floods the server.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::glib;

use crate::audio::AudioManager;
use crate::config::{ChannelConfig, Config, InputMap, MAX_DELAY_MS, MAX_GAIN_DB, MeterTap};

pub struct ChannelSettingsDeps {
    pub config: Rc<RefCell<Config>>,
    pub manager: AudioManager,
    /// Called after a setting was written into the config (persist it,
    /// refresh the strip).
    pub on_changed: Rc<dyn Fn()>,
}

const INPUT_MAPS: [(InputMap, &str); 3] = [
    (InputMap::Stereo, "Stereo"),
    (InputMap::Left, "Left Only"),
    (InputMap::Right, "Right Only"),
];

const METER_TAPS: [(MeterTap, &str); 3] = [
    (MeterTap::Input, "Input"),
    (MeterTap::PostEffects, "After Effects"),
    (MeterTap::PostFader, "After Monitor Fader"),
];

/// Run `apply` once, `delay` after the first of a burst of calls.
fn coalesced(delay: Duration, apply: impl Fn() + 'static) -> Rc<dyn Fn()> {
    let pending = Rc::new(Cell::new(false));
    let apply = Rc::new(apply);
    Rc::new(move || {
        if pending.replace(true) {
            return;
        }
        let pending = pending.clone();
        let apply = apply.clone();
        glib::timeout_add_local_once(delay, move || {
            pending.set(false);
            apply();
        });
    })
}

/// Run `apply` once the calls stopped for `delay` (a held spin button
/// reloads the loopbacks once, not on every step).
pub fn debounced(delay: Duration, apply: impl Fn() + 'static) -> Rc<dyn Fn()> {
    let epoch = Rc::new(Cell::new(0u64));
    let apply = Rc::new(apply);
    Rc::new(move || {
        let mine = epoch.get() + 1;
        epoch.set(mine);
        let epoch = epoch.clone();
        let apply = apply.clone();
        glib::timeout_add_local_once(delay, move || {
            if epoch.get() == mine {
                apply();
            }
        });
    })
}

fn balance_text(b: f64) -> String {
    let pct = (b.abs() * 100.0).round();
    if pct == 0.0 {
        "Center".to_string()
    } else if b < 0.0 {
        format!("{pct:.0}% left")
    } else {
        format!("{pct:.0}% right")
    }
}

fn string_list(items: &[&str]) -> gtk::StringList {
    gtk::StringList::new(items)
}

pub fn open(parent: &impl IsA<gtk::Widget>, deps: ChannelSettingsDeps, id: u64) -> adw::Dialog {
    let deps = Rc::new(deps);
    let Some(ch) = deps.config.borrow().channel(id).cloned() else {
        let dialog = adw::Dialog::new();
        return dialog;
    };

    // Write a change into the channel's config; false if it is gone.
    let edit = {
        let deps = deps.clone();
        Rc::new(move |f: &dyn Fn(&mut ChannelConfig)| -> bool {
            let mut cfg = deps.config.borrow_mut();
            match cfg.channel_mut(id) {
                Some(c) => {
                    f(c);
                    true
                }
                None => false,
            }
        })
    };
    let conditioning = {
        let deps = deps.clone();
        coalesced(Duration::from_millis(40), move || {
            deps.manager.apply_conditioning(id);
        })
    };
    let latency = {
        let deps = deps.clone();
        debounced(Duration::from_millis(500), move || deps.manager.apply_latency())
    };

    let dialog = adw::PreferencesDialog::builder()
        .title(format!("{} Settings", ch.name.trim()))
        .content_width(520)
        .search_enabled(false)
        .build();
    let page = adw::PreferencesPage::new();

    // ---- Input -------------------------------------------------------------
    let input = adw::PreferencesGroup::builder()
        .title("Input")
        .description("Applied to the input before its effects and mixes")
        .build();

    let map_row = adw::ComboRow::builder()
        .title("Input Channels")
        .subtitle("Use one side of a stereo input on both sides, e.g. a microphone on input 1 of an audio interface")
        .model(&string_list(&INPUT_MAPS.map(|(_, l)| l)))
        .selected(INPUT_MAPS.iter().position(|(m, _)| *m == ch.input_map).unwrap_or(0) as u32)
        .build();
    {
        let edit = edit.clone();
        let deps = deps.clone();
        map_row.connect_selected_notify(move |row| {
            let map = INPUT_MAPS.get(row.selected() as usize).map_or(InputMap::Stereo, |(m, _)| *m);
            if edit(&|c| c.input_map = map) {
                // A different mapping rebuilds the chain: no coalescing.
                deps.manager.apply_conditioning(id);
                (deps.on_changed)();
            }
        });
    }
    input.add(&map_row);

    let gain_row = adw::SpinRow::with_range(-MAX_GAIN_DB, MAX_GAIN_DB, 0.5);
    gain_row.set_title("Gain");
    gain_row.set_subtitle("In dB");
    gain_row.set_digits(1);
    gain_row.set_value(ch.gain_db);
    {
        let edit = edit.clone();
        let deps = deps.clone();
        let conditioning = conditioning.clone();
        gain_row.connect_value_notify(move |row| {
            let v = row.value();
            if edit(&|c| c.gain_db = v) {
                conditioning();
                (deps.on_changed)();
            }
        });
    }
    input.add(&gain_row);

    let balance_row = adw::ActionRow::builder()
        .title("Balance")
        .subtitle(balance_text(ch.balance))
        .build();
    let balance = gtk::Scale::with_range(gtk::Orientation::Horizontal, -1.0, 1.0, 0.01);
    balance.set_draw_value(false);
    balance.set_width_request(200);
    balance.set_valign(gtk::Align::Center);
    balance.add_mark(0.0, gtk::PositionType::Bottom, None);
    balance.set_value(ch.balance);
    balance.update_property(&[gtk::accessible::Property::Label("Balance")]);
    {
        let edit = edit.clone();
        let deps = deps.clone();
        let conditioning = conditioning.clone();
        let row = balance_row.clone();
        balance.connect_value_changed(move |s| {
            // Snap to the center so "centered" is easy to hit exactly.
            let v = if s.value().abs() < 0.03 { 0.0 } else { s.value() };
            row.set_subtitle(&balance_text(v));
            if edit(&|c| c.balance = v) {
                conditioning();
                (deps.on_changed)();
            }
        });
    }
    balance_row.add_suffix(&balance);
    input.add(&balance_row);

    let phase_row = adw::SwitchRow::builder()
        .title("Invert Polarity")
        .subtitle("Flip the waveform (phase invert), e.g. for a microphone wired out of phase")
        .active(ch.invert_phase)
        .build();
    {
        let edit = edit.clone();
        let deps = deps.clone();
        phase_row.connect_active_notify(move |row| {
            let on = row.is_active();
            if edit(&|c| c.invert_phase = on) {
                deps.manager.apply_conditioning(id);
                (deps.on_changed)();
            }
        });
    }
    input.add(&phase_row);
    page.add(&input);

    // ---- Effects (Linux only: the chains run in PipeWire) -------------------
    if cfg!(target_os = "linux") {
        let fx = adw::PreferencesGroup::builder().title("Effects").build();
        let bypass_row = adw::SwitchRow::builder()
            .title("Bypass Effects")
            .subtitle("Pass the channel through without any of its effects; their settings are kept")
            .active(ch.effects_bypassed)
            .build();
        {
            let edit = edit.clone();
            let deps = deps.clone();
            bypass_row.connect_active_notify(move |row| {
                let on = row.is_active();
                if edit(&|c| c.effects_bypassed = on) {
                    deps.manager.rebuild_channel(id);
                    (deps.on_changed)();
                }
            });
        }
        fx.add(&bypass_row);
        page.add(&fx);
    }

    // ---- Lip sync -------------------------------------------------------------
    let sync = adw::PreferencesGroup::builder()
        .title("Lip Sync")
        .description("Delay the channel to line it up with a webcam’s video latency")
        .build();
    let delay_row = adw::SpinRow::with_range(0.0, f64::from(MAX_DELAY_MS), 10.0);
    delay_row.set_title("Delay");
    delay_row.set_subtitle("In milliseconds, in microphone mixes");
    delay_row.set_value(f64::from(ch.delay_ms));
    {
        let edit = edit.clone();
        let deps = deps.clone();
        let latency = latency.clone();
        delay_row.connect_value_notify(move |row| {
            let v = row.value().round() as u32;
            if edit(&|c| c.delay_ms = v) {
                latency();
                (deps.on_changed)();
            }
        });
    }
    sync.add(&delay_row);
    let outputs_row = adw::SwitchRow::builder()
        .title("Delay Output Mixes Too")
        .subtitle("Also delay what you hear; speaking over a delayed monitor is hard")
        .active(ch.delay_output_mixes)
        .build();
    {
        let edit = edit.clone();
        let deps = deps.clone();
        let latency = latency.clone();
        outputs_row.connect_active_notify(move |row| {
            let on = row.is_active();
            if edit(&|c| c.delay_output_mixes = on) {
                latency();
                (deps.on_changed)();
            }
        });
    }
    sync.add(&outputs_row);
    page.add(&sync);

    // ---- Meter ------------------------------------------------------------------
    let meter = adw::PreferencesGroup::builder().title("Level Meter").build();
    let tap_row = adw::ComboRow::builder()
        .title("Meter Shows")
        .subtitle("Where the channel’s level is measured")
        .model(&string_list(&METER_TAPS.map(|(_, l)| l)))
        .selected(METER_TAPS.iter().position(|(t, _)| *t == ch.meter_tap).unwrap_or(1) as u32)
        .build();
    {
        let edit = edit.clone();
        let deps = deps.clone();
        tap_row.connect_selected_notify(move |row| {
            let tap = METER_TAPS
                .get(row.selected() as usize)
                .map_or(MeterTap::PostEffects, |(t, _)| *t);
            if edit(&|c| c.meter_tap = tap) {
                deps.manager.apply_meter_tap(id);
                (deps.on_changed)();
            }
        });
    }
    meter.add(&tap_row);
    page.add(&meter);

    dialog.add(&page);
    dialog.present(Some(parent));
    dialog.upcast()
}
