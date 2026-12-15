//! What the user sees of updates: a banner once one is ready, the "Updates"
//! dialog, and a toast after the new version started. Main thread only.
//!
//! The same file in Gleem Crossfade and Demilune; keep them
//! identical.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use adw::prelude::*;
use gtk::glib;
use semver::Version;

use super::core::{Error, Outcome, Store};
use super::install::{self, Relaunch, Setup};
use super::service::{Event, Service};
use super::{log, tr, APP_NAME, PRODUCT};

/// Setup answers within seconds, or waits for the user at the admin prompt.
const POLL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    Idle,
    Checking,
    Downloading(Version),
    UpToDate,
    Ready(Version),
    /// Setup runs; it asks this app to quit when it is ready to.
    Installing(Version),
    Failed(String),
}

pub struct Updates {
    current: Version,
    store: Arc<Store>,
    service: RefCell<Option<Service>>,
    status: RefCell<Status>,
    /// A waiting update, whatever else `status` has to say.
    ready: RefCell<Option<Version>>,
    setup: RefCell<Option<Setup>>,
    banner: adw::Banner,
    toasts: adw::ToastOverlay,
    /// Windows asks for an administrator before setup runs.
    elevates: bool,
    /// Whether this copy can be updated at all (see [`install::installed`]).
    enabled: bool,
    dialog: RefCell<Option<Dialog>>,
    /// A switch is being put back, which is not the user's doing.
    syncing: Cell<bool>,
}

struct Dialog {
    dialog: adw::PreferencesDialog,
    status: adw::ActionRow,
    spinner: adw::Spinner,
    button: gtk::Button,
}

impl Updates {
    /// Starts looking for updates. Put [`Updates::banner`] under the header
    /// bar. `outcome` is what [`Store::settle`] said at the start.
    pub fn start(
        toasts: &adw::ToastOverlay,
        store: Arc<Store>,
        current: Version,
        elevates: bool,
        outcome: Option<Outcome>,
    ) -> Rc<Self> {
        let enabled = install::installed() && !PRODUCT.release_key.is_empty();
        let waiting = match store.pending(&PRODUCT) {
            Ok(waiting) => waiting.map(|(release, _)| release.version),
            Err(e) => {
                log(&format!("waiting update: {e}"));
                None
            }
        };
        let updates = Rc::new(Self {
            current: current.clone(),
            store: store.clone(),
            service: RefCell::new(None),
            status: RefCell::new(match &waiting {
                Some(version) => Status::Ready(version.clone()),
                None => Status::Idle,
            }),
            ready: RefCell::new(waiting),
            setup: RefCell::new(None),
            banner: adw::Banner::builder()
                .button_label(tr("Restart to Update"))
                .build(),
            toasts: toasts.clone(),
            elevates,
            enabled,
            dialog: RefCell::new(None),
            syncing: Cell::new(false),
        });
        let weak = Rc::downgrade(&updates);
        updates.banner.connect_button_clicked(move |_| {
            if let Some(updates) = weak.upgrade() {
                updates.install();
            }
        });
        if let Some(outcome) = outcome {
            updates.announce(&outcome);
        }
        if enabled {
            updates.watch(current, store);
        }
        updates.refresh();
        updates
    }

    pub fn banner(&self) -> &adw::Banner {
        &self.banner
    }

    /// The version that waits for a restart.
    pub fn ready(&self) -> Option<Version> {
        self.ready.borrow().clone()
    }

    /// Runs the service and brings its events to this thread.
    fn watch(self: &Rc<Self>, current: Version, store: Arc<Store>) {
        // The events cross threads, the widgets cannot: look the object up
        // again on the main thread.
        thread_local! {
            static UPDATES: RefCell<Weak<Updates>> = const { RefCell::new(Weak::new()) };
        }
        UPDATES.with(|u| *u.borrow_mut() = Rc::downgrade(self));
        let context = glib::MainContext::default();
        let notify = move |event: Event| {
            context.invoke(move || {
                if let Some(updates) = UPDATES.with(|u| u.borrow().upgrade()) {
                    updates.on_event(event);
                }
            });
        };
        let service = Service::start(PRODUCT, current, super::user_agent(), store, notify);
        *self.service.borrow_mut() = Some(service);
    }

    fn check(&self) {
        if let Some(service) = self.service.borrow().as_ref() {
            service.check();
        }
    }

    fn on_event(&self, event: Event) {
        // Setup is running: nothing the service says matters any more.
        if self.setup.borrow().is_some() {
            return;
        }
        let status = match event {
            Event::Checking => Status::Checking,
            Event::Downloading(version) => {
                // Unless it is the one that waits already, that one is gone.
                if self.ready().as_ref() != Some(&version) {
                    *self.ready.borrow_mut() = None;
                }
                Status::Downloading(version)
            }
            Event::Ready(version) => {
                *self.ready.borrow_mut() = Some(version.clone());
                Status::Ready(version)
            }
            Event::UpToDate => self.resting(Status::UpToDate),
            Event::Quiet => self.resting(Status::Idle),
            Event::Failed(e) => Status::Failed(explain(&e).to_owned()),
        };
        *self.status.borrow_mut() = status;
        self.refresh();
    }

    /// A waiting update says more than `otherwise`.
    fn resting(&self, otherwise: Status) -> Status {
        self.ready().map_or(otherwise, Status::Ready)
    }

    fn toast(&self, title: &str) {
        let toast = adw::Toast::new(title);
        if self.toasts.is_mapped() {
            self.toasts.add_toast(toast);
            return;
        }
        // Started hidden: say it when the window opens.
        let toast = Cell::new(Some(toast));
        self.toasts.connect_map(move |toasts| {
            if let Some(toast) = toast.take() {
                toasts.add_toast(toast);
            }
        });
    }

    fn announce(&self, outcome: &Outcome) {
        match outcome {
            Outcome::Updated(version) => {
                self.toast(
                    &tr("Updated to version {version}").replace("{version}", &version.to_string()),
                );
            }
            Outcome::Failed(version) => {
                log(&format!("the update to {version} was not installed"));
                self.toast(tr("The last update could not be installed"));
            }
        }
    }

    /// Starts setup for the waiting update. It quits this app itself.
    pub fn install(self: &Rc<Self>) {
        let Some(version) = self.ready() else {
            return;
        };
        if self.setup.borrow().is_some() {
            return;
        }
        // The window comes back if it is open now.
        let relaunch = if self.banner.root().is_some_and(|root| root.is_visible()) {
            Relaunch::Window
        } else {
            Relaunch::Hidden
        };
        match Setup::start(&PRODUCT, &self.store, relaunch) {
            Ok(setup) => *self.setup.borrow_mut() = Some(setup),
            Err(e) => {
                log(&format!("update {version}: {e}"));
                // Whatever is wrong with it, a fresh download is the cure.
                let _ = self.store.update(|state| state.pending = None);
                *self.ready.borrow_mut() = None;
                *self.status.borrow_mut() = Status::Failed(
                    tr("The update is damaged. Check again to download it once more.").to_owned(),
                );
                self.refresh();
                self.toast(tr("The update could not be installed"));
                return;
            }
        }
        *self.status.borrow_mut() = Status::Installing(version);
        self.refresh();

        let weak = Rc::downgrade(self);
        glib::timeout_add_local(POLL, move || {
            let Some(updates) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let ended = updates.setup.borrow_mut().as_mut().is_none_or(Setup::ended);
            if !ended {
                return glib::ControlFlow::Continue;
            }
            // Still here, so it was declined or failed early.
            *updates.setup.borrow_mut() = None;
            if let Err(e) = updates.store.abort() {
                log(&format!("updates: {e}"));
            }
            *updates.status.borrow_mut() = updates.resting(Status::Idle);
            updates.refresh();
            updates.toast(tr("The update was not installed"));
            glib::ControlFlow::Break
        });
    }

    fn refresh(&self) {
        let status = self.status.borrow().clone();
        let installing = matches!(status, Status::Installing(_));
        let ready = self.ready();
        if let Some(version) = &ready {
            self.banner.set_title(
                &tr("{app} {version} is ready")
                    .replace("{app}", APP_NAME)
                    .replace("{version}", &version.to_string()),
            );
        }
        self.banner.set_revealed(ready.is_some() && !installing);

        let dialog = self.dialog.borrow();
        let Some(dialog) = dialog.as_ref() else {
            return;
        };
        let text = |template: &str, version: &Version| {
            tr(template).replace("{version}", &version.to_string())
        };
        let subtitle = match &status {
            _ if !self.enabled => tr("This copy was not installed with the installer").to_owned(),
            Status::Idle => String::new(),
            Status::Checking => tr("Checking for updates…").to_owned(),
            Status::Downloading(version) => text("Downloading version {version}…", version),
            Status::UpToDate => tr("This is the newest version").to_owned(),
            Status::Ready(version) => text("Version {version} is ready to install", version),
            Status::Installing(version) => text("Installing version {version}…", version),
            Status::Failed(why) => why.clone(),
        };
        dialog.status.set_subtitle(&subtitle);
        let busy = matches!(
            status,
            Status::Checking | Status::Downloading(_) | Status::Installing(_)
        );
        dialog.spinner.set_visible(busy);
        dialog.button.set_visible(self.enabled && !busy);
        let restart = matches!(status, Status::Ready(_));
        dialog.button.set_label(if restart {
            tr("Restart to Update")
        } else {
            tr("Check Now")
        });
        if restart {
            dialog.button.add_css_class("suggested-action");
        } else {
            dialog.button.remove_css_class("suggested-action");
        }
    }

    /// The "Updates" dialog.
    pub fn open(self: &Rc<Self>, parent: &impl IsA<gtk::Widget>) {
        let state = self.store.state();
        let page = adw::PreferencesPage::new();

        let version = adw::PreferencesGroup::new();
        let status = adw::ActionRow::builder()
            .title(format!("{APP_NAME} {}", self.current))
            .build();
        let spinner = adw::Spinner::builder().valign(gtk::Align::Center).build();
        let button = gtk::Button::builder().valign(gtk::Align::Center).build();
        status.add_suffix(&spinner);
        status.add_suffix(&button);
        version.add(&status);
        page.add(&version);

        let settings = adw::PreferencesGroup::new();
        let automatic = adw::SwitchRow::builder()
            .title(tr("Automatic Updates"))
            .subtitle(if self.elevates {
                tr("Downloads new versions in the background. You choose when to install them.")
            } else {
                tr("Downloads new versions in the background and installs them at the next start")
            })
            .active(state.automatic)
            .sensitive(self.enabled)
            .build();
        settings.add(&automatic);
        let nightly = adw::SwitchRow::builder()
            .title(tr("Nightly Builds"))
            .subtitle(tr(
                "The latest changes every night, before they are released. Expect bugs.",
            ))
            .active(state.nightly.unwrap_or(!self.current.pre.is_empty()))
            .visible(PRODUCT.nightly_key.is_some())
            .sensitive(self.enabled)
            .build();
        settings.add(&nightly);
        page.add(&settings);

        let dialog = adw::PreferencesDialog::builder()
            .title(tr("Updates"))
            .content_width(520)
            .search_enabled(false)
            .build();
        dialog.add(&page);

        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            let Some(updates) = weak.upgrade() else {
                return;
            };
            let ready = matches!(*updates.status.borrow(), Status::Ready(_));
            if ready {
                updates.install();
            } else {
                updates.check();
            }
        });
        let weak = Rc::downgrade(self);
        automatic.connect_active_notify(move |row| {
            if let Some(updates) = weak.upgrade() {
                let on = row.is_active();
                updates.saved(row, updates.store.update(|state| state.automatic = on));
            }
        });
        let weak = Rc::downgrade(self);
        nightly.connect_active_notify(move |row| {
            let Some(updates) = weak.upgrade() else {
                return;
            };
            if !updates.saved(row, updates.store.set_nightly(row.is_active())) {
                return;
            }
            // Turning them off dropped a nightly that was waiting.
            if updates.store.state().pending.is_none() {
                *updates.ready.borrow_mut() = None;
            }
            updates.check();
        });
        let weak = Rc::downgrade(self);
        dialog.connect_closed(move |_| {
            if let Some(updates) = weak.upgrade() {
                *updates.dialog.borrow_mut() = None;
            }
        });
        *self.dialog.borrow_mut() = Some(Dialog {
            dialog: dialog.clone(),
            status,
            spinner,
            button,
        });
        self.refresh();
        dialog.present(Some(parent));
    }

    /// Puts the switch back if the setting could not be saved.
    fn saved(&self, row: &adw::SwitchRow, result: Result<(), Error>) -> bool {
        if self.syncing.get() {
            return false;
        }
        let Err(e) = result else {
            return true;
        };
        log(&format!("update settings: {e}"));
        self.syncing.set(true);
        row.set_active(!row.is_active());
        self.syncing.set(false);
        if let Some(dialog) = self.dialog.borrow().as_ref() {
            dialog
                .dialog
                .add_toast(adw::Toast::new(tr("The setting could not be saved")));
        }
        false
    }
}

/// What to tell someone who asked for the check; the log has the details.
fn explain(error: &Error) -> &'static str {
    match error {
        Error::Network(_) => tr("The update server could not be reached"),
        Error::Untrusted(_) => tr("The update could not be verified and was not installed"),
        Error::Io(_) => tr("The update could not be saved. Is the disk full?"),
    }
}
