//! Runs the stuck-Elgato-Wave watchdog (`crate::wave`) on the main loop: a
//! 1 s timer collects probe results from short-lived worker threads, feeds
//! them to the state machine together with the audio server's liveness,
//! and carries out its decisions — a firmware restart on another worker
//! thread, a toast, or a dialog asking the user to restart or replug the
//! device. Nothing here blocks: a wedged device can stall reads of its
//! status files and its USB resets for seconds.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gio, glib};

use crate::audio::AudioManager;
use crate::config::Config;
use crate::wave::probe::{self, WaveDevice};
use crate::wave::usb::{self, UsbFs};
use crate::wave::{Action, Context, Target, Watchdog};

const TICK: Duration = Duration::from_secs(1);
/// With no Wave connected, look for one only every this many ticks.
const IDLE_PROBE_TICKS: u64 = 5;
const NOTIFICATION_ID: &str = "gleem-crossfade-wave";

pub struct WatchdogDeps {
    pub config: Rc<RefCell<Config>>,
    pub manager: AudioManager,
    pub window: glib::WeakRef<adw::ApplicationWindow>,
    pub toasts: adw::ToastOverlay,
    /// Called after a successful restart (reconnects to the audio server
    /// when the hang made the connection fail).
    pub after_restart: Rc<dyn Fn()>,
}

struct Driver {
    deps: WatchdogDeps,
    watchdog: Watchdog,
    /// Probe running on a worker thread, started at.
    probe: Option<(Receiver<Vec<WaveDevice>>, Instant)>,
    /// Firmware restart running on a worker thread.
    restart: Option<(Receiver<bool>, Target)>,
    /// The dialog currently shown about a device (by port).
    dialog: Option<(String, adw::AlertDialog)>,
    ticks: u64,
}

pub fn start(deps: WatchdogDeps) {
    let driver = Rc::new(RefCell::new(Driver {
        deps,
        watchdog: Watchdog::new(),
        probe: None,
        restart: None,
        dialog: None,
        ticks: 0,
    }));
    glib::timeout_add_local(TICK, move || {
        tick(&driver);
        glib::ControlFlow::Continue
    });
}

fn tick(rc: &Rc<RefCell<Driver>>) {
    let now = Instant::now();
    let mut actions = Vec::new();
    {
        let mut d = rc.borrow_mut();
        let d = &mut *d;
        d.ticks += 1;
        d.deps.manager.ping();

        if let Some((rx, target)) = &d.restart {
            let done = match rx.try_recv() {
                Ok(ok) => Some(ok),
                Err(TryRecvError::Disconnected) => Some(false),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(ok) = done {
                let target = target.clone();
                d.restart = None;
                // A probe that got stuck on the wedged device is abandoned;
                // the next one sees the restarted device.
                d.probe = None;
                actions.extend(d.watchdog.restart_finished(now, target, ok));
            }
        }

        let mut fresh = None;
        let mut blocked = Duration::ZERO;
        if let Some((rx, started)) = &d.probe {
            match rx.try_recv() {
                Ok(devices) => {
                    fresh = Some(devices);
                    d.probe = None;
                }
                Err(TryRecvError::Empty) => blocked = now - *started,
                Err(TryRecvError::Disconnected) => d.probe = None,
            }
        }
        if fresh.is_some() || blocked >= TICK {
            let ctx = Context {
                capturing_cards: d.deps.manager.capturing_alsa_cards(),
                server_unresponsive: d.deps.manager.server_unresponsive_for(),
                probe_blocked: blocked,
                auto_restart: d.deps.config.borrow().wave_auto_restart,
            };
            actions.extend(d.watchdog.observe(now, fresh, &ctx));
        }

        let due = d.watchdog.has_devices() || d.ticks.is_multiple_of(IDLE_PROBE_TICKS);
        if d.probe.is_none() && due {
            let (tx, rx) = mpsc::channel();
            let spawned = std::thread::Builder::new()
                .name("wave-probe".into())
                .spawn(move || {
                    let (sys, proc) = probe_roots();
                    let _ = tx.send(probe::scan(&sys, &proc));
                });
            if spawned.is_ok() {
                d.probe = Some((rx, now));
            }
        }
    }
    for action in actions {
        handle(rc, action);
    }
}

/// Where the probe reads sysfs and procfs. Debug builds can point it at a
/// fake tree (`$CROSSFADE_WAVE_PROBE_ROOT/{sys,proc}`) to exercise the
/// watchdog without hardware; the firmware restart always looks at the real
/// sysfs, so a fake device is never matched by anything it would touch.
fn probe_roots() -> (PathBuf, PathBuf) {
    #[cfg(debug_assertions)]
    if let Some(root) = std::env::var_os("CROSSFADE_WAVE_PROBE_ROOT") {
        let root = PathBuf::from(root);
        return (root.join("sys"), root.join("proc"));
    }
    (
        PathBuf::from(probe::SYS_USB_DEVICES),
        PathBuf::from(probe::PROC_ASOUND),
    )
}

fn handle(rc: &Rc<RefCell<Driver>>, action: Action) {
    match action {
        Action::Restart {
            target,
            reset_first,
        } => {
            eprintln!(
                "gleem-crossfade: {} on USB port {} stopped responding; restarting its firmware{}",
                target.name,
                target.port,
                if reset_first { " (USB reset first)" } else { "" }
            );
            let (tx, rx) = mpsc::channel();
            let (port, pid, name) = (target.port.clone(), target.product_id, target.name.clone());
            let spawned = std::thread::Builder::new()
                .name("wave-restart".into())
                .spawn(move || {
                    let mut log = |line: &str| eprintln!("gleem-crossfade: {name}: {line}");
                    let result = usb::restart_firmware(&mut UsbFs, &port, pid, reset_first, &mut log);
                    if let Err(e) = &result {
                        eprintln!("gleem-crossfade: {name}: firmware restart failed: {e}");
                    }
                    let _ = tx.send(result.is_ok());
                });
            // If the thread couldn't start, its sender is gone and the next
            // tick reports the restart as failed.
            if spawned.is_ok() {
                let title = format!("{} stopped responding, restarting it", target.name);
                notify(
                    rc,
                    &title,
                    "Crossfade is restarting its firmware. This takes a few seconds.",
                );
            }
            rc.borrow_mut().restart = Some((rx, target));
        }
        Action::Restarted(target) => {
            eprintln!("gleem-crossfade: {} restarted", target.name);
            close_dialog(rc, None);
            notify(rc, &format!("{} restarted", target.name), "Audio should work again.");
            let after = rc.borrow().deps.after_restart.clone();
            after();
        }
        Action::Ask(target) => {
            eprintln!(
                "gleem-crossfade: {} on USB port {} stopped responding; asking whether to restart it",
                target.name, target.port
            );
            let body = "It stopped passing audio. Restarting its firmware usually fixes \
                        this without unplugging it, and takes a few seconds. No settings \
                        on the device are changed.\n\nTo do this automatically in the \
                        future, turn on “Restart Stuck Wave Automatically” in the main menu.";
            let dialog = alert(&target, body);
            dialog.add_responses(&[("close", "_Not Now"), ("restart", "_Restart Device")]);
            dialog.set_response_appearance("restart", adw::ResponseAppearance::Suggested);
            dialog.set_default_response(Some("restart"));
            let weak = Rc::downgrade(rc);
            let port = target.port.clone();
            dialog.connect_response(Some("restart"), move |_, _| {
                let Some(rc) = weak.upgrade() else {
                    return;
                };
                let action = rc.borrow_mut().watchdog.restart_requested(&port);
                if let Some(action) = action {
                    // Out of the dialog's signal handler.
                    glib::idle_add_local_once(move || handle(&rc, action));
                }
            });
            show_dialog(rc, &target, dialog);
        }
        Action::Unplug(target) => {
            eprintln!(
                "gleem-crossfade: {} on USB port {} is not responding; it needs to be reconnected",
                target.name, target.port
            );
            let dialog = alert(
                &target,
                "It stopped passing audio. Unplug the device and connect it again.",
            );
            dialog.add_responses(&[("close", "_Close")]);
            dialog.set_default_response(Some("close"));
            show_dialog(rc, &target, dialog);
        }
        Action::Resolved(port) => {
            eprintln!("gleem-crossfade: the Elgato Wave on USB port {port} was reconnected or works again");
            close_dialog(rc, Some(&port));
            withdraw(rc);
        }
    }
}

fn alert(target: &Target, body: &str) -> adw::AlertDialog {
    let dialog = adw::AlertDialog::new(Some(&format!("{} Not Responding", target.name)), Some(body));
    dialog.set_close_response("close");
    dialog
}

/// Present a dialog about `target`, replacing any earlier one. When the
/// window is hidden (running in the background) a desktop notification
/// points the user at it.
fn show_dialog(rc: &Rc<RefCell<Driver>>, target: &Target, dialog: adw::AlertDialog) {
    close_dialog(rc, None);
    let Some(window) = rc.borrow().deps.window.upgrade() else {
        return;
    };
    {
        let weak = Rc::downgrade(rc);
        dialog.connect_closed(move |closed| {
            if let Some(rc) = weak.upgrade() {
                let mut d = rc.borrow_mut();
                if d.dialog.as_ref().is_some_and(|(_, dl)| dl == closed) {
                    d.dialog = None;
                }
            }
        });
    }
    dialog.present(Some(&window));
    rc.borrow_mut().dialog = Some((target.port.clone(), dialog));
    if !window.is_visible() {
        send_notification(
            &window,
            &format!("{} Not Responding", target.name),
            "Open Gleem Crossfade for details.",
        );
    }
}

/// Close the open dialog (only if it is about `port`, when given).
fn close_dialog(rc: &Rc<RefCell<Driver>>, port: Option<&str>) {
    let dialog = {
        let mut d = rc.borrow_mut();
        match &d.dialog {
            Some((p, _)) if port.is_none_or(|port| port == p) => d.dialog.take().map(|(_, dl)| dl),
            _ => None,
        }
    };
    if let Some(dialog) = dialog {
        dialog.force_close();
    }
}

/// A toast in the window, or a desktop notification while it is hidden.
fn notify(rc: &Rc<RefCell<Driver>>, title: &str, body: &str) {
    let (window, toasts) = {
        let d = rc.borrow();
        (d.deps.window.upgrade(), d.deps.toasts.clone())
    };
    match window {
        Some(w) if !w.is_visible() => send_notification(&w, title, body),
        _ => toasts.add_toast(adw::Toast::new(title)),
    }
}

fn send_notification(window: &adw::ApplicationWindow, title: &str, body: &str) {
    if let Some(app) = window.application() {
        let note = gio::Notification::new(title);
        note.set_body(Some(body));
        app.send_notification(Some(NOTIFICATION_ID), &note);
    }
}

fn withdraw(rc: &Rc<RefCell<Driver>>) {
    if let Some(app) = rc
        .borrow()
        .deps
        .window
        .upgrade()
        .and_then(|w| w.application())
    {
        app.withdraw_notification(NOTIFICATION_ID);
    }
}
