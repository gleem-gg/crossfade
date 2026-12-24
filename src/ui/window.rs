use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gio, glib};

use crate::audio::{AudioEvent, AudioManager, LevelTarget, MixId, SourceEntry};
use crate::config::{
    self, Assignment, ChannelConfig, Config, MAX_CHANNELS, MidiBinding, MidiKind, MidiSource,
    MidiTarget, MixConfig, MixKind,
};
use crate::midi::{MidiEvent, MidiManager};

use super::channel_settings;
use super::channel_strip::{ChannelStrip, StripLayout};
use super::dbus;
use super::effects::{self, EffectsDeps};
use super::heading_label;
use super::input_picker::InputOptions;
use super::matrix::Matrix;
use super::midi as midi_ui;
use super::mix_dialog::{self, MixDialogDeps, MixRequest};
use super::mix_list::{self, MixHeader, MixList};
use super::outputs::{OutputsPanel, SinkItems};
#[cfg(target_os = "linux")]
use super::preferences;
use super::setup;
use super::sidebar::Sidebar;
use super::tray;
#[cfg(target_os = "linux")]
use super::wave_watchdog;
use super::wave_xlr;

/// An armed "Learn MIDI" dialog waiting for the next hardware event.
struct LearnRequest {
    target: MidiTarget,
    /// Profile the binding is stored in (the active one when armed).
    profile: u64,
    /// Closes the dialog and reports what was captured.
    done: Box<dyn Fn(MidiSource)>,
}

/// Runtime fader-pickup / edge-detection state per bound hardware control.
/// Never persisted; cleared on profile switches and binding edits.
struct PickupState {
    engaged: bool,
    /// Previous incoming value (0..1); -1 before the first event.
    last_in: f64,
    /// Target value as of our last write, to detect outside changes.
    last_written: f64,
}

struct App {
    config: Rc<RefCell<Config>>,
    manager: AudioManager,
    midi: MidiManager,
    window: glib::WeakRef<adw::ApplicationWindow>,
    toasts: adw::ToastOverlay,
    /// Channel strips currently shown, each paired with its channel id.
    strips: RefCell<Vec<(u64, ChannelStrip)>>,
    strips_box: gtk::Box,
    add_button: gtk::MenuButton,
    add_menu: gio::Menu,
    outputs: OutputsPanel,
    sidebar: Sidebar,
    /// Advanced view: the mixes pane, the focused-mix header and the
    /// routing matrix.
    mix_list: MixList,
    mix_header: MixHeader,
    matrix: Matrix,
    /// Simple / Advanced switch in the header bar.
    view_toggle: adw::ToggleGroup,
    /// Widgets only Simple view shows (section headings, outputs panel).
    simple_only: Vec<gtk::Widget>,
    /// Strips or matrix.
    content: gtk::Stack,
    strips_scroller: gtk::ScrolledWindow,
    /// Advanced view's mixes sidebar and its toggle (Matrix mode).
    mix_split: adw::OverlaySplitView,
    mix_sidebar_toggle: gtk::ToggleButton,
    /// The devices panel beside everything else.
    split: adw::OverlaySplitView,
    /// Output devices on the server, for the mix dialog.
    sink_items: RefCell<SinkItems>,
    stack: gtk::Stack,
    error_page: adw::StatusPage,
    save_pending: Cell<bool>,
    /// A D-Bus StateChanged emission is scheduled (coalesces bursts).
    notify_pending: Cell<bool>,
    /// Latest peak levels per meter, served to D-Bus clients (`GetLevels`).
    levels: dbus::LevelCache,
    /// Per-channel edit counter used to debounce rename → sink rebuild.
    rename_epoch: RefCell<HashMap<u64, u64>>,
    /// The open effects dialog (channel id + hooks), so VST rack load
    /// results and native-UI parameter edits can update it live.
    fx_dialog: RefCell<Option<(u64, Rc<effects::DialogHooks>)>>,
    /// Refresh hook of the open setup dialog, driven by device changes.
    setup_hook: RefCell<Option<Rc<dyn Fn()>>>,
    /// First-run dialog / misconfiguration notice already handled this
    /// session.
    setup_prompted: Cell<bool>,
    /// Wave XLR volumes were restored for the current device appearance;
    /// reset when the device disappears so a replug restores them again.
    /// Enforcement deadlines for the stored Wave XLR startup volumes; None
    /// while the device is absent, set on each appearance.
    xlr_mic_hold: Cell<Option<Instant>>,
    xlr_out_hold: Cell<Option<Instant>>,
    /// USB address of the Blue Yeti whose sidetone was restored; None while
    /// there is none, so a replug restores it again.
    #[cfg(target_os = "linux")]
    yeti_restored: RefCell<Option<String>>,
    /// The Wave XLR (its USB node) that already got its headphone level.
    #[cfg(target_os = "linux")]
    xlr_headphones_restored: RefCell<Option<std::path::PathBuf>>,
    /// Forces every strip and the add-channel card to the same width.
    strip_size_group: gtk::SizeGroup,
    midi_learn: RefCell<Option<LearnRequest>>,
    midi_pickup: RefCell<HashMap<MidiSource, PickupState>>,
    /// Last velocity sent per (device, MIDI channel, note), so LED feedback
    /// only transmits actual changes.
    midi_led: RefCell<HashMap<(String, u8, u8), u8>>,
    /// Refresh hook of the open MIDI controllers dialog.
    midi_hook: RefCell<Option<Rc<dyn Fn()>>>,
    /// Emits the D-Bus StateChanged signal (None when off the session bus).
    dbus_signal: RefCell<Option<Rc<dyn Fn()>>>,
    /// Pushes the microphone's mute state to the tray indicator (None when
    /// there is no session bus).
    tray: RefCell<Option<Rc<dyn Fn()>>>,
}

pub fn build(application: &adw::Application) -> adw::ApplicationWindow {
    let config = Rc::new(RefCell::new(Config::load()));
    let manager = AudioManager::new(config.clone());
    let outputs = OutputsPanel::new();
    let sidebar = Sidebar::new();
    let mix_list = MixList::new();
    let mix_header = MixHeader::new();

    // ---- Mixer page ----------------------------------------------------------
    // Strips keep a fixed width; the row scrolls instead of stretching.
    let strips_box = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    strips_box.set_halign(gtk::Align::Start);
    // Simple view never scrolls vertically, so the window keeps room for
    // whole strips; Advanced view's send lists can (see `apply_view`).
    let strips_scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .child(&strips_box)
        .vexpand(true)
        .build();

    let add_menu = gio::Menu::new();
    let add_content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    add_content.set_valign(gtk::Align::Center);
    let add_icon = gtk::Image::from_icon_name("list-add-symbolic");
    add_icon.set_pixel_size(24);
    add_content.append(&add_icon);
    let add_label = gtk::Label::new(Some("Add Channel"));
    add_label.add_css_class("dim-label");
    add_content.append(&add_label);
    let add_button = gtk::MenuButton::builder()
        .child(&add_content)
        .menu_model(&add_menu)
        .tooltip_text("Add a channel")
        .width_request(super::channel_strip::STRIP_WIDTH)
        .build();
    add_button.add_css_class("dashed-add");

    let strip_size_group = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);
    strip_size_group.add_widget(&add_button);

    let matrix = Matrix::new(&add_menu);
    let content = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .vexpand(true)
        .build();
    content.add_named(&strips_scroller, Some("strips"));
    content.add_named(&matrix.root, Some("matrix"));

    let inputs_heading = heading_label("Inputs");
    let outputs_heading = heading_label("Outputs");
    let mixer = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(12)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .hexpand(true)
        .build();
    mixer.append(&mix_header.root);
    mixer.append(&inputs_heading);
    mixer.append(&content);
    mixer.append(&outputs_heading);
    mixer.append(&outputs.root);

    // Threshold = maximum: use the full window width up to the cap; without
    // this the clamp eases side margins in long before the strips fit.
    let clamp = adw::Clamp::builder()
        .maximum_size(1600)
        .tightening_threshold(1600)
        .hexpand(true)
        .child(&mixer)
        .build();
    let mixer_page = clamp;

    // ---- Status pages ----------------------------------------------------------
    let spinner = adw::Spinner::new();
    spinner.set_size_request(32, 32);
    spinner.set_halign(gtk::Align::Center);
    let connecting_page = adw::StatusPage::builder()
        .icon_name("audio-card-symbolic")
        .title("Connecting to Audio Server")
        .description("Creating the virtual mix devices…")
        .child(&spinner)
        .build();

    let retry = gtk::Button::builder()
        .label("Retry")
        .halign(gtk::Align::Center)
        .css_classes(["pill", "suggested-action"])
        .build();
    let error_page = adw::StatusPage::builder()
        .icon_name("audio-volume-muted-symbolic")
        .title("Audio Server Unavailable")
        .child(&retry)
        .build();

    let stack = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .build();
    stack.add_named(&connecting_page, Some("connecting"));
    stack.add_named(&error_page, Some("error"));
    stack.add_named(&mixer_page, Some("mixer"));

    // ---- Window chrome ----------------------------------------------------------
    let view_toggle = adw::ToggleGroup::new();
    view_toggle.add(
        adw::Toggle::builder()
            .name("simple")
            .label("Simple")
            .tooltip("Monitor, Stream and up to one more mix")
            .build(),
    );
    view_toggle.add(
        adw::Toggle::builder()
            .name("advanced")
            .label("Advanced")
            .tooltip("Any number of mixes")
            .build(),
    );
    view_toggle.set_active_name(Some(if config.borrow().ui.advanced {
        "advanced"
    } else {
        "simple"
    }));
    let header = adw::HeaderBar::builder().title_widget(&view_toggle).build();

    let menu = gio::Menu::new();
    let menu_settings = gio::Menu::new();
    menu_settings.append(Some("Audio Setup…"), Some("win.setup"));
    menu_settings.append(Some("Wave XLR…"), Some("win.wave-xlr"));
    #[cfg(target_os = "linux")]
    menu_settings.append(Some("Blue Yeti…"), Some("win.blue-yeti"));
    menu_settings.append(Some("MIDI Controllers…"), Some("win.midi"));
    menu_settings.append(Some("Add Mix…"), Some("win.add-mix"));
    #[cfg(target_os = "linux")]
    menu_settings.append(
        Some("Restart Stuck Wave Automatically"),
        Some("win.wave-auto-restart"),
    );
    menu_settings.append(Some("Start at Login"), Some("win.autostart"));
    menu.append_section(None, &menu_settings);
    let menu_general = gio::Menu::new();
    // Latency settings only exist for the PipeWire backend.
    if cfg!(target_os = "linux") {
        menu_general.append(Some("Preferences"), Some("win.preferences"));
    }
    #[cfg(windows)]
    menu_general.append(Some("Updates…"), Some("win.updates"));
    menu_general.append(Some("About"), Some("win.about"));
    menu_general.append(Some("Quit"), Some("app.quit"));
    menu.append_section(None, &menu_general);
    let menu_button = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu)
        .primary(true)
        .tooltip_text("Main Menu")
        .build();
    header.pack_end(&menu_button);

    // Its state is the devices panel's (bound below), restored from the config.
    let sidebar_toggle = gtk::ToggleButton::builder()
        .icon_name("sidebar-show-right-symbolic")
        .tooltip_text("Show Devices")
        .active(config.borrow().ui.show_devices)
        .build();
    header.pack_end(&sidebar_toggle);

    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&stack));

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&toasts));
    #[cfg(windows)]
    let updates = crate::update::start(&toasts);
    #[cfg(windows)]
    toolbar.add_top_bar(updates.banner());

    // Advanced view's mixes: a sidebar with its own header bar. Shown with
    // the faders; in Matrix mode it hides behind a toggle (`apply_view`).
    let add_mix_button = gtk::Button::builder()
        .icon_name("list-add-symbolic")
        .action_name("win.add-mix")
        .tooltip_text("Add Mix")
        .build();
    let mix_sidebar_header = adw::HeaderBar::builder()
        .title_widget(&adw::WindowTitle::new("Mixes", ""))
        .build();
    mix_sidebar_header.pack_start(&add_mix_button);
    let mix_sidebar = adw::ToolbarView::new();
    mix_sidebar.add_top_bar(&mix_sidebar_header);
    mix_sidebar.set_content(Some(&mix_list.root));
    let mix_split = adw::OverlaySplitView::builder()
        .sidebar(&mix_sidebar)
        .content(&toolbar)
        .show_sidebar(false)
        .min_sidebar_width(260.0)
        .max_sidebar_width(300.0)
        .build();
    let mix_sidebar_toggle = gtk::ToggleButton::builder()
        .icon_name("sidebar-show-symbolic")
        .tooltip_text("Show Mixes")
        .visible(false)
        .build();
    header.pack_start(&mix_sidebar_toggle);
    mix_sidebar_toggle
        .bind_property("active", &mix_split, "show-sidebar")
        .bidirectional()
        .sync_create()
        .build();

    // The devices panel has its own header bar, which carries the window
    // buttons while the panel covers the end of the main header bar.
    let devices = adw::ToolbarView::new();
    // No title: it wouldn't fit beside the window buttons in a narrow panel,
    // and the panel's groups say what it holds.
    devices.add_top_bar(&adw::HeaderBar::builder().show_title(false).build());
    devices.set_content(Some(&sidebar.root));
    let split = adw::OverlaySplitView::builder()
        .content(&mix_split)
        .sidebar(&devices)
        .sidebar_position(gtk::PackType::End)
        .max_sidebar_width(320.0)
        .build();
    sidebar_toggle
        .bind_property("active", &split, "show-sidebar")
        .bidirectional()
        .sync_create()
        .build();

    let window = adw::ApplicationWindow::builder()
        .application(application)
        .title("Gleem Crossfade")
        .default_width(config.borrow().ui.window_width.max(360))
        .default_height(config.borrow().ui.window_height.max(294))
        .maximized(config.borrow().ui.maximized)
        .content(&split)
        .build();

    let app = Rc::new(App {
        config,
        manager,
        midi: MidiManager::new(),
        window: window.downgrade(),
        toasts,
        strips: RefCell::new(Vec::new()),
        strips_box,
        add_button,
        add_menu,
        outputs,
        sidebar,
        mix_list,
        mix_header,
        matrix,
        view_toggle,
        simple_only: vec![
            inputs_heading.upcast(),
            outputs_heading.upcast(),
        ],
        content,
        strips_scroller,
        mix_split,
        mix_sidebar_toggle,
        split: split.clone(),
        sink_items: RefCell::new(vec![("System Default".to_string(), None)]),
        stack,
        error_page,
        save_pending: Cell::new(false),
        notify_pending: Cell::new(false),
        levels: Rc::new(RefCell::new(HashMap::new())),
        rename_epoch: RefCell::new(HashMap::new()),
        fx_dialog: RefCell::new(None),
        setup_hook: RefCell::new(None),
        setup_prompted: Cell::new(false),
        xlr_mic_hold: Cell::new(None),
        xlr_out_hold: Cell::new(None),
        #[cfg(target_os = "linux")]
        yeti_restored: RefCell::new(None),
        #[cfg(target_os = "linux")]
        xlr_headphones_restored: RefCell::new(None),
        strip_size_group,
        midi_learn: RefCell::new(None),
        midi_pickup: RefCell::new(HashMap::new()),
        midi_led: RefCell::new(HashMap::new()),
        midi_hook: RefCell::new(None),
        dbus_signal: RefCell::new(None),
        tray: RefCell::new(None),
    });

    wire_actions(&app, &window);
    #[cfg(windows)]
    wire_updates(&updates, &window);
    wire_outputs(&app);
    wire_mix_views(&app);
    wire_audio_events(&app);
    wire_midi_events(&app);
    app.midi.start();
    {
        let perform_action: Rc<dyn Fn(ControlAction)> = {
            let app = app.clone();
            Rc::new(move |action| perform(&app, action))
        };
        *app.dbus_signal.borrow_mut() = dbus::register(
            application,
            dbus::DbusDeps {
                config: app.config.clone(),
                perform: perform_action.clone(),
                levels: app.levels.clone(),
            },
        );
        let present: Rc<dyn Fn()> = {
            let window = window.downgrade();
            Rc::new(move || {
                if let Some(window) = window.upgrade() {
                    window.present();
                }
            })
        };
        let quit: Rc<dyn Fn()> = {
            let window = window.downgrade();
            Rc::new(move || {
                if let Some(window) = window.upgrade() {
                    WidgetExt::activate_action(&window, "app.quit", None).ok();
                }
            })
        };
        *app.tray.borrow_mut() = tray::register(
            application,
            tray::TrayDeps {
                config: app.config.clone(),
                perform: perform_action,
                present,
                quit,
                #[cfg(windows)]
                updates,
            },
        );
    }
    {
        let app = app.clone();
        retry.connect_clicked(move |_| {
            app.stack.set_visible_child_name("connecting");
            app.manager.connect_server();
        });
    }
    wire_close(&app, &window);
    wire_quit(&app, application, &window);

    // A window started with --hidden gets its setup check when it is first
    // shown instead of at startup.
    {
        let app = app.clone();
        window.connect_map(move |_| {
            let app = app.clone();
            glib::timeout_add_local_once(Duration::from_secs(1), move || {
                maybe_prompt_setup(&app);
            });
        });
    }

    rebuild_strips(&app);
    rebuild_mix_views(&app);
    app.manager.connect_server();
    #[cfg(target_os = "linux")]
    start_wave_watchdog(&app);
    window
}

// ---- Persistence -----------------------------------------------------------

fn schedule_save(app: &Rc<App>) {
    // Every state mutation funnels through here, so this doubles as the
    // trigger for the D-Bus change notification, which runs on its own,
    // much shorter timer so remote surfaces follow the GUI closely.
    schedule_notify(app);
    if app.save_pending.replace(true) {
        return;
    }
    let app = app.clone();
    glib::timeout_add_local_once(Duration::from_millis(700), move || {
        app.save_pending.set(false);
        app.config.borrow().save();
        let tray = app.tray.borrow().clone();
        if let Some(tray) = tray {
            tray();
        }
    });
}

/// Emit the D-Bus `StateChanged` signal shortly after a change, coalescing
/// bursts (a dragged fader) into one emission per `NOTIFY_DELAY`.
fn schedule_notify(app: &Rc<App>) {
    const NOTIFY_DELAY: Duration = Duration::from_millis(50);
    if app.notify_pending.replace(true) {
        return;
    }
    let app = app.clone();
    glib::timeout_add_local_once(NOTIFY_DELAY, move || {
        app.notify_pending.set(false);
        let signal = app.dbus_signal.borrow().clone();
        if let Some(signal) = signal {
            signal();
        }
    });
}

// ---- Reactions to audio-server events ---------------------------------------

fn wire_audio_events(app: &Rc<App>) {
    let weak = Rc::downgrade(app);
    app.manager.set_event_handler(move |ev| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        match ev {
            AudioEvent::Ready => {
                app.stack.set_visible_child_name("mixer");
                refresh_leds(&app);
                // Give the buses/loopbacks a moment to settle before judging
                // the setup, so startup churn doesn't read as misconfigured.
                let app = app.clone();
                glib::timeout_add_local_once(Duration::from_secs(3), move || {
                    maybe_prompt_setup(&app);
                });
            }
            AudioEvent::Failed(msg) => {
                app.error_page.set_description(Some(&msg));
                app.stack.set_visible_child_name("error");
            }
            AudioEvent::DevicesChanged => {
                refresh_devices(&app);
                restore_wave_xlr(&app);
                #[cfg(target_os = "linux")]
                restore_blue_yeti(&app);
                #[cfg(target_os = "linux")]
                restore_xlr_headphones(&app);
                let hook = app.setup_hook.borrow().clone();
                if let Some(refresh) = hook {
                    refresh();
                }
            }
            AudioEvent::Level(target, v) => {
                app.levels.borrow_mut().insert(target, v.clone());
                match target {
                LevelTarget::Channel(id) => {
                    if let Some((_, strip)) =
                        app.strips.borrow().iter().find(|(cid, _)| *cid == id)
                    {
                        strip.set_levels(&v);
                    }
                    app.matrix.set_channel_levels(id, &v);
                }
                LevelTarget::Mix(mix) => {
                    app.outputs.set_levels(mix, &v);
                    app.mix_list.set_levels(mix, &v);
                    app.mix_header.set_levels(mix, &v);
                    app.matrix.set_mix_levels(mix, &v);
                }
                }
            }
            AudioEvent::VstChanged(id) => {
                let hooks = app
                    .fx_dialog
                    .borrow()
                    .as_ref()
                    .filter(|(did, _)| *did == id)
                    .map(|(_, h)| h.clone());
                if let Some(hooks) = hooks {
                    (hooks.refresh)();
                }
            }
            AudioEvent::VstParams(id, updates) => {
                schedule_save(&app);
                let hooks = app
                    .fx_dialog
                    .borrow()
                    .as_ref()
                    .filter(|(did, _)| *did == id)
                    .map(|(_, h)| h.clone());
                if let Some(hooks) = hooks {
                    (hooks.sync_params)(&updates);
                }
            }
        }
    });
}

// ---- Control core -----------------------------------------------------------

/// One mixer mutation, shared by MIDI dispatch, the D-Bus API and the tray.
/// Everything — remote control and every view's widgets alike — ends up in
/// the same `set_*` functions below, which write the config, apply it on
/// the server, follow links, sync every view and schedule the save.
#[derive(Clone, Copy, Debug)]
pub enum ControlAction {
    SetChannelVolume { id: u64, mix: MixId, value: f64 },
    /// `muted: None` toggles.
    SetChannelMute { id: u64, mix: MixId, muted: Option<bool> },
    SetMasterVolume { mix: MixId, value: f64 },
    SetMasterMute { mix: MixId, muted: Option<bool> },
    SelectMidiProfile { id: u64 },
}

fn perform(app: &Rc<App>, action: ControlAction) {
    match action {
        ControlAction::SetChannelVolume { id, mix, value } => {
            set_send_volume(app, id, mix, value);
        }
        ControlAction::SetChannelMute { id, mix, muted } => set_send_mute(app, id, mix, muted),
        ControlAction::SetMasterVolume { mix, value } => set_master_volume(app, mix, value),
        ControlAction::SetMasterMute { mix, muted } => set_master_mute(app, mix, muted),
        ControlAction::SelectMidiProfile { id } => {
            {
                let mut cfg = app.config.borrow_mut();
                if cfg.midi.profile(id).is_none() || cfg.midi.active_profile == id {
                    return;
                }
                cfg.midi.active_profile = id;
            }
            // Faders bound in the new profile must pick up their targets.
            app.midi_pickup.borrow_mut().clear();
            schedule_save(app);
            refresh_leds(app);
            let hook = app.midi_hook.borrow().clone();
            if let Some(hook) = hook {
                hook();
            }
            let name = app
                .config
                .borrow()
                .midi
                .profile(id)
                .map(|p| p.name.clone())
                .unwrap_or_default();
            app.toasts
                .add_toast(adw::Toast::new(&format!("MIDI profile: {name}")));
        }
    }
}

/// The sends a channel's link ties together: the mixes the current view
/// shows. Simple view leaves the mixes only Advanced view shows alone, so
/// a link never moves a level the user cannot see.
fn linked_mixes(cfg: &Config) -> Vec<MixId> {
    if cfg.ui.advanced {
        cfg.mixes.iter().map(|m| m.id).collect()
    } else {
        cfg.simple_mixes().iter().map(|m| m.id).collect()
    }
}

/// Set a channel's send level. A linked channel moves every linked send
/// along (see `linked_mixes`).
fn set_send_volume(app: &Rc<App>, id: u64, mix: MixId, value: f64) {
    let value = value.clamp(0.0, 1.0);
    let changed: Vec<MixId> = {
        let mut cfg = app.config.borrow_mut();
        if cfg.mix(mix).is_none() {
            return;
        }
        let linked = linked_mixes(&cfg);
        let Some(ch) = cfg.channel_mut(id) else {
            return;
        };
        // A send outside the linked set (e.g. a MIDI fader on a mix Simple
        // view hides) moves alone.
        let targets = if ch.linked && linked.contains(&mix) {
            linked
        } else {
            vec![mix]
        };
        targets
            .into_iter()
            .filter(|m| {
                let send = ch.send_mut(*m);
                let differs = send.volume != value;
                send.volume = value;
                differs
            })
            .collect()
    };
    if changed.is_empty() {
        return;
    }
    for m in changed {
        app.manager.apply_channel_mix(id, m);
    }
    sync_channel(app, id);
    schedule_save(app);
}

/// Mute or unmute (`None` toggles) a channel's send.
fn set_send_mute(app: &Rc<App>, id: u64, mix: MixId, muted: Option<bool>) {
    {
        let mut cfg = app.config.borrow_mut();
        if cfg.mix(mix).is_none() {
            return;
        }
        let Some(ch) = cfg.channel_mut(id) else {
            return;
        };
        let send = ch.send_mut(mix);
        let muted = muted.unwrap_or(!send.muted);
        if send.muted == muted {
            drop(cfg);
            // Still resync: a widget may show a state the config rejected.
            sync_channel(app, id);
            return;
        }
        send.muted = muted;
    }
    app.manager.apply_channel_mix(id, mix);
    sync_channel(app, id);
    schedule_save(app);
    refresh_leds(app);
}

fn set_master_volume(app: &Rc<App>, mix: MixId, value: f64) {
    {
        let mut cfg = app.config.borrow_mut();
        let Some(m) = cfg.mix_mut(mix) else {
            return;
        };
        let value = value.clamp(0.0, 1.0);
        if m.volume == value {
            return;
        }
        m.volume = value;
    }
    app.manager.apply_master(mix);
    sync_masters(app);
    schedule_save(app);
}

fn set_master_mute(app: &Rc<App>, mix: MixId, muted: Option<bool>) {
    {
        let mut cfg = app.config.borrow_mut();
        let Some(m) = cfg.mix_mut(mix) else {
            return;
        };
        let muted = muted.unwrap_or(!m.muted);
        if m.muted == muted {
            return;
        }
        m.muted = muted;
    }
    app.manager.apply_master(mix);
    sync_masters(app);
    schedule_save(app);
    refresh_leds(app);
}

/// Link or unlink a channel's sends. Linking levels every linked send (see
/// `linked_mixes`) to the mix
/// the user is looking at (the focused one in Advanced view, the first
/// fader in Simple view).
fn set_linked(app: &Rc<App>, id: u64, linked: bool) {
    let lead = {
        let mut cfg = app.config.borrow_mut();
        let lead = if cfg.ui.advanced {
            cfg.ui.focus_mix
        } else {
            cfg.simple_mixes().first().map_or(MixId::MONITOR, |m| m.id)
        };
        let Some(ch) = cfg.channel_mut(id) else {
            return;
        };
        ch.linked = linked;
        (lead, ch.send(lead).volume)
    };
    // Linking aligns every mix on the lead mix's level.
    if linked {
        set_send_volume(app, id, lead.0, lead.1);
    }
    sync_channel(app, id);
    schedule_save(app);
}

/// Route a hardware-output mix to another device.
fn set_mix_device(app: &Rc<App>, mix: MixId, device: Option<String>) {
    {
        let mut cfg = app.config.borrow_mut();
        let Some(m) = cfg.mix_mut(mix) else {
            return;
        };
        let new = MixKind::Output { device };
        if m.kind == new || !m.is_output() {
            return;
        }
        m.kind = new;
    }
    app.manager.setup_mix_output(mix);
    schedule_save(app);
    refresh_mix_labels(app);
}

// ---- MIDI dispatch ----------------------------------------------------------

fn wire_midi_events(app: &Rc<App>) {
    let weak = Rc::downgrade(app);
    app.midi.set_event_handler(move |ev| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        match ev {
            MidiEvent::DevicesChanged => {
                // Forget what a replugged controller was showing so its
                // pads are fully re-sent, then update LEDs and the dialog.
                let devices = app.midi.devices();
                app.midi_led
                    .borrow_mut()
                    .retain(|key, _| devices.contains(&key.0));
                refresh_leds(&app);
                let hook = app.midi_hook.borrow().clone();
                if let Some(hook) = hook {
                    hook();
                }
            }
            MidiEvent::Control {
                device,
                channel,
                number,
                value,
            } => handle_midi_input(
                &app,
                MidiSource {
                    device,
                    channel,
                    kind: MidiKind::Cc,
                    number,
                },
                value,
            ),
            MidiEvent::NoteOn {
                device,
                channel,
                number,
                ..
            } => handle_midi_input(
                &app,
                MidiSource {
                    device,
                    channel,
                    kind: MidiKind::Note,
                    number,
                },
                127,
            ),
        }
    });
}

fn handle_midi_input(app: &Rc<App>, source: MidiSource, value: u8) {
    if app.midi_learn.borrow().is_some() {
        learn_capture(app, source);
        return;
    }
    let target = {
        let cfg = app.config.borrow();
        cfg.midi
            .global_bindings
            .iter()
            .chain(cfg.midi.active().bindings.iter())
            .find(|b| b.source == source)
            .map(|b| b.target)
    };
    let Some(target) = target else {
        return;
    };
    match target {
        MidiTarget::ChannelVolume { id, mix } => {
            if let Some(v) = fader_value(app, &source, value, &target) {
                perform(app, ControlAction::SetChannelVolume { id, mix, value: v });
            }
        }
        MidiTarget::MasterVolume { mix } => {
            if let Some(v) = fader_value(app, &source, value, &target) {
                perform(app, ControlAction::SetMasterVolume { mix, value: v });
            }
        }
        MidiTarget::ChannelMute { id, mix } => {
            if pressed(app, &source, value) {
                perform(app, ControlAction::SetChannelMute { id, mix, muted: None });
            }
        }
        MidiTarget::MasterMute { mix } => {
            if pressed(app, &source, value) {
                perform(app, ControlAction::SetMasterMute { mix, muted: None });
            }
        }
        MidiTarget::SelectProfile { profile } => {
            if pressed(app, &source, value) {
                perform(app, ControlAction::SelectMidiProfile { id: profile });
            }
        }
        // Color pads are pure locator LEDs; pressing one does nothing.
        MidiTarget::ChannelColor { .. } => {}
    }
}

/// Map a CC event onto a volume target, applying fader pickup. Returns the
/// value to apply, or None while the event should be swallowed.
fn fader_value(app: &Rc<App>, source: &MidiSource, value: u8, target: &MidiTarget) -> Option<f64> {
    if source.kind != MidiKind::Cc {
        return None;
    }
    let v = value as f64 / 127.0;
    let cur = {
        let cfg = app.config.borrow();
        match *target {
            MidiTarget::ChannelVolume { id, mix } => {
                cfg.mix(mix)?;
                cfg.channel(id)?.send(mix).volume
            }
            MidiTarget::MasterVolume { mix } => cfg.mix(mix)?.volume,
            _ => return None,
        }
    };
    pickup_allows(app, source, v, cur).then_some(v)
}

/// Fader pickup: a hardware fader that is out of sync with its target
/// (profile switch, GUI drag, link-follow) must cross the current value
/// once before it takes over, so it never jumps the volume to wherever the
/// fader happens to sit.
fn pickup_allows(app: &Rc<App>, source: &MidiSource, v: f64, cur: f64) -> bool {
    if !app.config.borrow().midi.pickup {
        return true;
    }
    let mut map = app.midi_pickup.borrow_mut();
    let st = map.entry(source.clone()).or_insert(PickupState {
        engaged: false,
        last_in: -1.0,
        last_written: f64::NAN,
    });
    // Something else moved the target since our last write: back to pickup
    // until the fader catches the new value.
    if st.engaged && (cur - st.last_written).abs() > 0.02 {
        st.engaged = false;
    }
    if !st.engaged
        && ((v - cur).abs() <= 0.03
            || (st.last_in >= 0.0 && (st.last_in - cur) * (v - cur) <= 0.0))
    {
        st.engaged = true;
    }
    st.last_in = v;
    if st.engaged {
        st.last_written = v;
        true
    } else {
        false
    }
}

/// Whether this event counts as a button press. Notes always do (note-offs
/// never reach this layer); CC buttons act once per rising edge through the
/// midpoint, so momentary pads sending 127/0 toggle cleanly and a swept
/// knob toggles only once.
fn pressed(app: &Rc<App>, source: &MidiSource, value: u8) -> bool {
    if source.kind == MidiKind::Note {
        return true;
    }
    let mut map = app.midi_pickup.borrow_mut();
    let st = map.entry(source.clone()).or_insert(PickupState {
        engaged: false,
        last_in: -1.0,
        last_written: f64::NAN,
    });
    let v = value as f64 / 127.0;
    let was_low = st.last_in < 0.5;
    st.last_in = v;
    v >= 0.5 && was_low
}

fn learn_capture(app: &Rc<App>, source: MidiSource) {
    {
        // Volume targets need a continuous control; ignore pad presses
        // while one is being learned instead of mis-binding them.
        let learn = app.midi_learn.borrow();
        let Some(req) = learn.as_ref() else {
            return;
        };
        let volume = matches!(
            req.target,
            MidiTarget::ChannelVolume { .. } | MidiTarget::MasterVolume { .. }
        );
        if volume && source.kind == MidiKind::Note {
            return;
        }
        // Color pads are pure LEDs and only note pads can be lit, so ignore
        // CC input while one is being learned.
        if matches!(req.target, MidiTarget::ChannelColor { .. }) && source.kind != MidiKind::Note {
            return;
        }
    }
    let Some(req) = app.midi_learn.borrow_mut().take() else {
        return;
    };
    app.config.borrow_mut().midi.bind(
        req.profile,
        MidiBinding {
            source: source.clone(),
            target: req.target,
        },
    );
    app.midi_pickup.borrow_mut().clear();
    schedule_save(app);
    refresh_leds(app);
    let hook = app.midi_hook.borrow().clone();
    if let Some(hook) = hook {
        hook();
    }
    (req.done)(source);
}

// ---- MIDI LED feedback ------------------------------------------------------

/// Push mute / active-profile state to note-bound pads, transmitting only
/// actual changes. Pads whose binding disappeared (or all of them, when LED
/// feedback is off) are blanked.
fn refresh_leds(app: &Rc<App>) {
    let (desired, off) = {
        let cfg = app.config.borrow();
        let mut desired: HashMap<(String, u8, u8), u8> = HashMap::new();
        if cfg.midi.led_feedback {
            let (on, off) = (cfg.midi.on_velocity, cfg.midi.off_velocity);
            for b in cfg
                .midi
                .global_bindings
                .iter()
                .chain(cfg.midi.active().bindings.iter())
            {
                if b.source.kind != MidiKind::Note {
                    continue;
                }
                let vel = match b.target {
                    MidiTarget::ChannelMute { id, mix } => {
                        let (Some(c), Some(_)) = (cfg.channel(id), cfg.mix(mix)) else {
                            continue;
                        };
                        if c.send(mix).muted { on } else { off }
                    }
                    MidiTarget::MasterMute { mix } => {
                        let Some(m) = cfg.mix(mix) else {
                            continue;
                        };
                        if m.muted { on } else { off }
                    }
                    MidiTarget::SelectProfile { profile } => {
                        if profile == cfg.midi.active_profile { on } else { off }
                    }
                    // Color pads glow in the channel's color (nearest entry
                    // of the pad palette); dark while the channel has none.
                    MidiTarget::ChannelColor { id } => {
                        let Some(c) = cfg.channel(id) else {
                            continue;
                        };
                        match c.color_rgb() {
                            Some((r, g, b)) => crate::midi::color_velocity(r, g, b),
                            None => off,
                        }
                    }
                    _ => continue,
                };
                desired.insert(
                    (b.source.device.clone(), b.source.channel, b.source.number),
                    vel,
                );
            }
        }
        (desired, cfg.midi.off_velocity)
    };
    let mut cache = app.midi_led.borrow_mut();
    let stale: Vec<(String, u8, u8)> = cache
        .keys()
        .filter(|k| !desired.contains_key(*k))
        .cloned()
        .collect();
    for key in stale {
        app.midi.send_note(&key.0, key.1, key.2, off);
        cache.remove(&key);
    }
    for (key, vel) in desired {
        if cache.get(&key) == Some(&vel) {
            continue;
        }
        app.midi.send_note(&key.0, key.1, key.2, vel);
        cache.insert(key, vel);
    }
}

// ---- MIDI learn UI ----------------------------------------------------------

/// Right-clicking a fader or mute opens the MIDI learn dialog for it.
fn attach_learn(app: &Rc<App>, widget: &impl IsA<gtk::Widget>, target: MidiTarget) {
    let gesture = gtk::GestureClick::new();
    gesture.set_button(gtk::gdk::BUTTON_SECONDARY);
    let app = app.clone();
    gesture.connect_pressed(move |_, _, _, _| open_learn_dialog(&app, target));
    widget.add_controller(gesture);
}

fn open_learn_dialog(app: &Rc<App>, target: MidiTarget) {
    let Some(window) = app.window.upgrade() else {
        return;
    };
    if !app.midi.available() {
        app.toasts.add_toast(adw::Toast::new(
            "MIDI is unavailable — the ALSA sequencer could not be opened",
        ));
        return;
    }
    let (profile, desc, bound) = {
        let cfg = app.config.borrow();
        let bindings = if matches!(target, MidiTarget::SelectProfile { .. }) {
            &cfg.midi.global_bindings
        } else {
            &cfg.midi.active().bindings
        };
        (
            cfg.midi.active_profile,
            midi_ui::target_description(&cfg, &target),
            bindings.iter().any(|b| b.target == target),
        )
    };
    let dialog = adw::AlertDialog::builder()
        .heading("Learn MIDI Control")
        .body(format!(
            "Move a fader or press a pad on your MIDI controller to bind it to {desc}."
        ))
        .default_response("cancel")
        .close_response("cancel")
        .build();
    dialog.add_responses(&[("cancel", "Cancel")]);
    if bound {
        dialog.add_responses(&[("clear", "Remove Binding")]);
        dialog.set_response_appearance("clear", adw::ResponseAppearance::Destructive);
    }
    {
        let toasts = app.toasts.clone();
        let dlg = dialog.clone();
        *app.midi_learn.borrow_mut() = Some(LearnRequest {
            target,
            profile,
            done: Box::new(move |source| {
                toasts.add_toast(adw::Toast::new(&format!("Bound to {}", source.label())));
                dlg.close();
            }),
        });
    }
    {
        let app = app.clone();
        dialog.connect_response(Some("clear"), move |_, _| {
            app.config.borrow_mut().midi.unbind(profile, &target);
            schedule_save(&app);
            refresh_leds(&app);
            let hook = app.midi_hook.borrow().clone();
            if let Some(hook) = hook {
                hook();
            }
        });
    }
    {
        let app = app.clone();
        dialog.connect_closed(move |_| {
            *app.midi_learn.borrow_mut() = None;
        });
    }
    dialog.present(Some(&window));
}

fn open_midi_dialog(app: &Rc<App>) {
    if app.midi_hook.borrow().is_some() {
        return;
    }
    let Some(window) = app.window.upgrade() else {
        return;
    };
    let on_changed: Rc<dyn Fn()> = {
        let app = app.clone();
        Rc::new(move || {
            app.midi_pickup.borrow_mut().clear();
            schedule_save(&app);
            refresh_leds(&app);
        })
    };
    let start_learn: Rc<dyn Fn(MidiTarget)> = {
        let app = app.clone();
        Rc::new(move |target| open_learn_dialog(&app, target))
    };
    let (dialog, refresh) = midi_ui::open(
        &window,
        midi_ui::MidiDeps {
            config: app.config.clone(),
            midi: app.midi.clone(),
            on_changed,
            start_learn,
        },
    );
    *app.midi_hook.borrow_mut() = Some(refresh);
    let app = app.clone();
    dialog.connect_closed(move |_| {
        *app.midi_hook.borrow_mut() = None;
    });
}

fn refresh_devices(app: &Rc<App>) {
    let sources = app.manager.sources();
    let running = app.manager.app_names();
    let device = |s: &SourceEntry| (s.description.clone(), s.name.clone());
    let base = InputOptions {
        sources: sources.iter().filter(|s| !s.is_monitor).map(device).collect(),
        monitors: sources.iter().filter(|s| s.is_monitor).map(device).collect(),
        apps: running.clone(),
        ..InputOptions::default()
    };

    let sinks = app.manager.output_sinks();
    let mut sink_items: Vec<(String, Option<String>)> =
        vec![("System Default".to_string(), None)];
    for s in &sinks {
        sink_items.push((s.description.clone(), Some(s.name.clone())));
    }

    {
        let cfg = app.config.borrow();
        let catch_all = cfg.catch_all_channel().map(|c| (c.id, c.name.clone()));
        for (id, strip) in app.strips.borrow().iter() {
            let Some(ch) = cfg.channel(*id) else {
                continue;
            };
            // Apps another channel already captures are shown as taken, so
            // two channels never fight over the same stream.
            let claimed: Vec<(String, String)> = running
                .iter()
                .filter_map(|a| {
                    cfg.channels
                        .iter()
                        .filter(|c| c.id != *id)
                        .find(|c| {
                            c.assignment
                                .as_ref()
                                .is_some_and(|x| x.apps().iter().any(|r| config::app_matches(r, a)))
                        })
                        .map(|c| (a.clone(), c.name.clone()))
                })
                .collect();
            let options = InputOptions {
                device: app.manager.channel_device_label(*id),
                claimed,
                catch_all_owner: catch_all
                    .as_ref()
                    .filter(|(owner, _)| *owner != *id)
                    .map(|(_, name)| name.clone()),
                ..base.clone()
            };
            strip.set_input_options(&options, &ch.assignment);
        }
        app.outputs.set_output_sinks(&sink_items, &cfg);
    }
    *app.sink_items.borrow_mut() = sink_items;
    refresh_mix_labels(app);
}

/// Where a mix can be found, for subtitles: the device a hardware output
/// plays on, the microphone name a virtual microphone appears as.
fn mix_where(app: &App, mix: &MixConfig) -> String {
    let label = app.manager.mix_device_label(mix.id);
    if mix.is_output() {
        label
    } else {
        format!("“{label}”")
    }
}

/// What feeds a channel, for subtitles.
fn describe_channel(manager: &AudioManager, ch: &ChannelConfig) -> String {
    match &ch.assignment {
        None => "No input".to_string(),
        Some(Assignment::Source { name }) => manager
            .source_description(name)
            .unwrap_or_else(|| name.clone()),
        Some(Assignment::App { apps }) => match apps.len() {
            1 => format!("{} — application", apps[0]),
            _ => format!("{} — applications", apps.join(", ")),
        },
        Some(Assignment::CatchAll) => "Every app not assigned to another channel".to_string(),
        Some(Assignment::Virtual) => {
            format!("Virtual device — “{}”", manager.channel_device_label(ch.id))
        }
    }
}

fn update_sidebar(app: &Rc<App>) {
    let cfg = app.config.borrow().clone();
    let manager = app.manager.clone();
    let where_ = |mix: &MixConfig| {
        if mix.is_output() {
            format!("Routed to {}", app.manager.mix_device_label(mix.id))
        } else {
            format!("“{}” microphone", app.manager.mix_device_label(mix.id))
        }
    };
    let describe = move |ch: &ChannelConfig| describe_channel(&manager, ch);
    app.sidebar.update(&cfg, &where_, &describe);
    // The matrix names channels, inputs and devices too (names change on
    // rename, devices when they appear).
    app.matrix.update_labels(&cfg, &|m| mix_where(app, m), &describe);
}

/// Device names changed: refresh every subtitle that shows them.
fn refresh_mix_labels(app: &Rc<App>) {
    let cfg = app.config.borrow().clone();
    app.mix_list.update_subtitles(&cfg, &|m| mix_where(app, m));
    if cfg.ui.advanced && !cfg.ui.matrix {
        app.mix_header.show(&cfg, &|m| mix_where(app, m));
    }
    update_sidebar(app);
}

// ---- Mix views ------------------------------------------------------------------

/// The strip layout the current view asks for.
fn strip_layout(cfg: &Config) -> StripLayout {
    if cfg.ui.advanced {
        StripLayout::Focus {
            focus: cfg.ui.focus_mix,
            others: cfg
                .mixes
                .iter()
                .map(|m| m.id)
                .filter(|id| *id != cfg.ui.focus_mix)
                .collect(),
        }
    } else {
        StripLayout::Columns(cfg.simple_mixes().iter().map(|m| m.id).collect())
    }
}

/// Show what the Simple/Advanced and Faders/Matrix choices ask for.
fn apply_view(app: &Rc<App>) {
    let cfg = app.config.borrow().clone();
    let advanced = cfg.ui.advanced;
    let matrix = advanced && cfg.ui.matrix;
    for w in &app.simple_only {
        w.set_visible(!advanced);
    }
    app.outputs.root.set_visible(!advanced);
    app.strips_scroller.set_vscrollbar_policy(if advanced {
        gtk::PolicyType::Automatic
    } else {
        gtk::PolicyType::Never
    });
    // The mixes sidebar goes with the faders; Matrix mode shows every mix
    // already, so the sidebar hides behind its header toggle there (open if
    // it was open when Matrix mode was last left).
    app.mix_split
        .set_show_sidebar(advanced && (!matrix || cfg.ui.matrix_mixes));
    app.mix_sidebar_toggle.set_visible(matrix);
    app.mix_header.root.set_visible(advanced);
    app.content
        .set_visible_child_name(if matrix { "matrix" } else { "strips" });
    if matrix {
        app.mix_header.show_routing();
    } else if advanced {
        app.mix_header.show(&cfg, &|m| mix_where(app, m));
    }
    app.mix_header
        .view
        .set_active_name(Some(mix_list::view_name(cfg.ui.matrix)));
    app.mix_list.select(cfg.ui.focus_mix);
    let layout = strip_layout(&cfg);
    for (_, strip) in app.strips.borrow().iter() {
        strip.set_layout(&layout, &cfg);
    }
}

/// Mixes were added, removed, renamed, recolored or re-kinded: rebuild
/// every view showing them.
fn rebuild_mix_views(app: &Rc<App>) {
    let cfg = app.config.borrow().clone();
    super::update_mix_css(&cfg);
    app.outputs.rebuild(&cfg);
    app.mix_list.rebuild(&cfg, &|m| mix_where(app, m));
    rebuild_matrix(app);
    // A layout naming the same mixes may still show stale names.
    for (_, strip) in app.strips.borrow().iter() {
        strip.set_layout(&StripLayout::Columns(Vec::new()), &cfg);
    }
    apply_view(app);
    update_sidebar(app);
}

fn rebuild_matrix(app: &Rc<App>) {
    let cfg = app.config.borrow().clone();
    let manager = app.manager.clone();
    app.matrix.rebuild(
        &cfg,
        &|m| mix_where(app, m),
        &move |ch| describe_channel(&manager, ch),
        cfg.channels.len() < MAX_CHANNELS,
    );
}

/// Push one channel's sends into every view showing them. Runs on every
/// fader tick, so it touches only that channel's widgets.
fn sync_channel(app: &Rc<App>, id: u64) {
    let cfg = app.config.borrow();
    let Some(ch) = cfg.channel(id) else {
        return;
    };
    if let Some((_, strip)) = app.strips.borrow().iter().find(|(cid, _)| *cid == id) {
        strip.load_config(ch);
    }
    app.matrix.load_channel(&cfg, id);
}

/// Push the mixes' master levels into every view showing them.
fn sync_masters(app: &Rc<App>) {
    let cfg = app.config.borrow();
    app.outputs.load_config(&cfg);
    app.matrix.load_masters(&cfg);
    app.mix_header.load_config(&cfg);
}

/// Matrix mode keeps its own mixes-sidebar state: note it before leaving
/// (or saving) Matrix mode, since the faders always show the sidebar.
fn note_matrix_sidebar(app: &App, cfg: &mut Config) {
    if cfg.ui.advanced && cfg.ui.matrix {
        cfg.ui.matrix_mixes = app.mix_split.shows_sidebar();
    }
}

/// The window's size and panels, saved when it closes and when the app quits.
fn remember_window(app: &App, window: &adw::ApplicationWindow) {
    let mut cfg = app.config.borrow_mut();
    note_matrix_sidebar(app, &mut cfg);
    cfg.ui.show_devices = app.split.shows_sidebar();
    cfg.ui.maximized = window.is_maximized();
    // GTK keeps the default size at the window's unmaximized size as the
    // user resizes it.
    let (width, height) = window.default_size();
    if width > 0 && height > 0 {
        cfg.ui.window_width = width;
        cfg.ui.window_height = height;
    }
}

fn set_advanced(app: &Rc<App>, advanced: bool) {
    {
        let mut cfg = app.config.borrow_mut();
        if cfg.ui.advanced == advanced {
            return;
        }
        note_matrix_sidebar(app, &mut cfg);
        cfg.ui.advanced = advanced;
    }
    app.view_toggle
        .set_active_name(Some(if advanced { "advanced" } else { "simple" }));
    apply_view(app);
    schedule_save(app);
}

fn set_focus(app: &Rc<App>, mix: MixId) {
    {
        let mut cfg = app.config.borrow_mut();
        if cfg.mix(mix).is_none() {
            return;
        }
        // Picking a mix means looking at its faders.
        if cfg.ui.focus_mix == mix && !cfg.ui.matrix {
            return;
        }
        note_matrix_sidebar(app, &mut cfg);
        cfg.ui.focus_mix = mix;
        cfg.ui.matrix = false;
    }
    apply_view(app);
    schedule_save(app);
}

fn wire_mix_views(app: &Rc<App>) {
    let weak = Rc::downgrade(app);
    app.view_toggle.connect_active_name_notify(move |group| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        if let Some(name) = group.active_name() {
            set_advanced(&app, name == "advanced");
        }
    });
    let weak = Rc::downgrade(app);
    app.mix_header.view.connect_active_name_notify(move |group| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let matrix = group.active_name().is_some_and(|n| n == "matrix");
        {
            let mut cfg = app.config.borrow_mut();
            if cfg.ui.matrix == matrix {
                return;
            }
            note_matrix_sidebar(&app, &mut cfg);
            cfg.ui.matrix = matrix;
        }
        apply_view(&app);
        schedule_save(&app);
    });
    {
        let weak = Rc::downgrade(app);
        *app.mix_list.on_focus.borrow_mut() = Some(Rc::new(move |mix| {
            if let Some(app) = weak.upgrade() {
                set_focus(&app, mix);
            }
        }));
    }
    {
        let mut hooks = app.mix_header.hooks.borrow_mut();
        let weak = Rc::downgrade(app);
        hooks.volume = Some(Rc::new(move |mix, v| {
            if let Some(app) = weak.upgrade() {
                set_master_volume(&app, mix, v);
            }
        }));
        let weak = Rc::downgrade(app);
        hooks.mute = Some(Rc::new(move |mix, muted| {
            if let Some(app) = weak.upgrade() {
                set_master_mute(&app, mix, Some(muted));
            }
        }));
        hooks.learn = Some(learn_hook(app));
    }
    {
        let mut hooks = app.matrix.hooks.borrow_mut();
        let weak = Rc::downgrade(app);
        hooks.volume = Some(Rc::new(move |id, mix, v| {
            if let Some(app) = weak.upgrade() {
                set_send_volume(&app, id, mix, v);
            }
        }));
        let weak = Rc::downgrade(app);
        hooks.mute = Some(Rc::new(move |id, mix, muted| {
            if let Some(app) = weak.upgrade() {
                set_send_mute(&app, id, mix, Some(muted));
            }
        }));
        let weak = Rc::downgrade(app);
        hooks.link = Some(Rc::new(move |id, linked| {
            if let Some(app) = weak.upgrade() {
                set_linked(&app, id, linked);
            }
        }));
        let weak = Rc::downgrade(app);
        hooks.master_volume = Some(Rc::new(move |mix, v| {
            if let Some(app) = weak.upgrade() {
                set_master_volume(&app, mix, v);
            }
        }));
        let weak = Rc::downgrade(app);
        hooks.master_mute = Some(Rc::new(move |mix, muted| {
            if let Some(app) = weak.upgrade() {
                set_master_mute(&app, mix, Some(muted));
            }
        }));
        hooks.learn = Some(learn_hook(app));
    }
}

/// The MIDI-learn callback views attach to right-clicks.
fn learn_hook(app: &Rc<App>) -> Rc<dyn Fn(MidiTarget)> {
    let weak = Rc::downgrade(app);
    Rc::new(move |target| {
        if let Some(app) = weak.upgrade() {
            open_learn_dialog(&app, target);
        }
    })
}

/// How many more microphone mixes the platform can host.
fn mic_available(app: &App, cfg: &Config) -> bool {
    app.manager
        .max_virtual_mics()
        .is_none_or(|max| cfg.mixes.iter().filter(|m| !m.is_output()).count() < max)
}

/// New Mix (`editing: None`) or Edit Mix dialog.
fn open_mix_dialog(app: &Rc<App>, editing: Option<MixId>) {
    let Some(window) = app.window.upgrade() else {
        return;
    };
    let cfg = app.config.borrow().clone();
    if editing.is_none() && cfg.mixes.len() >= config::MAX_MIXES {
        return;
    }
    let weak = Rc::downgrade(app);
    mix_dialog::open(
        &window,
        MixDialogDeps {
            editing,
            mic_available: mic_available(app, &cfg),
            config: cfg,
            sinks: app.sink_items.borrow().clone(),
            on_apply: Box::new(move |req| {
                if let Some(app) = weak.upgrade() {
                    match editing {
                        Some(mix) => edit_mix(&app, mix, req),
                        None => create_mix(&app, req),
                    }
                }
            }),
        },
    );
}

fn create_mix(app: &Rc<App>, req: MixRequest) {
    let id = {
        let mut cfg = app.config.borrow_mut();
        let Some(id) = cfg.add_mix(&req.name, req.kind.clone(), Some(req.color), req.copy_from)
        else {
            return;
        };
        let simple_room = cfg.simple_mixes().len() < config::MAX_SIMPLE_MIXES;
        if let Some(m) = cfg.mix_mut(id) {
            m.show_in_simple = req.show_in_simple && simple_room;
        }
        if req.echo_protection && req.kind == MixKind::VirtualMic {
            for ch in cfg.echo_channels(&req.name) {
                if let Some(c) = cfg.channel_mut(ch) {
                    c.send_mut(id).muted = true;
                }
            }
        }
        if cfg.ui.advanced {
            note_matrix_sidebar(app, &mut cfg);
            cfg.ui.focus_mix = id;
            cfg.ui.matrix = false;
        }
        id
    };
    app.manager.apply_mixes();
    rebuild_mix_views(app);
    schedule_save(app);
    refresh_leds(app);
    let name = app
        .config
        .borrow()
        .mix(id)
        .map(|m| m.name.clone())
        .unwrap_or_default();
    app.toasts.add_toast(adw::Toast::new(&format!("Added {name}")));
}

fn edit_mix(app: &Rc<App>, mix: MixId, req: MixRequest) {
    let (kind_changed, device_changed) = {
        let mut cfg = app.config.borrow_mut();
        let simple_others = cfg
            .mixes
            .iter()
            .filter(|m| m.show_in_simple && m.id != mix)
            .count();
        let Some(m) = cfg.mix_mut(mix) else {
            return;
        };
        let kind_changed = m.is_output() != matches!(req.kind, MixKind::Output { .. });
        let device_changed = !kind_changed && m.kind != req.kind;
        m.name = req.name;
        m.color = Some(req.color);
        if !m.permanent() {
            m.kind = req.kind;
            m.show_in_simple =
                req.show_in_simple && simple_others < config::MAX_SIMPLE_MIXES;
        } else if m.is_output() {
            // The Monitor mix can still change its device.
            if let MixKind::Output { .. } = req.kind {
                m.kind = req.kind;
            }
        }
        (kind_changed, device_changed)
    };
    // Renames recreate the microphone; kind changes swap the output stage.
    app.manager.apply_mixes();
    if kind_changed {
        // The master level moves between the sends and the device loopback.
        let ids: Vec<u64> = app.config.borrow().channels.iter().map(|c| c.id).collect();
        for id in ids {
            app.manager.apply_channel_mix(id, mix);
        }
        app.manager.apply_master(mix);
    }
    if device_changed {
        app.manager.setup_mix_output(mix);
    }
    rebuild_mix_views(app);
    refresh_devices(app);
    schedule_save(app);
}

fn confirm_remove_mix(app: &Rc<App>, mix: MixId) {
    let Some(window) = app.window.upgrade() else {
        return;
    };
    let Some(m) = app.config.borrow().mix(mix).cloned() else {
        return;
    };
    if m.permanent() {
        return;
    }
    let body = if m.is_output() {
        format!("“{}” will stop playing, and every channel’s level in it is lost.", m.name)
    } else {
        format!(
            "The “{}” microphone disappears from every app using it, and every channel’s level in it is lost.",
            m.mic_description()
        )
    };
    let confirm = adw::AlertDialog::builder()
        .heading(format!("Remove {}?", m.name))
        .body(body)
        .default_response("cancel")
        .close_response("cancel")
        .build();
    confirm.add_responses(&[("cancel", "Cancel"), ("remove", "Remove")]);
    confirm.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
    let app = app.clone();
    confirm.connect_response(Some("remove"), move |_, _| {
        if !app.config.borrow_mut().remove_mix(mix) {
            return;
        }
        app.manager.apply_mixes();
        app.midi_pickup.borrow_mut().clear();
        rebuild_mix_views(&app);
        schedule_save(&app);
        refresh_leds(&app);
    });
    confirm.present(Some(&window));
}

// ---- Channel strips (dynamic) -------------------------------------------------

/// Recreate all channel strips from the config. Called on startup and after
/// adding/removing a channel.
fn rebuild_strips(app: &Rc<App>) {
    while let Some(child) = app.strips_box.first_child() {
        app.strips_box.remove(&child);
    }
    let cfg = app.config.borrow().clone();
    let channels = cfg.channels.clone();
    let layout = strip_layout(&cfg);
    let mut strips = Vec::with_capacity(channels.len());
    for ch in &channels {
        let strip = ChannelStrip::new(ch.id);
        strip.set_layout(&layout, &cfg);
        if ch.permanent {
            // Shown but disabled: permanent strips keep the exact same
            // header layout as removable ones.
            strip.remove.set_sensitive(false);
            strip.remove.set_tooltip_text(Some("Built-in channels cannot be removed"));
        }
        wire_strip(app, &strip, ch.id);
        app.strips_box.append(&strip.root);
        app.strip_size_group.add_widget(&strip.root);
        strips.push((ch.id, strip));
    }
    app.strips_box.append(&app.add_button);
    app.add_button.set_visible(channels.len() < MAX_CHANNELS);
    *app.strips.borrow_mut() = strips;
    rebuild_add_menu(app);
    rebuild_matrix(app);
    refresh_devices(app);
}

fn rebuild_add_menu(app: &Rc<App>) {
    app.add_menu.remove_all();
    let templates = app.config.borrow().unused_template_names();
    for name in templates {
        app.add_menu
            .append(Some(name), Some(&format!("win.add-channel('{name}')")));
    }
    app.add_menu
        .append(Some("Custom Channel"), Some("win.add-channel('')"));
    // The catch-all preset, while no channel holds that role yet.
    if app.config.borrow().catch_all_channel().is_none() {
        let section = gio::Menu::new();
        section.append(Some("Other Apps"), Some("win.add-catch-all"));
        app.add_menu.append_section(None, &section);
    }
}

fn wire_strip(app: &Rc<App>, strip: &ChannelStrip, id: u64) {
    // Right-click on any fader or mute binds a MIDI control to it (the
    // strip attaches those itself); on the color button it binds a pad
    // that lights up in the channel's color.
    attach_learn(app, &strip.color, MidiTarget::ChannelColor { id });
    {
        let mut hooks = strip.hooks.borrow_mut();
        let weak = Rc::downgrade(app);
        hooks.volume = Some(Rc::new(move |mix, v| {
            if let Some(app) = weak.upgrade() {
                set_send_volume(&app, id, mix, v);
            }
        }));
        let weak = Rc::downgrade(app);
        hooks.mute = Some(Rc::new(move |mix, muted| {
            if let Some(app) = weak.upgrade() {
                set_send_mute(&app, id, mix, Some(muted));
            }
        }));
        let weak = Rc::downgrade(app);
        hooks.focus = Some(Rc::new(move |mix| {
            if let Some(app) = weak.upgrade() {
                set_focus(&app, mix);
            }
        }));
        hooks.learn = Some(learn_hook(app));
    }
    {
        let weak = Rc::downgrade(app);
        let guard = strip.guard.clone();
        strip.link.connect_toggled(move |btn| {
            if guard.get() {
                return;
            }
            if let Some(app) = weak.upgrade() {
                set_linked(&app, id, btn.is_active());
            }
        });
    }

    {
        let app = app.clone();
        strip.connect_color_changed(move |hex| {
            {
                let mut cfg = app.config.borrow_mut();
                let Some(ch) = cfg.channel_mut(id) else {
                    return;
                };
                ch.color = hex;
            }
            schedule_save(&app);
            refresh_leds(&app);
            rebuild_matrix(&app);
        });
    }

    {
        let app = app.clone();
        let guard = strip.guard.clone();
        strip.name.connect_changed(move |editable| {
            if guard.get() {
                return;
            }
            let text = editable.text().to_string();
            {
                let mut cfg = app.config.borrow_mut();
                let Some(ch) = cfg.channel_mut(id) else {
                    return;
                };
                ch.name = text;
            }
            schedule_save(&app);
            // The sidebar update also renames the channel in the matrix.
            update_sidebar(&app);
            rebuild_add_menu(&app);
            // Once the user stops typing: Virtual/App channels expose a
            // device named after the channel, so rebuild the channel sink;
            // and rebuild the matrix for the tooltips naming the channel.
            let epoch = {
                let mut epochs = app.rename_epoch.borrow_mut();
                let e = epochs.entry(id).or_insert(0);
                *e += 1;
                *e
            };
            let app = app.clone();
            glib::timeout_add_local_once(Duration::from_millis(900), move || {
                if app.rename_epoch.borrow().get(&id) != Some(&epoch) {
                    return;
                }
                let needs_sink = app
                    .config
                    .borrow()
                    .channel(id)
                    .and_then(|c| c.assignment.as_ref())
                    .is_some_and(Assignment::provides_device);
                if needs_sink {
                    app.manager.rebuild_channel(id);
                }
                rebuild_matrix(&app);
            });
        });
    }

    {
        let app = app.clone();
        strip.input.connect_changed(move |assignment| {
            // Only one channel can be the catch-all; taking the role hands
            // the previous holder back its plain virtual device.
            let displaced = {
                let mut cfg = app.config.borrow_mut();
                let displaced = matches!(assignment, Some(Assignment::CatchAll))
                    .then(|| cfg.catch_all_channel().map(|c| c.id))
                    .flatten()
                    .filter(|other| *other != id);
                if let Some(other) = displaced
                    && let Some(ch) = cfg.channel_mut(other)
                {
                    ch.assignment = Some(Assignment::Virtual);
                }
                let Some(ch) = cfg.channel_mut(id) else {
                    return;
                };
                if ch.assignment == assignment {
                    return;
                }
                ch.assignment = assignment;
                displaced
            };
            if let Some(other) = displaced {
                app.manager.rebuild_channel(other);
            }
            app.manager.rebuild_channel(id);
            schedule_save(&app);
            refresh_devices(&app);
            rebuild_matrix(&app);
        });
    }

    {
        let app = app.clone();
        strip.fx.connect_clicked(move |btn| {
            let on_structure = {
                let app = app.clone();
                Rc::new(move |id: u64| {
                    app.manager.apply_channel_effects(id);
                    schedule_save(&app);
                    update_sidebar(&app);
                    let cfg = app.config.borrow();
                    if let Some(ch) = cfg.channel(id)
                        && let Some((_, strip)) =
                            app.strips.borrow().iter().find(|(cid, _)| *cid == id)
                        {
                            strip.update_fx_indicator(ch);
                        }
                })
            };
            let on_control = {
                let app = app.clone();
                Rc::new(move |_id: u64| schedule_save(&app))
            };
            let (dialog, hooks) = effects::open(
                btn,
                EffectsDeps {
                    config: app.config.clone(),
                    manager: app.manager.clone(),
                    on_structure,
                    on_control,
                },
                id,
            );
            *app.fx_dialog.borrow_mut() = Some((id, Rc::new(hooks)));
            let app = app.clone();
            dialog.connect_closed(move |_| {
                let mut open = app.fx_dialog.borrow_mut();
                if open.as_ref().is_some_and(|(did, _)| *did == id) {
                    *open = None;
                }
            });
        });
    }

    {
        let app = app.clone();
        strip.remove.connect_clicked(move |btn| {
            let name = app
                .config
                .borrow()
                .channel(id)
                .map(|c| c.name.clone())
                .unwrap_or_default();
            let confirm = adw::AlertDialog::builder()
                .heading("Remove Channel?")
                .body(format!(
                    "“{name}” will be removed, along with its input assignment, \
                     mix levels and effects."
                ))
                .default_response("cancel")
                .close_response("cancel")
                .build();
            confirm.add_responses(&[("cancel", "Cancel"), ("remove", "Remove")]);
            confirm.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
            let app = app.clone();
            confirm.connect_response(Some("remove"), move |_, _| {
                {
                    let mut cfg = app.config.borrow_mut();
                    cfg.remove_channel(id);
                    cfg.midi.remove_channel_bindings(id);
                }
                app.manager.rebuild_channel(id);
                rebuild_strips(&app);
                schedule_save(&app);
                update_sidebar(&app);
                refresh_leds(&app);
            });
            confirm.present(Some(btn));
        });
    }
}

// ---- Channel settings and preferences ----------------------------------------------

fn open_channel_settings(app: &Rc<App>, id: u64) {
    let Some(window) = app.window.upgrade() else {
        return;
    };
    let on_changed: Rc<dyn Fn()> = {
        let app = app.clone();
        Rc::new(move || {
            schedule_save(&app);
            let cfg = app.config.borrow();
            if let Some(ch) = cfg.channel(id)
                && let Some((_, strip)) = app.strips.borrow().iter().find(|(cid, _)| *cid == id)
            {
                strip.update_fx_indicator(ch);
            }
        })
    };
    channel_settings::open(
        &window,
        channel_settings::ChannelSettingsDeps {
            config: app.config.clone(),
            manager: app.manager.clone(),
            on_changed,
        },
        id,
    );
}

#[cfg(target_os = "linux")]
fn open_preferences(app: &Rc<App>) {
    let Some(window) = app.window.upgrade() else {
        return;
    };
    let on_changed: Rc<dyn Fn()> = {
        let app = app.clone();
        Rc::new(move || schedule_save(&app))
    };
    preferences::open(
        &window,
        preferences::PreferencesDeps {
            config: app.config.clone(),
            manager: app.manager.clone(),
            on_changed,
        },
    );
}

// ---- Outputs section -----------------------------------------------------------

fn wire_outputs(app: &Rc<App>) {
    let mut hooks = app.outputs.hooks.borrow_mut();
    let weak = Rc::downgrade(app);
    hooks.volume = Some(Rc::new(move |mix, v| {
        if let Some(app) = weak.upgrade() {
            set_master_volume(&app, mix, v);
        }
    }));
    let weak = Rc::downgrade(app);
    hooks.mute = Some(Rc::new(move |mix, muted| {
        if let Some(app) = weak.upgrade() {
            set_master_mute(&app, mix, Some(muted));
        }
    }));
    let weak = Rc::downgrade(app);
    hooks.device = Some(Rc::new(move |mix, device| {
        if let Some(app) = weak.upgrade() {
            set_mix_device(&app, mix, device);
        }
    }));
    let weak = Rc::downgrade(app);
    hooks.show_advanced = Some(Rc::new(move || {
        if let Some(app) = weak.upgrade() {
            set_advanced(&app, true);
        }
    }));
    hooks.learn = Some(learn_hook(app));
}

// ---- Setup assistant --------------------------------------------------------

/// First run: present the setup assistant. Later runs: if the system audio
/// drifted away from the recommended setup, show a notice with a shortcut to
/// the assistant. Runs at most once per session, and only while the window
/// is actually visible.
fn maybe_prompt_setup(app: &Rc<App>) {
    if app.setup_prompted.get() {
        return;
    }
    let Some(window) = app.window.upgrade() else {
        return;
    };
    if !window.is_visible()
        || app.stack.visible_child_name().as_deref() != Some("mixer")
    {
        return;
    }
    let (first_run, all_ok) = {
        let cfg = app.config.borrow();
        (!cfg.setup_done, setup::all_ok(&cfg, &app.manager))
    };
    app.setup_prompted.set(true);
    if first_run {
        app.config.borrow_mut().setup_done = true;
        schedule_save(app);
        open_setup(app);
    } else if !all_ok {
        let toast = adw::Toast::builder()
            .title("The system audio setup needs attention")
            .button_label("Review")
            .timeout(0)
            .build();
        {
            let app = app.clone();
            toast.connect_button_clicked(move |_| open_setup(&app));
        }
        app.toasts.add_toast(toast);
    }
}

fn open_setup(app: &Rc<App>) {
    if app.setup_hook.borrow().is_some() {
        return;
    }
    let Some(window) = app.window.upgrade() else {
        return;
    };
    let on_changed: Rc<dyn Fn()> = {
        let app = app.clone();
        Rc::new(move || {
            schedule_save(&app);
            refresh_devices(&app);
            update_sidebar(&app);
        })
    };
    let (dialog, refresh) = setup::open(
        &window,
        setup::SetupDeps {
            config: app.config.clone(),
            manager: app.manager.clone(),
            on_changed,
        },
    );
    *app.setup_hook.borrow_mut() = Some(refresh);
    let app = app.clone();
    dialog.connect_closed(move |_| {
        *app.setup_hook.borrow_mut() = None;
    });
}

// ---- Wave XLR ---------------------------------------------------------------

fn open_wave_xlr(app: &Rc<App>) {
    let Some(window) = app.window.upgrade() else {
        return;
    };
    let on_changed: Rc<dyn Fn()> = {
        let app = app.clone();
        Rc::new(move || schedule_save(&app))
    };
    wave_xlr::open(
        &window,
        wave_xlr::XlrDeps {
            config: app.config.clone(),
            manager: app.manager.clone(),
            on_changed,
        },
    );
}

/// How long the stored Wave XLR startup volumes are enforced after startup
/// or a device (re)appearance. A single write is not enough: the device's
/// node suspends/resumes while the channels wire up, WirePlumber re-applies
/// its own stored route volumes on activation, and the firmware itself
/// occasionally resets to 100% — whichever write lands last wins, so during
/// this window every refresh that shows a drifted volume re-applies ours
/// (each reset raises a change event, so no polling is needed). Afterwards
/// the device's physical controls are left alone.
const XLR_ENFORCE_WINDOW: Duration = Duration::from_secs(15);

fn restore_wave_xlr(app: &Rc<App>) {
    let (mic, out) = {
        let cfg = app.config.borrow();
        (cfg.wave_xlr.mic_volume, cfg.wave_xlr.output_volume)
    };
    let mic_dev = app.manager.wave_xlr_source().map(|s| (s.name, s.volume));
    let out_dev = app.manager.wave_xlr_sink().map(|s| (s.name, s.volume));
    enforce_xlr_volume(mic_dev, mic, &app.xlr_mic_hold, |name, pct| {
        app.manager.set_source_volume(name, pct);
    });
    enforce_xlr_volume(out_dev, out, &app.xlr_out_hold, |name, pct| {
        app.manager.set_sink_volume(name, pct);
    });
}

fn enforce_xlr_volume(
    dev: Option<(String, f64)>,
    stored: Option<f64>,
    hold: &Cell<Option<Instant>>,
    apply: impl Fn(&str, f64),
) {
    let Some((name, current)) = dev else {
        hold.set(None);
        return;
    };
    let deadline = match hold.get() {
        Some(d) => d,
        None => {
            let d = Instant::now() + XLR_ENFORCE_WINDOW;
            hold.set(Some(d));
            d
        }
    };
    if Instant::now() > deadline {
        return;
    }
    if let Some(pct) = stored
        && (current - pct).abs() > 1.0
    {
        apply(&name, pct);
    }
}

/// Write the stored headphone level to the Wave XLR itself, once per
/// appearance and only while the audio server's volume doesn't reach it.
#[cfg(target_os = "linux")]
fn restore_xlr_headphones(app: &Rc<App>) {
    let Some(db) = app.config.borrow().wave_xlr.headphone_db else {
        return;
    };
    // Its sink being there means the driver is done setting its own level.
    let present = app.manager.wave_xlr_sink().is_some_and(|s| !s.hw_volume);
    let node = present.then(crate::wave::xlr::find).flatten();
    if *app.xlr_headphones_restored.borrow() == node {
        return;
    }
    let found = node.is_some();
    *app.xlr_headphones_restored.borrow_mut() = node;
    if found {
        crate::wave::xlr::restore_headphones(db);
    }
}

// ---- Blue Yeti --------------------------------------------------------------

#[cfg(target_os = "linux")]
fn open_blue_yeti(app: &Rc<App>) {
    let Some(window) = app.window.upgrade() else {
        return;
    };
    let on_changed: Rc<dyn Fn()> = {
        let app = app.clone();
        Rc::new(move || schedule_save(&app))
    };
    super::blue_yeti::open(
        &window,
        super::blue_yeti::YetiDeps {
            config: app.config.clone(),
            manager: app.manager.clone(),
            on_changed,
        },
    );
}

/// Write the stored sidetone to a Blue Yeti once per appearance. Nothing
/// else restores it after a replug: the audio server only manages the gain
/// and the headphone volume.
#[cfg(target_os = "linux")]
fn restore_blue_yeti(app: &Rc<App>) {
    let found = crate::yeti::find();
    let address = found.as_ref().map(|y| y.usb_address.clone());
    if *app.yeti_restored.borrow() == address {
        return;
    }
    *app.yeti_restored.borrow_mut() = address;
    if let Some(yeti) = found {
        let stored = app.config.borrow().blue_yeti.clone();
        crate::yeti::restore(yeti, stored.sidetone, stored.sidetone_db);
    }
}

/// Watch connected Elgato Waves for a firmware wedge and restart them (see
/// `crate::wave`).
#[cfg(target_os = "linux")]
fn start_wave_watchdog(app: &Rc<App>) {
    let after_restart: Rc<dyn Fn()> = {
        let app = Rc::downgrade(app);
        Rc::new(move || {
            let Some(app) = app.upgrade() else {
                return;
            };
            // A wedge that hung the audio server can leave the connection
            // failed; the Retry button's job, done for the user.
            if app.stack.visible_child_name().as_deref() == Some("error") {
                app.stack.set_visible_child_name("connecting");
                app.manager.connect_server();
            }
        })
    };
    wave_watchdog::start(wave_watchdog::WatchdogDeps {
        config: app.config.clone(),
        manager: app.manager.clone(),
        window: app.window.clone(),
        toasts: app.toasts.clone(),
        after_restart,
    });
}

// ---- Window actions -------------------------------------------------------------

fn wire_actions(app: &Rc<App>, window: &adw::ApplicationWindow) {
    let autostart = gio::SimpleAction::new_stateful(
        "autostart",
        None,
        &crate::platform::autostart_enabled().to_variant(),
    );
    autostart.connect_activate(|action, _| {
        let enable = !action
            .state()
            .and_then(|s| s.get::<bool>())
            .unwrap_or(false);
        match crate::platform::set_autostart(enable) {
            Ok(()) => action.set_state(&enable.to_variant()),
            Err(e) => eprintln!("gleem-crossfade: could not update autostart entry: {e}"),
        }
    });
    window.add_action(&autostart);

    let add = gio::SimpleAction::new("add-channel", Some(glib::VariantTy::STRING));
    {
        let app = app.clone();
        add.connect_activate(move |_, param| {
            let name = param.and_then(|v| v.str()).unwrap_or("");
            let name = if name.is_empty() { None } else { Some(name) };
            let id = app.config.borrow_mut().add_channel(name);
            if let Some(id) = id {
                app.manager.rebuild_channel(id);
                rebuild_strips(&app);
                schedule_save(&app);
                update_sidebar(&app);
            }
        });
    }
    window.add_action(&add);

    let add_catch_all = gio::SimpleAction::new("add-catch-all", None);
    {
        let app = app.clone();
        add_catch_all.connect_activate(move |_, _| {
            if app.config.borrow().catch_all_channel().is_some() {
                return;
            }
            let id = app
                .config
                .borrow_mut()
                .add_channel_with(Some("Other Apps"), Assignment::CatchAll);
            if let Some(id) = id {
                app.manager.rebuild_channel(id);
                rebuild_strips(&app);
                schedule_save(&app);
                update_sidebar(&app);
            }
        });
    }
    window.add_action(&add_catch_all);

    let add_mix = gio::SimpleAction::new("add-mix", None);
    {
        let app = app.clone();
        add_mix.connect_activate(move |_, _| open_mix_dialog(&app, None));
    }
    window.add_action(&add_mix);

    let edit_mix = gio::SimpleAction::new("edit-mix", Some(glib::VariantTy::UINT32));
    {
        let app = app.clone();
        edit_mix.connect_activate(move |_, param| {
            if let Some(id) = param.and_then(|v| v.get::<u32>()) {
                open_mix_dialog(&app, Some(MixId(id)));
            }
        });
    }
    window.add_action(&edit_mix);

    let remove_mix = gio::SimpleAction::new("remove-mix", Some(glib::VariantTy::UINT32));
    {
        let app = app.clone();
        remove_mix.connect_activate(move |_, param| {
            if let Some(id) = param.and_then(|v| v.get::<u32>()) {
                confirm_remove_mix(&app, MixId(id));
            }
        });
    }
    window.add_action(&remove_mix);

    let channel_settings =
        gio::SimpleAction::new("channel-settings", Some(glib::VariantTy::UINT64));
    {
        let app = app.clone();
        channel_settings.connect_activate(move |_, param| {
            if let Some(id) = param.and_then(|v| v.get::<u64>()) {
                open_channel_settings(&app, id);
            }
        });
    }
    window.add_action(&channel_settings);

    #[cfg(target_os = "linux")]
    {
        let wave_restart = gio::SimpleAction::new_stateful(
            "wave-auto-restart",
            None,
            &app.config.borrow().wave_auto_restart.to_variant(),
        );
        let app = app.clone();
        wave_restart.connect_activate(move |action, _| {
            let enable = !action
                .state()
                .and_then(|s| s.get::<bool>())
                .unwrap_or(false);
            action.set_state(&enable.to_variant());
            app.config.borrow_mut().wave_auto_restart = enable;
            schedule_save(&app);
        });
        window.add_action(&wave_restart);
    }

    #[cfg(target_os = "linux")]
    {
        let preferences = gio::SimpleAction::new("preferences", None);
        let app = app.clone();
        preferences.connect_activate(move |_, _| open_preferences(&app));
        window.add_action(&preferences);
    }

    let midi_action = gio::SimpleAction::new("midi", None);
    {
        let app = app.clone();
        midi_action.connect_activate(move |_, _| open_midi_dialog(&app));
    }
    window.add_action(&midi_action);

    let setup_action = gio::SimpleAction::new("setup", None);
    {
        let app = app.clone();
        setup_action.connect_activate(move |_, _| open_setup(&app));
    }
    window.add_action(&setup_action);

    let xlr_action = gio::SimpleAction::new("wave-xlr", None);
    {
        let app = app.clone();
        xlr_action.connect_activate(move |_, _| open_wave_xlr(&app));
    }
    window.add_action(&xlr_action);

    #[cfg(target_os = "linux")]
    {
        let yeti_action = gio::SimpleAction::new("blue-yeti", None);
        let app = app.clone();
        yeti_action.connect_activate(move |_, _| open_blue_yeti(&app));
        window.add_action(&yeti_action);
    }

    let about = gio::SimpleAction::new("about", None);
    let win_weak = window.downgrade();
    about.connect_activate(move |_, _| {
        if let Some(win) = win_weak.upgrade() {
            let dialog = adw::AboutDialog::builder()
                .application_name("Gleem Crossfade")
                .application_icon("gg.gleem.Crossfade")
                .developer_name("René Preuß")
                // libadwaita renders the Legal page as Pango markup without
                // escaping it; a bare "&" would leave the page empty.
                .copyright(glib::markup_escape_text(
                    "© 2026 Anikeen UG (haftungsbeschränkt) & Co. KG",
                ))
                .version(version())
                .comments(
                    "Multi-mix virtual audio mixer. \
                     Route hardware inputs and applications into independent \
                     monitor, stream and any number of other mixes.",
                )
                .license_type(gtk::License::Apache20)
                .build();
            dialog.present(Some(&win));
        }
    });
    window.add_action(&about);
}

/// win.updates: the dialog. The banner and the tray menu install.
#[cfg(windows)]
fn wire_updates(updates: &Rc<crate::update::Updates>, window: &adw::ApplicationWindow) {
    let action = gio::SimpleAction::new("updates", None);
    let parent = window.downgrade();
    // The action keeps the updates running, as long as the window lives.
    let updates = updates.clone();
    action.connect_activate(move |_, _| {
        if let Some(window) = parent.upgrade() {
            updates.open(&window);
        }
    });
    window.add_action(&action);
}

/// Closing the window only hides it: the virtual devices and all routing
/// keep working in the background. Launching the app again (or activating
/// it from the shell) brings the window back; "Quit" tears everything down.
fn wire_close(app: &Rc<App>, window: &adw::ApplicationWindow) {
    let app = app.clone();
    let notified = Cell::new(false);
    window.connect_close_request(move |win| {
        remember_window(&app, win);
        app.config.borrow().save();
        win.set_visible(false);
        if !notified.replace(true)
            && let Some(gapp) = win.application() {
                let note = gio::Notification::new("Gleem Crossfade is still running");
                note.set_body(Some(
                    "The virtual audio devices stay active in the background. \
                     Use Quit in the main menu to stop them.",
                ));
                gapp.send_notification(Some("gleem-crossfade-background"), &note);
            }
        glib::Propagation::Stop
    });
}

/// app.quit: save, unload everything we created on the audio server, then
/// really exit.
fn wire_quit(app: &Rc<App>, application: &adw::Application, window: &adw::ApplicationWindow) {
    let quit = gio::SimpleAction::new("quit", None);
    let outer_application = application.clone();
    let app = app.clone();
    let application = application.clone();
    let window = window.clone();
    quit.connect_activate(move |_, _| {
        remember_window(&app, &window);
        app.config.borrow().save();
        // Shutting down can take a few seconds (effect hosts save plugin
        // state on their way out); don't leave a dead window on screen.
        window.set_visible(false);
        // Leave controller pads dark instead of frozen at the last state.
        let lit: Vec<(String, u8, u8)> = app.midi_led.borrow_mut().drain().map(|(k, _)| k).collect();
        let off = app.config.borrow().midi.off_velocity;
        for (device, channel, note) in lit {
            app.midi.send_note(&device, channel, note, off);
        }
        let done = Rc::new(Cell::new(false));
        let finish = {
            let application = application.clone();
            let window = window.clone();
            move || {
                window.destroy();
                application.quit();
            }
        };
        {
            let done = done.clone();
            let finish = finish.clone();
            app.manager.shutdown(Box::new(move || {
                if !done.replace(true) {
                    finish();
                }
            }));
        }
        // Safety net for an unresponsive audio server. Longer than the
        // effect hosts' exit grace period (fx::EXIT_GRACE), so a host that
        // hangs is SIGKILLed before we give up waiting on it.
        glib::timeout_add_local_once(Duration::from_millis(6500), move || {
            if !done.replace(true) {
                finish();
            }
        });
    });
    outer_application.add_action(&quit);
}

/// The version About shows; a Windows nightly's is not Cargo.toml's.
fn version() -> String {
    #[cfg(windows)]
    return crate::update::current().to_string();
    #[cfg(not(windows))]
    env!("CARGO_PKG_VERSION").to_string()
}
