//! Application preferences: launch at login and, on Linux, the Elgato Wave
//! watchdog and the latency of the PipeWire loopbacks.

use std::cell::RefCell;
use std::rc::Rc;
#[cfg(target_os = "linux")]
use std::time::Duration;

use adw::prelude::*;

#[cfg(target_os = "linux")]
use super::channel_settings::debounced;
use crate::audio::AudioManager;
use crate::config::Config;
#[cfg(target_os = "linux")]
use crate::config::{LOW_LATENCY_MS, MAX_LOOPBACK_LATENCY_MS, MIN_LOOPBACK_LATENCY_MS};
use crate::platform;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct PreferencesDeps {
    pub config: Rc<RefCell<Config>>,
    pub manager: AudioManager,
    /// Called after a setting was written into the config.
    pub on_changed: Rc<dyn Fn()>,
}

pub fn open(parent: &impl IsA<gtk::Widget>, deps: PreferencesDeps) -> adw::Dialog {
    let deps = Rc::new(deps);
    let dialog = adw::PreferencesDialog::builder()
        .title("Preferences")
        // Same width as Channel Settings.
        .content_width(520)
        .search_enabled(false)
        .build();
    let page = adw::PreferencesPage::new();
    page.add(&general_group(&dialog));
    #[cfg(target_os = "linux")]
    {
        page.add(&wave_group(&deps));
        page.add(&latency_group(&deps));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = &deps;
    dialog.add(&page);
    dialog.present(Some(parent));
    dialog.upcast()
}

fn general_group(dialog: &adw::PreferencesDialog) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::new();
    let row = adw::SwitchRow::builder()
        .title("Start at Login")
        .subtitle("Crossfade starts in the background, with its window hidden")
        .active(platform::autostart_enabled())
        .build();
    let dialog = dialog.downgrade();
    row.connect_active_notify(move |row| {
        let enable = row.is_active();
        // Also true when a failed change is being taken back below.
        if enable == platform::autostart_enabled() {
            return;
        }
        if let Err(e) = platform::set_autostart(enable) {
            eprintln!("gleem-crossfade: could not update autostart entry: {e}");
            if let Some(dialog) = dialog.upgrade() {
                dialog.add_toast(adw::Toast::new("Could not change Start at Login"));
            }
            row.set_active(platform::autostart_enabled());
        }
    });
    group.add(&row);
    group
}

#[cfg(target_os = "linux")]
fn wave_group(deps: &Rc<PreferencesDeps>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title("Elgato Wave").build();
    let row = adw::SwitchRow::builder()
        .title("Restart Stuck Wave Automatically")
        .subtitle("When it stops passing audio. Otherwise Crossfade asks first.")
        .active(deps.config.borrow().wave_auto_restart)
        .build();
    let deps = deps.clone();
    row.connect_active_notify(move |row| {
        deps.config.borrow_mut().wave_auto_restart = row.is_active();
        (deps.on_changed)();
    });
    group.add(&row);
    group
}

/// The latency of the PipeWire loopbacks Crossfade routes through. Linux
/// only: the Windows engine mixes in-process with fixed buffers.
#[cfg(target_os = "linux")]
fn latency_group(deps: &Rc<PreferencesDeps>) -> adw::PreferencesGroup {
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
    group
}
