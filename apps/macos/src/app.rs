//! The macOS shell. Everything inside the window is drawn by the shared GPU
//! view (`ferrite-ui` + `ferrite-render`); this module starts Ferrite and
//! carries out what the view asks for with what must be native: the window,
//! the theme, menus, file panels, the clipboard and the menu-bar icon. The
//! AppKit classes that feed it events are in `window.rs`.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use dispatch2::DispatchQueue;
use ferrite_api::update::{self, Updater};
use ferrite_api::{Controller, server};
use ferrite_config::{Config, Paths};
use ferrite_engine::{AddOptions, InfoHash, Magnet, Metainfo, QueueMove, Session};
use ferrite_render::Canvas;
use ferrite_ui::APP_NAME;
use ferrite_ui::dialog::{AddDialog, DialogFile, DialogKind};
use ferrite_ui::panels::{Request, Tag};
use ferrite_ui::scene::Rect;
use ferrite_ui::view::{Action, Command, Labels, Theme, View};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{msg_send, sel};
use objc2_app_kit::{
    NSAppearanceCustomization, NSApplication, NSApplicationActivationPolicy, NSColor, NSMenu, NSScreen,
    NSSquareStatusItemLength, NSStatusBar, NSStatusItem, NSWindow, NSWindowOcclusionState,
};
use objc2_foundation::{
    NSBundle, NSDistributedNotificationCenter, NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize, NSTimer,
};
use raw_window_handle::{AppKitDisplayHandle, AppKitWindowHandle, RawDisplayHandle, RawWindowHandle};
use serde_json::Value;
use tokio::runtime::Runtime;

use crate::native::{self, Alert, alert, ns};
use crate::window::{ContentView, Delegate, MainWindow};
use crate::{icon, install, menu};

/// How often the engine is asked for fresh numbers.
const REFRESH_SECONDS: f64 = 0.5;
/// The window's content when first opened, in logical pixels: wide enough
/// for every column.
const FIRST_SIZE: NSSize = NSSize::new(1440.0, 840.0);
/// The smallest it can be made.
const MIN_SIZE: NSSize = NSSize::new(760.0, 440.0);

/// Answers to the view's requests, filled in by the worker thread.
type Answers = Arc<Mutex<VecDeque<(Tag, Result<Value, String>)>>>;

/// Something waiting for the user's answer in the add dialog.
enum Pending {
    Torrent { bytes: Vec<u8> },
    Magnet { uri: String },
    /// Re-select the files of a torrent already in the list.
    SelectFiles { hash: InfoHash },
}

struct App {
    /// Torrents to ask about, one dialog at a time.
    queue: VecDeque<(Pending, AddDialog)>,
    /// What the dialog on screen is about.
    current: Option<Pending>,
    ctrl: Arc<Controller>,
    /// What the panels ask of the control API goes to a worker thread, in
    /// order, so that a slow call (reading a feed, searching indexers)
    /// does not freeze the window.
    requests: mpsc::Sender<Request>,
    answers: Answers,
    state_dir: PathBuf,
    /// Configuration generation the view and shell last synced to.
    generation: u64,
    view: View,
    canvas: Canvas,
    scale: f32,
    updater: Arc<Updater>,
}

/// The AppKit side. It is kept apart from [`App`] because AppKit calls
/// straight back into the shell (a panel runs its own event loop, showing a
/// window paints it), and that must never happen with the app borrowed.
struct Shell {
    window: Retained<MainWindow>,
    view: Retained<ContentView>,
    delegate: Retained<Delegate>,
    /// The menu-bar icon, while it is shown.
    status: RefCell<Option<Retained<NSStatusItem>>>,
    /// Set once the application has finished launching and the window is
    /// where it should be: shown, minimized or hidden.
    launched: Cell<bool>,
}

/// What `run` leaves for `launched` to do, once AppKit is up.
struct Launch {
    hidden: bool,
    sources: Vec<String>,
    notices: Vec<String>,
}

thread_local! {
    // Events can arrive while one is being handled (a modal panel pumps
    // them), so every access goes through `with_app`, which skips instead
    // of panicking.
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static SHELL: OnceCell<Shell> = const { OnceCell::new() };
    static LAUNCH: RefCell<Option<Launch>> = const { RefCell::new(None) };
    /// Sources handed over by the system, waiting for `add_deferred`.
    static DEFERRED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Kept here so that `shutdown` can wind it down: `NSApplication::run`
    /// never returns to `run`.
    static RUNTIME: RefCell<Option<Runtime>> = const { RefCell::new(None) };
    /// Set when the app quits in order to start the updated one.
    static RESTART: Cell<bool> = const { Cell::new(false) };
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| cell.try_borrow_mut().ok().and_then(|mut app| app.as_mut().map(f)))
}

fn shell<R>(f: impl FnOnce(&Shell) -> R) -> Option<R> {
    SHELL.with(|cell| cell.get().map(f))
}

fn window() -> Option<Retained<MainWindow>> {
    shell(|s| s.window.clone())
}

/// The name a second launch broadcasts to bring the first one forward.
fn show_request(state_dir: &Path) -> String {
    format!("FerriteShow-{}", native::instance_tag(state_dir))
}

pub fn run() {
    let mtm = native::mtm();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `bundle.sh` gets the icon of the app bundle this way.
    if args.first().is_some_and(|a| a == "--write-iconset") {
        let written = args.get(1).ok_or("usage: --write-iconset <folder>".to_string());
        if let Err(e) = written.and_then(|dir| icon::write_iconset(Path::new(dir))) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }

    let ns_app = NSApplication::sharedApplication(mtm);
    // A bare binary is not an app to macOS until it says so: without this
    // it has no Dock icon and no menu bar. A bundle says it in Info.plist.
    ns_app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    native::repeat_held_keys();

    let rt = match ferrite_engine::runtime() {
        Ok(rt) => rt,
        Err(e) => return alert(&format!("{APP_NAME} could not start\n\n{e}"), Alert::Error),
    };
    let paths = Paths::detect();
    let start_hidden = args.iter().any(|a| a == "--minimized");
    // The running Ferrite may have another working directory.
    let sources: Vec<String> = args
        .into_iter()
        .filter(|a| !a.starts_with('-'))
        .map(|a| match std::path::absolute(&a) {
            Ok(path) if Magnet::parse(&a).is_err() => path.to_string_lossy().into_owned(),
            _ => a,
        })
        .collect();

    // One instance per profile: a second launch hands its torrents to the
    // first and brings its window forward.
    if !native::claim_instance(&paths.state_dir) {
        let errors: Vec<String> =
            sources.iter().filter_map(|s| server::forward_add(&paths.state_dir, s).err()).collect();
        unsafe {
            NSDistributedNotificationCenter::defaultCenter().postNotificationName_object_userInfo_deliverImmediately(
                &ns(&show_request(&paths.state_dir)),
                None,
                None,
                true,
            );
        }
        if let Some(e) = errors.first() {
            alert(e, Alert::Warning);
        }
        return;
    }

    // A config file that does not parse is left alone and reported.
    let (config, config_error) = match Config::load(&paths.config_file) {
        Ok(c) => (c, None),
        Err(e) => (Config::default(), Some(e)),
    };
    if config_error.is_none() && !paths.config_file.exists() {
        let _ = config.save(&paths.config_file);
    }
    let session = match Session::new(config.session_config(&paths.state_dir), rt.handle().clone()) {
        Ok(s) => s,
        Err(e) => return alert(&format!("{APP_NAME} could not start\n\n{e}"), Alert::Error),
    };
    let agents = config.agents.clone();
    let interface = config.interface.clone();
    let ctrl = Arc::new(Controller::new(session, config, paths.config_file.clone()));
    ctrl.start_background();
    let updater = {
        let ctrl = ctrl.clone();
        Updater::start(rt.handle(), move || ctrl.config().interface.updates, install::update_target(&paths.state_dir))
    };
    let control_error = agents
        .enabled
        .then(|| server::start(ctrl.clone(), rt.handle(), &paths.state_dir, agents.port).err())
        .flatten();
    // The web interface is opt-in on the desktop, and only with a password:
    // there is no console here to show a temporary one.
    let web = ctrl.config().web;
    if web.enabled && !web.password.is_empty() {
        if let Ok(bind) = web.bind.parse() {
            let _ = ferrite_api::web::start(ctrl.clone(), rt.handle(), bind, web.port);
        }
    }

    NSWindow::setAllowsAutomaticWindowTabbing(false, mtm);
    // As large as the list likes, but not larger than the screen.
    let screen = NSScreen::mainScreen(mtm).map_or(FIRST_SIZE, |s| s.visibleFrame().size);
    let first = NSSize::new(FIRST_SIZE.width.min(screen.width - 80.0), FIRST_SIZE.height.min(screen.height - 120.0));
    let window = MainWindow::new(mtm, first);
    window.setTitle(&ns(APP_NAME));
    window.setContentMinSize(MIN_SIZE);
    // The title bar takes the colour of the toolbar under it; see `apply_theme`.
    window.setTitlebarAppearsTransparent(true);
    window.center();
    // Where the window was the last time, if there was one.
    window.setFrameAutosaveName(&ns("FerriteMain"));
    let view = ContentView::new(mtm, NSRect::new(NSPoint::ZERO, first));
    window.setContentView(Some(&view));
    window.makeFirstResponder(Some(&view));

    let size = view.bounds().size;
    let pixels = view.convertRectToBacking(view.bounds()).size;
    let scale = if size.width > 0.0 { (pixels.width / size.width) as f32 } else { 1.0 };
    let handle = AppKitWindowHandle::new(NonNull::from(&*view).cast());
    let canvas = unsafe {
        Canvas::for_window(
            RawWindowHandle::AppKit(handle),
            RawDisplayHandle::AppKit(AppKitDisplayHandle::new()),
            pixels.width.round() as u32,
            pixels.height.round() as u32,
        )
    };
    let canvas = match canvas {
        Ok(c) => c,
        Err(e) => return alert(&format!("Could not initialise the GPU renderer\n\n{e}"), Alert::Error),
    };

    let mut ui = View::new(Theme::dark());
    ui.resize(size.width as f32, size.height as f32);
    ui.config_path = paths.config_file.to_string_lossy().into_owned();
    let cli = std::env::current_exe().ok().and_then(|p| Some(p.parent()?.join("ferrite-cli")));
    ui.agent_command = format!(
        "claude mcp add ferrite -- \"{}\" mcp",
        cli.map_or("ferrite-cli".into(), |p| p.to_string_lossy().into_owned())
    );
    let (requests, answers) = start_worker(ctrl.clone());
    APP.with(|cell| {
        *cell.borrow_mut() = Some(App {
            queue: VecDeque::new(),
            current: None,
            ctrl,
            requests,
            answers,
            state_dir: paths.state_dir.clone(),
            generation: u64::MAX,
            view: ui,
            canvas,
            scale,
            updater,
        });
    });

    let delegate = Delegate::new(mtm);
    let target: &AnyObject = delegate.as_ref();
    ns_app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    menu::install(&ns_app, ProtocolObject::from_ref(&*delegate), mtm);
    unsafe {
        NSDistributedNotificationCenter::defaultCenter().addObserver_selector_name_object(
            target,
            sel!(showRequested:),
            Some(&ns(&show_request(&paths.state_dir))),
            None,
        );
        let timer =
            NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(REFRESH_SECONDS, target, sel!(tick:), None, true);
        // An idle app should let the processor sleep; nobody notices the
        // numbers arriving a moment late.
        timer.setTolerance(REFRESH_SECONDS / 5.0);
        // The common modes, so the list keeps up while a menu is open or
        // the window is being resized.
        NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
    }
    SHELL.with(|cell| {
        let _ = cell.set(Shell { window, view, delegate, status: RefCell::new(None), launched: Cell::new(false) });
    });
    sync_config();

    let mut notices = Vec::new();
    if let Some(e) = config_error {
        notices.push(format!(
            "The configuration file could not be read, so default settings are in use\n\n{}\n\n{e}",
            paths.config_file.display()
        ));
    }
    if let Some(e) = control_error {
        notices.push(format!("Remote control for the CLI and AI agents is unavailable\n\n{e}"));
    }
    LAUNCH.set(Some(Launch { hidden: start_hidden || interface.start_minimized, sources, notices }));
    RUNTIME.set(Some(rt));

    // Returns only by ending the process; `shutdown` is the way out.
    ns_app.run();
}

/// The application has finished launching: put the window where it should
/// be and deal with what was on the command line.
pub fn launched() {
    let Some(launch) = LAUNCH.take() else { return };
    let mtm = native::mtm();
    // An app bundle brings its icon; a bare binary gets the generic one.
    if NSBundle::mainBundle().bundleIdentifier().is_none() {
        let icon = icon::app_icon();
        unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(icon.as_deref()) };
    }
    if launch.hidden {
        // With a tray option on, the window stays hidden and is reachable
        // from the menu-bar icon; otherwise it waits in the Dock.
        if !close_hides() && !minimize_hides() {
            if let Some(window) = window() {
                window.miniaturize(None);
            }
        }
    } else {
        restore_window();
    }
    shell(|s| s.launched.set(true));
    update_status_item();
    // Torrents or magnet links passed on the command line.
    add_sources(&launch.sources);
    refresh();
    for notice in &launch.notices {
        alert(notice, Alert::Warning);
    }
}

/// The window was closed.
pub fn quit() {
    NSApplication::sharedApplication(native::mtm()).terminate(None);
}

/// The application is about to quit, for whatever reason.
pub fn shutdown() {
    shell(|s| {
        if let Some(item) = s.status.borrow_mut().take() {
            NSStatusBar::systemStatusBar().removeStatusItem(&item);
        }
    });
    // The canvas (and its surface) goes before the runtime winds down.
    let app = APP.with(|cell| cell.try_borrow_mut().ok().and_then(|mut app| app.take()));
    if let Some(app) = app {
        server::stop(&app.state_dir);
        app.ctrl.session.shutdown();
    }
    // Give trackers a moment to hear "stopped" and resume data to flush.
    if let Some(rt) = RUNTIME.take() {
        rt.shutdown_timeout(Duration::from_secs(2));
    }
    if RESTART.get() {
        install::relaunch();
    }
}

// ---- the window ------------------------------------------------------------

/// Whether anything of the window can be seen. Nothing is drawn while it
/// cannot: a hidden window gets no frames to draw into, and asking for one
/// would hold up the whole app until it is shown again.
fn window_showing() -> bool {
    window().is_some_and(|w| w.isVisible() && w.occlusionState().contains(NSWindowOcclusionState::Visible))
}

/// Ask AppKit for a frame; `paint` follows. Several requests before the
/// next frame make one.
fn invalidate() {
    shell(|s| s.view.setNeedsDisplay(true));
}

/// Draw the view. Where the pointer was put in a text field, only the
/// renderer can say which character is there. It says so while drawing; the
/// caret then moves, and the frame is drawn once more to show it there.
fn draw(app: &mut App) {
    for _ in 0..2 {
        let scene = app.view.scene();
        app.canvas.render(&scene, app.scale);
        if !app.view.edited(app.canvas.edited()) {
            break;
        }
    }
}

pub fn paint() {
    if window_showing() {
        with_app(draw);
    }
}

/// The view changed size, or moved to a display of another pixel density.
pub fn resized() {
    let Some((size, pixels)) = shell(|s| (s.view.bounds().size, s.view.convertRectToBacking(s.view.bounds()).size))
    else {
        return;
    };
    let showing = window_showing();
    with_app(|app| {
        if size.width > 0.0 {
            app.scale = (pixels.width / size.width) as f32;
        }
        app.canvas.resize(pixels.width.round() as u32, pixels.height.round() as u32);
        app.view.resize(size.width as f32, size.height as f32);
        // Render right away so the content tracks a live resize.
        if showing {
            draw(app);
        }
    });
}

/// The window came back into view: what it shows may be stale.
pub fn uncovered() {
    if window_showing() {
        refresh();
        invalidate();
    }
}

/// Follow the theme setting: pick the view's colours, and pin the window to
/// light or dark so that its title bar matches (or let it follow the system).
pub fn apply_theme() {
    let Some(choice) = with_app(|app| app.ctrl.config().interface.theme) else { return };
    let Some(window) = window() else { return };
    let dark = match choice.as_str() {
        "dark" => true,
        "light" => false,
        _ => native::system_prefers_dark(),
    };
    let pinned = if choice == "dark" || choice == "light" { native::appearance(dark) } else { None };
    window.setAppearance(pinned.as_deref());
    let theme = if dark { Theme::dark() } else { Theme::light() };
    let panel = theme.panel;
    with_app(|app| app.view.theme = theme);
    // The title bar is transparent; this is what shows through it.
    let channel = |c: u8| c as f64 / 255.0;
    window.setBackgroundColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
        channel(panel.0),
        channel(panel.1),
        channel(panel.2),
        1.0,
    )));
    invalidate();
}

/// Bring the view and the shell in line with the current configuration.
/// Runs at startup and whenever the config changes, whoever changed it:
/// the Settings page, an agent, or an edit to the file.
fn sync_config() {
    let config = with_app(|app| {
        let config = app.ctrl.config();
        app.generation = app.ctrl.generation();
        app.view.set_config(config.clone());
        config
    });
    let Some(config) = config else { return };
    apply_theme();
    native::set_start_on_login(config.interface.start_on_login);
    let default_app = with_app(|app| install::set_default_app(&app.state_dir, config.interface.default_app));
    if default_app == Some(false) {
        with_app(|app| app.view.toast("macOS did not make Ferrite the app that opens torrents", false));
    }
    update_status_item();
    invalidate();
}

pub fn close_hides() -> bool {
    with_app(|app| app.ctrl.config().interface.close_to_tray) == Some(true)
}

pub fn minimize_hides() -> bool {
    with_app(|app| app.ctrl.config().interface.minimize_to_tray) == Some(true)
}

/// Show the menu-bar icon while it is useful: when a tray option is on, or
/// the window is hidden and the icon is the only way back.
fn update_status_item() {
    let mtm = native::mtm();
    let Some(wanted) = with_app(|app| {
        let ui = app.ctrl.config().interface;
        ui.minimize_to_tray || ui.close_to_tray
    }) else {
        return;
    };
    shell(|s| {
        // Before launch the window is not shown yet, but it is about to be.
        if !s.launched.get() {
            return;
        }
        let reachable = s.window.isVisible() || s.window.isMiniaturized();
        let mut status = s.status.borrow_mut();
        if (wanted || !reachable) == status.is_some() {
            return;
        }
        let bar = NSStatusBar::systemStatusBar();
        if let Some(item) = status.take() {
            bar.removeStatusItem(&item);
            return;
        }
        let item = bar.statusItemWithLength(NSSquareStatusItemLength);
        if let Some(button) = item.button(mtm) {
            button.setImage(icon::menu_bar_icon().as_deref());
            button.setToolTip(Some(&ns(APP_NAME)));
        }
        item.setMenu(Some(&menu::status_menu(s.delegate.as_ref(), mtm)));
        *status = Some(item);
    });
}

/// Take the window off the screen; the menu-bar icon brings it back.
pub fn hide_window() {
    if let Some(window) = window() {
        window.orderOut(None);
    }
    update_status_item();
}

pub fn restore_window() {
    let Some(window) = window() else { return };
    if window.isMiniaturized() {
        window.deminiaturize(None);
    }
    window.makeKeyAndOrderFront(None);
    #[allow(deprecated)] // `activate` needs macOS 14.
    NSApplication::sharedApplication(native::mtm()).activateIgnoringOtherApps(true);
    update_status_item();
    refresh();
    invalidate();
}

/// Ferrite > Settings…
pub fn show_settings() {
    restore_window();
    with_app(|app| {
        if !app.view.settings_open() {
            app.view.open_settings();
        }
    });
    invalidate();
}

// ---- input -----------------------------------------------------------------

/// Hand an event to the view that only says whether to repaint.
pub fn input(f: impl FnOnce(&mut View) -> bool) {
    if with_app(|app| f(&mut app.view)) == Some(true) {
        invalidate();
    }
    send_requests();
}

/// Hand an event to the view and carry out what it asks for.
pub fn act(f: impl FnOnce(&mut View) -> Action) {
    perform(with_app(|app| f(&mut app.view)));
}

/// Whether the settings, a panel or a dialog cover the list, and whether
/// typed characters belong to a text field.
pub fn input_state() -> (bool, bool) {
    with_app(|app| {
        (app.view.settings_open() || app.view.dialog_open() || app.view.panel_open(), app.view.wants_text())
    })
    .unwrap_or((false, false))
}

/// Whether text is selected in the field being edited.
pub fn text_selected() -> bool {
    with_app(|app| app.view.selected_text().is_some()) == Some(true)
}

/// Edit > Copy: the selected text of the field being edited.
pub fn copy_text() {
    if let Some(text) = with_app(|app| app.view.selected_text()).flatten() {
        native::set_clipboard_text(&text);
    }
}

/// Edit > Cut.
pub fn cut_text() {
    if let Some(text) = with_app(|app| app.view.cut_text()).flatten() {
        native::set_clipboard_text(&text);
        invalidate();
    }
}

/// Where the caret of the field being edited was last drawn, in the logical
/// pixels of the view.
pub fn caret() -> Option<Rect> {
    with_app(|app| app.view.caret()).flatten()
}

/// Whether Edit > Find has a field to go to: the search of the list, or the
/// settings' own while that page is open. A panel or a dialog covers both.
pub fn can_find() -> bool {
    with_app(|app| !app.view.dialog_open() && !app.view.panel_open()) == Some(true)
}

/// Edit > Find: put the caret in the search field.
pub fn focus_search() {
    if with_app(|app| app.view.focus_search()) == Some(true) {
        invalidate();
    }
}

// ---- panels ----------------------------------------------------------------

/// Start the thread that carries out the view's requests.
fn start_worker(ctrl: Arc<Controller>) -> (mpsc::Sender<Request>, Answers) {
    let (tx, rx) = mpsc::channel::<Request>();
    let answers = Answers::default();
    let out = answers.clone();
    std::thread::spawn(move || {
        // Ends when the app, and with it the sender, is gone.
        for request in rx {
            let result = ferrite_api::call(&ctrl, request.method, &request.params);
            out.lock().unwrap().push_back((request.tag, result));
            // The view lives on the main thread.
            DispatchQueue::main().exec_async(take_answers);
        }
    });
    (tx, answers)
}

/// Hand what the view has asked for to the worker.
fn send_requests() {
    with_app(|app| {
        for request in app.view.take_requests() {
            let _ = app.requests.send(request);
        }
    });
}

/// Give the view the answers that have come in.
fn take_answers() {
    let any = with_app(|app| {
        let answers: Vec<_> = app.answers.lock().unwrap().drain(..).collect();
        let any = !answers.is_empty();
        for (tag, result) in answers {
            app.view.response(tag, result);
        }
        any
    });
    if any == Some(true) {
        send_requests();
        refresh();
        invalidate();
    }
}

/// The refresh timer: settings changed by an agent or by editing the config
/// file, and fresh numbers from the engine.
pub fn tick() {
    let stale = with_app(|app| {
        app.ctrl.tick();
        app.ctrl.generation() != app.generation
    });
    if stale == Some(true) {
        sync_config();
    }
    // Notifications time out, and an open details panel follows its torrent.
    if with_app(|app| app.view.tick()) == Some(true) {
        invalidate();
    }
    // Answers that arrived while the app was busy with something else.
    take_answers();
    send_requests();
    // Nothing to draw while hidden; coming back into view repaints.
    if window_showing() {
        refresh();
    }
}

/// Pull a fresh snapshot from the engine into the view; repaint if it differs.
fn refresh() {
    let changed = with_app(|app| {
        let torrents = app.ctrl.session.torrents();
        // Categories and tags live in the controller, not the engine.
        let labels: HashMap<InfoHash, Labels> = torrents
            .iter()
            .map(|t| (t.info_hash, Labels { category: app.ctrl.category_of(&t.info_hash), tags: app.ctrl.tags_of(&t.info_hash) }))
            .filter(|(_, l)| !l.category.is_empty() || !l.tags.is_empty())
            .collect();
        let categories = app.ctrl.categories().into_keys().collect();
        let relabelled = app.view.set_labels(labels, categories, app.ctrl.tags());
        if let Some(error) = app.updater.take_error() {
            app.view.toast(error, false);
        }
        let notice = match app.updater.state() {
            update::State::Idle => None,
            update::State::Available { version } if app.updater.can_install() => Some((format!("Update to {version}"), true)),
            update::State::Available { version } => Some((format!("Ferrite {version} is out"), true)),
            update::State::Working { version } => Some((format!("Updating to {version}…"), false)),
            update::State::Ready { .. } => Some(("Restart to finish updating".to_string(), true)),
        };
        let noticed = app.view.set_update(notice);
        app.view.set_data(torrents, app.ctrl.session.dht_nodes(), app.ctrl.session.listen_port()) || relabelled || noticed
    });
    if changed == Some(true) {
        invalidate();
    }
}

/// The update notice was clicked: what that means depends on how far the
/// update has come.
fn update_clicked() {
    let Some(updater) = with_app(|app| app.updater.clone()) else { return };
    match updater.state() {
        update::State::Available { .. } if updater.can_install() => {
            updater.install();
            refresh();
        }
        // This copy does not replace itself: show where the new one is.
        update::State::Available { .. } => native::open_url(&format!("{}/latest", update::RELEASES)),
        update::State::Ready { .. } => {
            RESTART.set(true);
            quit();
        }
        _ => {}
    }
}

/// Apply one setting chosen on the Settings page.
fn set_setting(key: &str, value: &str) {
    match with_app(|app| app.ctrl.set(key, value)) {
        Some(Err(e)) => {
            with_app(|app| app.view.setting_rejected(key, e));
            invalidate();
        }
        _ => sync_config(),
    }
}

// ---- adding torrents -------------------------------------------------------

/// Add sources once the event being handled is over: they come from the
/// system (a drop, a file opened in the Finder, a link clicked in a
/// browser) at moments when a dialog or an error message would be in the way.
pub fn add_later(sources: Vec<String>) {
    if sources.is_empty() {
        return;
    }
    DEFERRED.with_borrow_mut(|deferred| deferred.extend(sources));
    shell(|s| {
        let delegate: &AnyObject = s.delegate.as_ref();
        let nothing: Option<&AnyObject> = None;
        let _: () = unsafe { msg_send![delegate, performSelector: sel!(addDeferred:), withObject: nothing, afterDelay: 0.0f64] };
    });
}

pub fn add_deferred() {
    let sources = DEFERRED.take();
    add_sources(&sources);
}

/// What to add: the bytes of a `.torrent`, or a magnet link.
enum Source<'a> {
    Torrent(&'a [u8]),
    Magnet(&'a str),
}

/// How to add it. Without a save path the category's applies, then the default.
#[derive(Default)]
struct Choices {
    save_dir: Option<PathBuf>,
    category: String,
    tags: Vec<String>,
    /// `None` follows the "add paused" setting.
    paused: Option<bool>,
    skip: Vec<bool>,
}

/// Add one torrent the way the control API does: in the folder for
/// incomplete downloads if one is set, with its category and tags.
fn add_one(ctrl: &Controller, source: Source, choices: Choices) -> Result<(), String> {
    let category = choices.category.trim();
    let save = choices.save_dir.or_else(|| ctrl.category_save_path(category));
    let (save_dir, move_to) = ctrl.destination(save);
    let session = &ctrl.session;
    let hash = match source {
        Source::Torrent(bytes) => session
            .add_torrent_with(bytes, AddOptions { save_dir, paused: choices.paused, skip: choices.skip, skip_check: false })
            .map_err(|e| e.to_string())?,
        Source::Magnet(uri) => {
            let hash = session.add_magnet(uri, save_dir).map_err(|e| e.to_string())?;
            match choices.paused {
                Some(true) => session.pause(&hash).map_err(|e| e.to_string())?,
                Some(false) => session.resume(&hash).map_err(|e| e.to_string())?,
                None => {}
            }
            hash
        }
    };
    ctrl.move_when_complete(&hash, move_to);
    ctrl.add_tags(&hash, &choices.tags);
    if !category.is_empty() {
        ctrl.set_category(&hash, category)?;
    }
    Ok(())
}

/// Add `.torrent` paths and magnet links, reporting failures in one message.
/// Unless turned off in the settings, each one is first shown in the add
/// dialog, where the save path and files can be chosen.
fn add_sources(sources: &[String]) {
    if sources.is_empty() {
        return;
    }
    let errors = with_app(|app| {
        let config = app.ctrl.config();
        let save_dir = config.downloads.save_path.to_string_lossy().into_owned();
        let start = !config.downloads.start_paused;
        let mut errors = Vec::new();
        for src in sources {
            let label = || {
                let name = PathBuf::from(src).file_name().map(|n| n.to_string_lossy().into_owned());
                name.unwrap_or_else(|| src.chars().take(60).collect())
            };
            let result = if let Ok(magnet) = Magnet::parse(src) {
                if config.downloads.add_dialog {
                    let name = magnet.name.clone().unwrap_or_else(|| ferrite_engine::hex(&magnet.info_hash));
                    let dialog = AddDialog::new(DialogKind::Add, name, save_dir.clone(), Vec::new(), start);
                    app.queue.push_back((Pending::Magnet { uri: src.clone() }, dialog));
                    Ok(())
                } else {
                    add_one(&app.ctrl, Source::Magnet(src), Choices::default())
                }
            } else {
                std::fs::read(src).map_err(|e| e.to_string()).and_then(|bytes| {
                    if !config.downloads.add_dialog {
                        return add_one(&app.ctrl, Source::Torrent(&bytes), Choices::default());
                    }
                    let meta = Metainfo::from_bytes(&bytes).map_err(|e| e.to_string())?;
                    let files = meta
                        .files
                        .iter()
                        .map(|f| DialogFile { path: f.path.to_string_lossy().into_owned(), length: f.length, wanted: true })
                        .collect();
                    let dialog = AddDialog::new(DialogKind::Add, meta.name.clone(), save_dir.clone(), files, start);
                    app.queue.push_back((Pending::Torrent { bytes }, dialog));
                    Ok(())
                })
            };
            if let Err(e) = result {
                errors.push(format!("{}: {e}", label()));
            }
        }
        errors
    })
    .unwrap_or_default();
    next_dialog();
    refresh();
    match errors.as_slice() {
        [] => {}
        [one] => alert(&format!("The torrent could not be added\n\n{one}"), Alert::Warning),
        many => alert(&format!("{} torrents could not be added\n\n{}", many.len(), many.join("\n")), Alert::Warning),
    }
}

/// Put the next queued dialog on screen, if none is showing.
fn next_dialog() {
    let shown = with_app(|app| {
        if app.view.dialog_open() {
            return false;
        }
        let Some((pending, dialog)) = app.queue.pop_front() else { return false };
        app.current = Some(pending);
        app.view.open_dialog(dialog);
        true
    });
    if shown == Some(true) {
        // The window may be minimized or hidden (a file opened in the Finder, a drop).
        restore_window();
    }
}

/// The dialog was confirmed (or dismissed): carry out what it was about.
fn finish_dialog(confirmed: bool) {
    let error = with_app(|app| {
        let dialog = app.view.take_dialog()?;
        let pending = app.current.take()?;
        if !confirmed {
            return None;
        }
        // A save path left as it was offered gives way to the category's.
        let offered = app.ctrl.config().downloads.save_path.to_string_lossy().into_owned();
        let typed = dialog.save_dir.trim();
        let choices = Choices {
            save_dir: (!typed.is_empty() && typed != offered).then(|| PathBuf::from(typed)),
            category: dialog.category.clone(),
            tags: dialog.tags.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect(),
            paused: Some(!dialog.start),
            skip: dialog.skip(),
        };
        let result = match pending {
            Pending::Torrent { bytes } => add_one(&app.ctrl, Source::Torrent(&bytes), choices),
            Pending::Magnet { uri } => add_one(&app.ctrl, Source::Magnet(&uri), choices),
            Pending::SelectFiles { hash } => app.ctrl.session.set_skipped(&hash, &dialog.skip()).map_err(|e| e.to_string()),
        };
        result.err().map(|e| format!("{}\n\n{e}", dialog.name))
    })
    .flatten();
    next_dialog();
    refresh();
    invalidate();
    if let Some(e) = error {
        alert(&e, Alert::Warning);
    }
}

/// Open the file selection of the selected torrent.
fn select_files() {
    let opened = with_app(|app| {
        let hash = app.view.selected().into_iter().next()?;
        let files = app.ctrl.session.files(&hash).ok()?;
        if files.is_empty() {
            return Some(false);
        }
        let name = app.view.status(&hash).map(|t| t.name.clone()).unwrap_or_default();
        let files = files
            .iter()
            .map(|f| DialogFile { path: f.path.to_string_lossy().into_owned(), length: f.length, wanted: !f.skipped })
            .collect();
        app.queue.push_back((
            Pending::SelectFiles { hash },
            AddDialog::new(DialogKind::SelectFiles, name, String::new(), files, true),
        ));
        Some(true)
    })
    .flatten();
    match opened {
        Some(true) => next_dialog(),
        Some(false) => alert(
            "The file list is not known yet\n\nIt becomes available when the torrent's metadata has been fetched.",
            Alert::Info,
        ),
        None => {}
    }
}

fn add_magnet_from_clipboard() {
    let links: Vec<String> = native::clipboard_text()
        .unwrap_or_default()
        .split_whitespace()
        .filter(|s| Magnet::parse(s).is_ok())
        .map(str::to_string)
        .collect();
    if links.is_empty() {
        alert(
            "There is no magnet link on the clipboard\n\nCopy a magnet link (or an info-hash), then press Command-V or click Add magnet.",
            Alert::Info,
        );
    } else {
        add_sources(&links);
    }
}

// ---- commands and actions --------------------------------------------------

/// The menu-bar icon's "Pause All" and "Resume All".
pub fn set_all_paused(paused: bool) {
    with_app(|app| {
        for t in app.ctrl.session.torrents() {
            let _ = if paused { app.ctrl.session.pause(&t.info_hash) } else { app.ctrl.session.resume(&t.info_hash) };
        }
    });
    refresh();
}

/// Carry out a command. Runs outside `with_app` wherever a panel or an
/// alert may open, since those handle events of their own.
pub fn command(cmd: Command) {
    match cmd {
        Command::AddTorrent => add_sources(&native::pick_torrents(true)),
        Command::AddMagnet => add_magnet_from_clipboard(),
        Command::Resume | Command::Pause => {
            with_app(|app| {
                for h in app.view.selected() {
                    let _ = if cmd == Command::Resume { app.ctrl.session.resume(&h) } else { app.ctrl.session.pause(&h) };
                }
            });
        }
        Command::SelectFiles => select_files(),
        Command::QueueTop | Command::QueueBottom => {
            with_app(|app| {
                let to = if cmd == Command::QueueTop { QueueMove::Top } else { QueueMove::Bottom };
                let mut picked = app.view.selected();
                // Keep the relative order of a multi-selection.
                let order: Vec<_> = app.ctrl.session.torrents().iter().map(|t| t.info_hash).collect();
                picked.sort_by_key(|h| order.iter().position(|o| o == h));
                if to == QueueMove::Top {
                    picked.reverse();
                }
                for h in picked {
                    let _ = app.ctrl.session.move_in_queue(&h, to);
                }
            });
        }
        Command::OpenFolder => {
            let dir = with_app(|app| {
                let h = app.view.selected().into_iter().next()?;
                app.view.status(&h).map(|t| t.save_dir.clone())
            })
            .flatten();
            if let Some(dir) = dir {
                native::open_folder(&dir);
            }
        }
        Command::Remove => {
            let hashes = with_app(|app| app.view.selected()).unwrap_or_default();
            if hashes.is_empty() {
                return;
            }
            let confirm = with_app(|app| app.ctrl.config().interface.confirm_delete).unwrap_or(true);
            // Without confirmation the safe choice applies: files stay on disk.
            let delete_files = if confirm {
                match native::confirm_remove(hashes.len()) {
                    Some(delete_files) => delete_files,
                    None => return,
                }
            } else {
                false
            };
            with_app(|app| {
                for h in hashes {
                    let _ = app.ctrl.session.remove(&h, delete_files);
                }
            });
        }
    }
    refresh();
}

/// The torrent context menu, at a point of the view. The item chosen comes
/// back through the delegate's `torrentCommand:` or `torrentCategory:`.
fn context_menu(x: f32, y: f32) {
    let Some((view, delegate)) = shell(|s| (s.view.clone(), s.delegate.clone())) else { return };
    let (categories, current) = categories_of_selection();
    let menu = menu::torrent_menu(delegate.as_ref(), &categories, current.as_deref(), native::mtm());
    menu.popUpMenuPositioningItem_atLocation_inView(None, NSPoint::new(x as f64, y as f64), Some(&view));
}

/// The categories there are, and the one the selection is in, if all of it
/// is in the same one.
fn categories_of_selection() -> (Vec<String>, Option<String>) {
    with_app(|app| {
        let picked = app.view.selected();
        let first = picked.first().map(|h| app.ctrl.category_of(h));
        let same = picked.iter().all(|h| Some(app.ctrl.category_of(h)) == first);
        (app.ctrl.categories().into_keys().collect::<Vec<_>>(), first.filter(|_| same))
    })
    .unwrap_or_default()
}

/// Torrent > Category in the menu bar is about to open: list the categories
/// there are now, with the selection's own one ticked.
pub fn fill_category_menu(menu: &NSMenu) {
    let (categories, current) = categories_of_selection();
    menu::fill_categories(menu, None, &categories, current.as_deref());
}

/// Whether there is a torrent for a menu item to act on.
pub fn has_selection() -> bool {
    with_app(|app| !app.view.selected().is_empty()) == Some(true)
}

/// The context menu's "Details…".
pub fn show_details() {
    with_app(|app| app.view.open_details());
    send_requests();
    invalidate();
}

/// The context menu's "Check Files Again".
pub fn recheck() {
    with_app(|app| {
        for h in app.view.selected() {
            let _ = app.ctrl.session.recheck(&h);
        }
        app.view.toast("Checking the files again", true);
    });
    refresh();
    invalidate();
}

/// Put the selected torrents in a category; an empty name takes them out of theirs.
pub fn set_category(name: &str) {
    with_app(|app| {
        for h in app.view.selected() {
            if let Err(e) = app.ctrl.set_category(&h, name) {
                app.view.toast(e, false);
            }
        }
    });
    refresh();
    invalidate();
}

fn perform(action: Option<Action>) {
    match action {
        Some(Action::Redraw) => invalidate(),
        Some(Action::Command(cmd)) => {
            invalidate();
            command(cmd);
        }
        Some(Action::ContextMenu { x, y }) => {
            // Show the new selection under the menu.
            invalidate();
            shell(|s| s.view.displayIfNeeded());
            context_menu(x, y);
        }
        Some(Action::Set { key, value }) => set_setting(key, &value),
        Some(Action::Browse { key }) => {
            if let Some(dir) = native::pick_folder("Select a folder") {
                set_setting(key, &dir);
            }
        }
        Some(Action::CopyText(text)) => native::set_clipboard_text(&text),
        Some(Action::OpenConfigFile) => {
            if let Some(path) = with_app(|app| app.ctrl.config_path().to_path_buf()) {
                native::open_in_editor(&path);
            }
        }
        Some(Action::Update) => update_clicked(),
        Some(Action::DialogBrowse) => {
            if let Some(dir) = native::pick_folder("Save to") {
                with_app(|app| {
                    if let Some(d) = app.view.dialog_mut() {
                        d.set_save_dir(dir);
                    }
                });
                invalidate();
            }
        }
        Some(Action::DialogConfirm) => finish_dialog(true),
        Some(Action::DialogCancel) => finish_dialog(false),
        Some(Action::PanelBrowse) => {
            if let Some(dir) = native::pick_folder("Move to") {
                with_app(|app| app.view.panel_folder(dir));
                invalidate();
            }
        }
        Some(Action::PickTorrent) => {
            if let Some(path) = native::pick_torrents(false).into_iter().next() {
                with_app(|app| app.view.panel_torrent(path));
                invalidate();
            }
        }
        Some(Action::None) | None => {}
    }
    // Whatever just happened may have made a panel ask for something.
    send_requests();
}
