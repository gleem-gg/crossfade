//! Updates on Windows, where no package manager brings them: looks for new
//! versions on get.gleem.gg, downloads them in the background and installs
//! them with the installer when asked. Never by itself: setup needs an
//! administrator (the driver), and audio must not stop in the middle of a
//! stream.
//!
//! `core.rs`, `service.rs`, `install.rs` and `ui.rs` are the same in
//! Gleem Demilune; this file is what differs.

// Demilune, which also installs updates at its start, uses all of it.
#[allow(dead_code)]
mod core;
#[cfg(windows)]
mod install;
#[cfg(windows)]
mod service;
#[cfg(windows)]
mod ui;

#[cfg(windows)]
pub use self::ui::Updates;

#[cfg(windows)]
pub use app::*;

/// What only the running app needs.
#[cfg(windows)]
mod app {
    use std::rc::Rc;
    use std::sync::Arc;

    use gtk::glib;
    use semver::Version;

    use super::Updates;
    use super::core::{Product, Store};

    pub const APP_NAME: &str = "Gleem Crossfade";

    pub const PRODUCT: Product = Product {
        // Another server and key can be built in to test updates
        // (packaging/windows/README.md); a release never has them.
        base_url: match option_env!("GLEEM_UPDATE_URL") {
            Some(url) => url,
            None => "https://get.gleem.gg",
        },
        path: "crossfade",
        installer: "GleemCrossfade",
        suffix: "-setup.exe",
        // build-installer.ps1 passes in packaging/minisign2.pub and
        // minisign2-nightly.pub. Without a key nothing is trusted, so a
        // build without one never updates.
        release_key: match option_env!("GLEEM_UPDATE_KEY") {
            Some(key) => key,
            None => "",
        },
        nightly_key: option_env!("GLEEM_NIGHTLY_KEY"),
    };

    /// Crossfade is not translated; Demilune marks its strings like this.
    pub fn tr(s: &str) -> &str {
        s
    }

    pub fn log(message: &str) {
        eprintln!("gleem-crossfade: {message}");
    }

    /// This build's version; a nightly's is not Cargo.toml's
    /// (packaging/windows/build-installer.ps1 sets it).
    pub fn current() -> Version {
        option_env!("GLEEM_BUILD_VERSION")
            .and_then(|v| Version::parse(v).ok())
            .or_else(|| Version::parse(env!("CARGO_PKG_VERSION")).ok())
            .unwrap_or_else(|| Version::new(0, 0, 0))
    }

    pub fn user_agent() -> String {
        format!("GleemCrossfade/{} (windows)", current())
    }

    /// Starts looking for updates. Put [`Updates::banner`] into the window.
    pub fn start(toasts: &adw::ToastOverlay) -> Rc<Updates> {
        // %LOCALAPPDATA%, next to the configuration's folder, not in it.
        let dir = glib::user_data_dir().join(APP_NAME).join("updates");
        let store = Arc::new(Store::new(dir));
        let current = current();
        let outcome = store.settle(&current);
        // Setup always asks for an administrator, so it only runs on a click.
        Updates::start(toasts, store, current, true, outcome)
    }
}

#[cfg(test)]
mod tests;
