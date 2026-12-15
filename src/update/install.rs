//! Runs the installer (Inno Setup) of a waiting update.
//!
//! The app does not quit for it. Setup asks it to once it got as far as
//! replacing files (`--quit`, see the .iss), so declining Windows' admin
//! prompt leaves everything running, and then starts the new version.
//!
//! The same file in Gleem Crossfade and Demilune; keep them
//! identical.

use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::process::{Child, Command};

use super::core::{Error, Product, Store};

/// `FILE_SHARE_READ`: others may read and run the file, not write, rename
/// or delete it.
const SHARE_READ: u32 = 1;

/// How the new version starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relaunch {
    Window,
    /// In the background, as at login.
    Hidden,
}

/// A running setup.
pub struct Setup {
    child: Child,
    /// Keeps the checked file the file that runs, in particular while the
    /// admin prompt is open.
    _file: File,
}

impl Setup {
    /// Checks the waiting update once more and starts its installer.
    pub fn start(product: &Product, store: &Store, relaunch: Relaunch) -> Result<Self, Error> {
        let (release, path) = store
            .pending(product)?
            .ok_or_else(|| Error::Io("no update is waiting".into()))?;
        let mut file = OpenOptions::new()
            .read(true)
            .share_mode(SHARE_READ)
            .open(&path)?;
        Store::check_installer(&release, &mut file)?;
        store.begin()?;
        let (quiet, relaunch) = match relaunch {
            // With a progress window: the app is about to disappear for a
            // few seconds, and someone is looking.
            Relaunch::Window => ("/SILENT", "/RELAUNCH=window"),
            Relaunch::Hidden => ("/VERYSILENT", "/RELAUNCH=hidden"),
        };
        let child = Command::new(&path)
            .args([quiet, "/SUPPRESSMSGBOXES", "/NORESTART", relaunch])
            .spawn();
        match child {
            Ok(child) => Ok(Self { child, _file: file }),
            Err(e) => {
                let _ = store.abort();
                Err(e.into())
            }
        }
    }

    /// Whether setup ended. While this app still runs, that means it did
    /// not install anything.
    pub fn ended(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => false,
            Ok(Some(status)) => {
                super::log(&format!("setup ended without updating: {status}"));
                true
            }
            Err(e) => {
                super::log(&format!("setup: {e}"));
                true
            }
        }
    }
}

/// Whether this is an installed copy, which setup can update, and not a
/// build running from `target\`: the uninstaller is next to `bin\`.
pub fn installed() -> bool {
    std::env::current_exe().is_ok_and(|exe| {
        exe.parent()
            .and_then(|bin| bin.parent())
            .is_some_and(|app| app.join("unins000.exe").is_file())
    })
}
