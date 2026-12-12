//! Application preferences. For now: the latency of the PipeWire loopbacks
//! Crossfade routes through (Linux only — the Windows engine mixes
//! in-process with fixed buffers).

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;

use super::channel_settings::debounced;
use crate::audio::AudioManager;
use crate::config::{Config, LOW_LATENCY_MS, MAX_LOOPBACK_LATENCY_MS, MIN_LOOPBACK_LATENCY_MS};

pub struct PreferencesDeps {
    pub config: Rc<RefCell<Config>>,
    pub manager: AudioManager,
    /// Called after a setting was written into the config.
    pub on_changed: Rc<dyn Fn()>,
}

pub fn open(parent: &impl IsA<gtk::Widget>, deps: PreferencesDeps) -> adw::Dialog {
    let deps = Rc::new(deps);
    let (latency, low) = {
        let cfg = deps.config.borrow();
        (cfg.linux_audio.loopback_latency_ms, cfg.linux_audio.low_latency_monitoring)
    };
    // Changing either reloads loopbacks (a short dropout); wait until the
    // user settled on a value.
    let apply = {
        let deps = deps.clone();
        debounced(Duration::from_millis(500), move || deps.manager.apply_latency())
    };

    let dialog = adw::PreferencesDialog::builder()
        .title("Preferences")
        // Same width as Channel Settings; a little height so the short
        // page doesn't end flush against the dialog's bottom edge.
        .content_width(520)
        .content_height(360)
        .search_enabled(false)
        .build();
    let page = adw::PreferencesPage::new();
    let group = adw::PreferencesGroup::builder()
        .title("Latency")
        .description(
            "How long audio takes through Crossfade. Lower values respond \
             faster but can crackle on a busy system.",
        )
        .build();

    let latency_row = adw::SpinRow::with_range(
        f64::from(MIN_LOOPBACK_LATENCY_MS),
        f64::from(MAX_LOOPBACK_LATENCY_MS),
        1.0,
    );
    latency_row.set_title("Loopback Latency");
    latency_row.set_subtitle("In milliseconds, for every virtual connection (default 30)");
    latency_row.set_value(f64::from(latency));
    {
        let deps = deps.clone();
        let apply = apply.clone();
        latency_row.connect_value_notify(move |row| {
            deps.config.borrow_mut().linux_audio.loopback_latency_ms = row.value().round() as u32;
            apply();
            (deps.on_changed)();
        });
    }
    group.add(&latency_row);

    let low_row = adw::SwitchRow::builder()
        .title("Low-Latency Monitoring")
        .subtitle(format!(
            "Run everything you hear on hardware outputs at {LOW_LATENCY_MS} ms, \
             for monitoring your own voice"
        ))
        .active(low)
        .build();
    {
        let deps = deps.clone();
        low_row.connect_active_notify(move |row| {
            deps.config.borrow_mut().linux_audio.low_latency_monitoring = row.is_active();
            apply();
            (deps.on_changed)();
        });
    }
    group.add(&low_row);
    page.add(&group);
    dialog.add(&page);
    dialog.present(Some(parent));
    dialog.upcast()
}
