//! The Windows shell. Everything inside the window is drawn by the shared
//! GPU view (`ferrite-ui` + `ferrite-render`); this file supplies what must
//! be native: the window itself, DPI and theme tracking, input, the context
//! menu, file dialogs, drag-and-drop and the clipboard.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::num::NonZeroIsize;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use ferrite_api::update::{self, Updater};
use ferrite_api::{Controller, server};
use ferrite_config::{Config, Paths};
use ferrite_engine::{AddOptions, InfoHash, Magnet, Metainfo, QueueMove, Session};
use ferrite_render::Canvas;
use ferrite_ui::APP_NAME;
use ferrite_ui::dialog::{AddDialog, DialogFile, DialogKind};
use ferrite_ui::panels::{Request, Tag};
use ferrite_ui::view::{Action, Command, Key, Labels, Modifiers, MouseButton, Theme, View};
use serde_json::Value;
use raw_window_handle::{RawDisplayHandle, RawWindowHandle, Win32WindowHandle, WindowsDisplayHandle};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows_sys::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Controls::Dialogs::*;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::install;
use crate::native::{self, w};

const ID_RESUME: usize = 110;
const ID_PAUSE: usize = 111;
const ID_REMOVE: usize = 112;
const ID_OPEN_FOLDER: usize = 113;
const ID_SELECT_FILES: usize = 114;
const ID_QUEUE_TOP: usize = 115;
const ID_QUEUE_BOTTOM: usize = 116;
const ID_DETAILS: usize = 117;
const ID_RECHECK: usize = 118;
/// "No category", then one id per category in the context menu.
const ID_CATEGORY: usize = 300;
const ID_TRAY_OPEN: usize = 120;
const ID_TRAY_PAUSE_ALL: usize = 121;
const ID_TRAY_RESUME_ALL: usize = 122;
const ID_TRAY_EXIT: usize = 123;
/// Notification-area icon callbacks.
const WM_TRAY: u32 = WM_APP + 1;
/// The worker has answers for the view's requests.
const WM_ANSWERS: u32 = WM_APP + 2;
/// Registered message a second instance broadcasts to surface this one.
static SHOW_MESSAGE: AtomicU32 = AtomicU32::new(0);
/// Set when the window closes in order to start the updated program.
static RESTART: AtomicBool = AtomicBool::new(false);
/// The release file an installed copy updates itself from.
const SETUP_ASSET: &str = "Ferrite-Setup-x86_64.exe";
const REFRESH_TIMER: usize = 1;
const REFRESH_MS: u32 = 500;
const WM_MOUSELEAVE: u32 = 0x02A3;
const CF_UNICODETEXT: u32 = 13;
const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
/// Smallest window, in logical pixels.
const MIN_SIZE: (i32, i32) = (760, 440);
/// The window's first size, in logical pixels: wide enough for every column.
const FIRST_SIZE: (f32, f32) = (1440.0, 840.0);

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
    icon: HICON,
    /// Whether the notification-area icon is currently shown.
    tray: bool,
    view: View,
    canvas: Canvas,
    scale: f32,
    tracking_mouse: bool,
    updater: Arc<Updater>,
    /// Whether Ferrite was last registered as the default app; `None`
    /// until the configuration has been applied once.
    default_app: Option<bool>,
}

thread_local! {
    // The window procedure can re-enter (modal dialogs pump messages), so
    // every access goes through `with_app`, which skips instead of panicking.
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| cell.try_borrow_mut().ok().and_then(|mut app| app.as_mut().map(f)))
}

fn message_box(owner: HWND, text: &str, flags: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    unsafe { MessageBoxW(owner, w(text).as_ptr(), w(APP_NAME).as_ptr(), flags) }
}

fn system_prefers_dark() -> bool {
    let mut value: u32 = 1;
    let mut size = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize").as_ptr(),
            w("AppsUseLightTheme").as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            &mut value as *mut u32 as *mut c_void,
            &mut size,
        )
    };
    status == 0 && value == 0
}

fn apply_theme(hwnd: HWND) {
    let choice = with_app(|app| app.ctrl.config().interface.theme).unwrap_or_default();
    let dark = match choice.as_str() {
        "dark" => true,
        "light" => false,
        _ => system_prefers_dark(),
    };
    let flag: i32 = dark as i32;
    unsafe {
        DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &flag as *const i32 as *const c_void, 4);
    }
    with_app(|app| app.view.theme = if dark { Theme::dark() } else { Theme::light() });
}

fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut rc: RECT = unsafe { zeroed() };
    unsafe { GetClientRect(hwnd, &mut rc) };
    ((rc.right - rc.left).max(1) as u32, (rc.bottom - rc.top).max(1) as u32)
}

fn invalidate(hwnd: HWND) {
    unsafe { InvalidateRect(hwnd, null(), 0) };
}

/// Bring the view and the shell in line with the current configuration.
/// Runs at startup and whenever the config changes, whoever changed it:
/// the Settings page, an agent, or an edit to the file.
fn sync_config(hwnd: HWND) {
    let config = with_app(|app| {
        let config = app.ctrl.config();
        app.generation = app.ctrl.generation();
        app.view.set_config(config.clone());
        config
    });
    let Some(config) = config else { return };
    apply_theme(hwnd);
    native::set_start_on_login(config.interface.start_on_login);
    let want = config.interface.default_app;
    let before = with_app(|app| app.default_app.replace(want)).flatten();
    install::set_default_app(want);
    // Just switched on, but another client holds the user's earlier choice:
    // Windows lets only the user change that, so show them where.
    if want && before == Some(false) && !install::is_default_app() {
        install::open_default_apps_settings();
    }
    update_tray(hwnd);
    invalidate(hwnd);
}

/// Show the notification-area icon while it is useful: when a tray option
/// is on, or the window is hidden and the icon is the only way back.
fn update_tray(hwnd: HWND) {
    let visible = unsafe { IsWindowVisible(hwnd) } != 0;
    with_app(|app| {
        let ui = app.ctrl.config().interface;
        let want = ui.minimize_to_tray || ui.close_to_tray || !visible;
        if want == app.tray {
            return;
        }
        let mut data: NOTIFYICONDATAW = unsafe { zeroed() };
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = 1;
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = WM_TRAY;
        data.hIcon = app.icon;
        for (slot, c) in data.szTip.iter_mut().zip(w(APP_NAME)) {
            *slot = c;
        }
        unsafe { Shell_NotifyIconW(if want { NIM_ADD } else { NIM_DELETE }, &data) };
        app.tray = want;
    });
}

fn hide_to_tray(hwnd: HWND) {
    unsafe { ShowWindow(hwnd, SW_HIDE) };
    update_tray(hwnd);
}

fn restore_window(hwnd: HWND) {
    unsafe {
        ShowWindow(hwnd, if IsIconic(hwnd) != 0 { SW_RESTORE } else { SW_SHOW });
        SetForegroundWindow(hwnd);
    }
    update_tray(hwnd);
    refresh(hwnd);
    invalidate(hwnd);
}

fn tray_menu(hwnd: HWND) {
    unsafe {
        let mut pt: POINT = zeroed();
        GetCursorPos(&mut pt);
        let menu = CreatePopupMenu();
        let item = |id: usize, text: &str| {
            AppendMenuW(menu, MF_STRING, id, w(text).as_ptr());
        };
        item(ID_TRAY_OPEN, "&Open Ferrite");
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        item(ID_TRAY_PAUSE_ALL, "&Pause all");
        item(ID_TRAY_RESUME_ALL, "&Resume all");
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        item(ID_TRAY_EXIT, "E&xit");
        // Required so the menu closes when the user clicks elsewhere.
        SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_RETURNCMD, pt.x, pt.y, 0, hwnd, null());
        DestroyMenu(menu);
        match chosen as usize {
            ID_TRAY_OPEN => restore_window(hwnd),
            ID_TRAY_PAUSE_ALL | ID_TRAY_RESUME_ALL => {
                with_app(|app| {
                    for t in app.ctrl.session.torrents() {
                        let _ = if chosen as usize == ID_TRAY_PAUSE_ALL {
                            app.ctrl.session.pause(&t.info_hash)
                        } else {
                            app.ctrl.session.resume(&t.info_hash)
                        };
                    }
                });
                refresh(hwnd);
            }
            ID_TRAY_EXIT => {
                DestroyWindow(hwnd);
            }
            _ => {}
        }
    }
}

/// Start the thread that carries out the view's requests.
fn start_worker(hwnd: HWND, ctrl: Arc<Controller>) -> (mpsc::Sender<Request>, Answers) {
    let (tx, rx) = mpsc::channel::<Request>();
    let answers = Answers::default();
    let (out, window) = (answers.clone(), hwnd as isize);
    std::thread::spawn(move || {
        for request in rx {
            let result = ferrite_api::call(&ctrl, request.method, &request.params);
            out.lock().unwrap().push_back((request.tag, result));
            unsafe { PostMessageW(window as HWND, WM_ANSWERS, 0, 0) };
        }
    });
    (tx, answers)
}

/// Hand what the view has asked for to the worker.
fn send_requests(_hwnd: HWND) {
    with_app(|app| {
        for request in app.view.take_requests() {
            let _ = app.requests.send(request);
        }
    });
}

/// Give the view the answers that have come in.
fn take_answers(hwnd: HWND) {
    with_app(|app| {
        let answers: Vec<_> = app.answers.lock().unwrap().drain(..).collect();
        for (tag, result) in answers {
            app.view.response(tag, result);
        }
    });
    send_requests(hwnd);
    refresh(hwnd);
    invalidate(hwnd);
}

/// Apply one setting chosen on the Settings page.
fn set_setting(hwnd: HWND, key: &str, value: &str) {
    let result = with_app(|app| app.ctrl.set(key, value));
    match result {
        Some(Err(e)) => {
            with_app(|app| app.view.setting_rejected(key, e));
            invalidate(hwnd);
        }
        _ => sync_config(hwnd),
    }
}

fn open_config_file(hwnd: HWND) {
    let Some(path) = with_app(|app| app.ctrl.config_path().to_string_lossy().into_owned()) else { return };
    unsafe {
        let file = w(&path);
        // No program may be associated with .toml; Notepad always works.
        if ShellExecuteW(hwnd, w("open").as_ptr(), file.as_ptr(), null(), null(), SW_SHOWNORMAL) as isize <= 32 {
            ShellExecuteW(hwnd, w("open").as_ptr(), w("notepad.exe").as_ptr(), w(&format!("\"{path}\"")).as_ptr(), null(), SW_SHOWNORMAL);
        }
    }
}

/// The update notice was clicked: what that means depends on how far the
/// update has come.
fn update_clicked(hwnd: HWND) {
    let Some(updater) = with_app(|app| app.updater.clone()) else { return };
    match updater.state() {
        update::State::Available { .. } if updater.can_install() => {
            updater.install();
            refresh(hwnd);
        }
        // A portable copy does not replace itself: show where the new one is.
        update::State::Available { .. } => unsafe {
            let page = format!("{}/latest", update::RELEASES);
            ShellExecuteW(hwnd, w("open").as_ptr(), w(&page).as_ptr(), null(), null(), SW_SHOWNORMAL);
        },
        update::State::Ready { .. } => {
            RESTART.store(true, Ordering::Relaxed);
            unsafe { DestroyWindow(hwnd) };
        }
        _ => {}
    }
}

/// `ferrite.exe --uninstall`, as started from Windows' list of installed apps.
fn uninstall(paths: &Paths) {
    if !install::is_installed() {
        message_box(null_mut(), "This copy of Ferrite was not installed by the setup program. Delete its folder to remove it.", MB_ICONINFORMATION);
        return;
    }
    let tag = native::instance_tag(&paths.state_dir);
    let running = unsafe {
        CreateMutexW(null(), 0, w(&format!("Local\\Ferrite-{tag}")).as_ptr());
        GetLastError() == ERROR_ALREADY_EXISTS
    };
    if running {
        message_box(null_mut(), "Ferrite is running. Exit it first (right-click its icon in the notification area), then uninstall again.", MB_ICONWARNING);
        return;
    }
    let question = "Remove Ferrite from this computer?\n\nYour settings, your torrents and everything you have downloaded stay where they are.";
    if message_box(null_mut(), question, MB_ICONQUESTION | MB_OKCANCEL) != IDOK {
        return;
    }
    install::uninstall();
    message_box(null_mut(), "Ferrite has been removed.", MB_ICONINFORMATION);
    install::remove_program_folder();
}

pub fn run() {
    let rt = match ferrite_engine::runtime() {
        Ok(rt) => rt,
        Err(e) => {
            message_box(null_mut(), &format!("Could not start: {e}"), MB_ICONERROR);
            return;
        }
    };
    let paths = Paths::detect();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--uninstall") {
        return uninstall(&paths);
    }
    let start_hidden = args.iter().any(|a| a == "--minimized");
    // The setup program passes this when the user ticked its box.
    let make_default = args.iter().any(|a| a == "--default-app");
    let sources: Vec<String> = args.into_iter().filter(|a| !a.starts_with("--")).collect();

    // One instance per profile: a second launch hands its torrents to the
    // first and brings its window forward.
    let tag = native::instance_tag(&paths.state_dir);
    let show_message = unsafe { RegisterWindowMessageW(w(&format!("FerriteShow-{tag}")).as_ptr()) };
    SHOW_MESSAGE.store(show_message, Ordering::Relaxed);
    let instance = unsafe { CreateMutexW(null(), 0, w(&format!("Local\\Ferrite-{tag}")).as_ptr()) };
    let already_running = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already_running {
        let errors: Vec<String> =
            sources.iter().filter_map(|s| server::forward_add(&paths.state_dir, s).err()).collect();
        unsafe { PostMessageW(HWND_BROADCAST, show_message, 0, 0) };
        if let Some(e) = errors.first() {
            message_box(null_mut(), e, MB_ICONWARNING);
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
        Err(e) => {
            message_box(null_mut(), &format!("Could not start: {e}"), MB_ICONERROR);
            return;
        }
    };
    let agents = config.agents.clone();
    let interface = config.interface.clone();
    let ctrl = Arc::new(Controller::new(session, config, paths.config_file.clone()));
    ctrl.start_background();
    if make_default {
        let _ = ctrl.set("interface.default_app", "true");
    }
    install::remove_leftovers();
    let updater = {
        let ctrl = ctrl.clone();
        let apply: Option<update::Apply> = install::is_installed().then(|| Box::new(install::run_setup) as update::Apply);
        let target = update::Target { asset: SETUP_ASSET, dir: paths.state_dir.join("update"), apply };
        Updater::start(rt.handle(), move || ctrl.config().interface.updates, target)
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

    unsafe {
        // The folder picker is a COM object.
        CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let icon = crate::icon::app_icon(64);
        let hinst = GetModuleHandleW(null());
        let class = w("FerriteMain");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: icon,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(), // the GPU paints every pixel
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
            hIconSm: icon,
        };
        RegisterClassExW(&wc);

        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            w(APP_NAME).as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            null_mut(),
            null_mut(),
            hinst,
            null(),
        );
        if hwnd.is_null() {
            return;
        }
        let scale = GetDpiForWindow(hwnd) as f32 / 96.0;
        // As large as the list likes, but not larger than the screen.
        let fit = |want: f32, screen: i32| ((want * scale) as i32).min(screen - (80.0 * scale) as i32);
        let size = (fit(FIRST_SIZE.0, GetSystemMetrics(SM_CXSCREEN)), fit(FIRST_SIZE.1, GetSystemMetrics(SM_CYSCREEN)));
        SetWindowPos(hwnd, null_mut(), 0, 0, size.0, size.1, SWP_NOMOVE | SWP_NOZORDER);

        let (width, height) = client_size(hwnd);
        let mut handle = Win32WindowHandle::new(NonZeroIsize::new(hwnd as isize).unwrap());
        handle.hinstance = NonZeroIsize::new(hinst as isize);
        let canvas = match Canvas::for_window(
            RawWindowHandle::Win32(handle),
            RawDisplayHandle::Windows(WindowsDisplayHandle::new()),
            width,
            height,
        ) {
            Ok(c) => c,
            Err(e) => {
                message_box(hwnd, &format!("Could not initialise the GPU renderer:\n{e}"), MB_ICONERROR);
                return;
            }
        };

        let mut view = View::new(Theme::dark());
        view.resize(width as f32 / scale, height as f32 / scale);
        view.config_path = paths.config_file.to_string_lossy().into_owned();
        let cli = std::env::current_exe().ok().and_then(|p| Some(p.parent()?.join("ferrite-cli.exe")));
        view.agent_command = format!(
            "claude mcp add ferrite -- \"{}\" mcp",
            cli.map_or("ferrite-cli.exe".into(), |p| p.to_string_lossy().into_owned())
        );
        let (requests, answers) = start_worker(hwnd, ctrl.clone());
        APP.with(|cell| {
            *cell.borrow_mut() = Some(App {
                queue: VecDeque::new(),
                current: None,
                ctrl,
                requests,
                answers,
                state_dir: paths.state_dir.clone(),
                generation: u64::MAX,
                icon,
                tray: false,
                view,
                canvas,
                scale,
                tracking_mouse: false,
                updater,
                // Asked for by the setup program: treat it as just switched on.
                default_app: make_default.then_some(false),
            });
        });
        sync_config(hwnd);

        // Torrents or magnet links passed on the command line (file association).
        add_sources(hwnd, &sources);

        DragAcceptFiles(hwnd, 1);
        SetTimer(hwnd, REFRESH_TIMER, REFRESH_MS, None);
        refresh(hwnd);
        if start_hidden || interface.start_minimized {
            if interface.minimize_to_tray || interface.close_to_tray {
                update_tray(hwnd); // stays hidden, reachable from the tray
            } else {
                ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
            }
        } else {
            ShowWindow(hwnd, SW_SHOWDEFAULT);
        }
        if let Some(e) = config_error {
            let text = format!("The configuration file could not be read, so default settings are in use.\n\n{}\n\n{e}", paths.config_file.display());
            message_box(hwnd, &text, MB_ICONWARNING);
        }
        if let Some(e) = control_error {
            message_box(hwnd, &format!("Remote control for the CLI and AI agents is unavailable.\n\n{e}"), MB_ICONWARNING);
        }

        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // Drop the canvas (and its surface) before the runtime winds down.
        let app = APP.with(|cell| cell.borrow_mut().take());
        if let Some(app) = app {
            server::stop(&app.state_dir);
            app.ctrl.session.shutdown();
        }
    }
    if RESTART.load(Ordering::Relaxed) {
        // Let go of the instance before the new program looks for it.
        unsafe { CloseHandle(instance) };
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe).spawn();
        }
    }
    // Give trackers a moment to hear "stopped" and resume data to flush.
    rt.shutdown_timeout(Duration::from_secs(2));
}

/// Pull a fresh snapshot from the engine into the view; repaint if it differs.
fn refresh(hwnd: HWND) {
    let changed = with_app(|app| {
        let torrents = app.ctrl.session.torrents();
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
        invalidate(hwnd);
    }
}

/// Draw the view. True if it has to be drawn once more: the pointer was put
/// in a text field, and only the renderer can say which character is there.
fn paint(app: &mut App) -> bool {
    let scene = app.view.scene();
    app.canvas.render(&scene, app.scale);
    app.view.edited(app.canvas.edited())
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

/// Add `.torrent` paths and magnet links, reporting failures in one dialog.
/// Unless turned off in the settings, each one is first shown in the add
/// dialog, where the save path and files can be chosen.
fn add_sources(hwnd: HWND, sources: &[String]) {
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
    next_dialog(hwnd);
    refresh(hwnd);
    if !errors.is_empty() {
        message_box(hwnd, &errors.join("\n"), MB_ICONWARNING);
    }
}

/// Put the next queued dialog on screen, if none is showing.
fn next_dialog(hwnd: HWND) {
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
        // The window may be minimized or in the tray (file association, drop).
        restore_window(hwnd);
    }
}

/// The dialog was confirmed (or dismissed): carry out what it was about.
fn finish_dialog(hwnd: HWND, confirmed: bool) {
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
        result.err().map(|e| format!("{}: {e}", dialog.name))
    })
    .flatten();
    next_dialog(hwnd);
    refresh(hwnd);
    invalidate(hwnd);
    if let Some(e) = error {
        message_box(hwnd, &e, MB_ICONWARNING);
    }
}

/// Open the file selection of the selected torrent.
fn select_files(hwnd: HWND) {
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
        Some(true) => next_dialog(hwnd),
        Some(false) => {
            message_box(hwnd, "The file list is not known yet. It becomes available when the torrent's metadata has been fetched.", MB_ICONINFORMATION);
        }
        None => {}
    }
}

/// Show the standard Open dialog; returns the chosen `.torrent` paths.
unsafe fn pick_torrents(hwnd: HWND) -> Vec<String> {
    let filter = w("Torrent files (*.torrent)\0*.torrent\0All files (*.*)\0*.*\0");
    let mut buf = vec![0u16; 32 * 1024];
    let mut ofn: OPENFILENAMEW = unsafe { zeroed() };
    ofn.lStructSize = size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = hwnd;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrFile = buf.as_mut_ptr();
    ofn.nMaxFile = buf.len() as u32;
    ofn.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_ALLOWMULTISELECT | OFN_HIDEREADONLY | OFN_NOCHANGEDIR;
    if unsafe { GetOpenFileNameW(&mut ofn) } == 0 {
        return Vec::new();
    }
    // One selection: a full path. Several: the directory, then each file name.
    let parts: Vec<String> =
        buf.split(|&c| c == 0).take_while(|p| !p.is_empty()).map(String::from_utf16_lossy).collect();
    match parts.as_slice() {
        [] => Vec::new(),
        [one] => vec![one.clone()],
        [dir, names @ ..] => {
            names.iter().map(|n| PathBuf::from(dir).join(n).to_string_lossy().into_owned()).collect()
        }
    }
}

unsafe fn dropped_files(hdrop: HDROP) -> Vec<String> {
    unsafe {
        let count = DragQueryFileW(hdrop, u32::MAX, null_mut(), 0);
        let mut out = Vec::new();
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, null_mut(), 0) as usize;
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32);
            out.push(String::from_utf16_lossy(&buf[..len]));
        }
        DragFinish(hdrop);
        out
    }
}

fn clipboard_text(hwnd: HWND) -> Option<String> {
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return None;
        }
        let mut text = None;
        let handle = GetClipboardData(CF_UNICODETEXT);
        if !handle.is_null() {
            let ptr = GlobalLock(handle) as *const u16;
            if !ptr.is_null() {
                let len = (0..).take_while(|&i| *ptr.add(i) != 0).count();
                text = Some(String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len)));
                GlobalUnlock(handle);
            }
        }
        CloseClipboard();
        text
    }
}

fn add_magnet_from_clipboard(hwnd: HWND) {
    let links: Vec<String> = clipboard_text(hwnd)
        .unwrap_or_default()
        .split_whitespace()
        .filter(|s| Magnet::parse(s).is_ok())
        .map(str::to_string)
        .collect();
    if links.is_empty() {
        message_box(
            hwnd,
            "There is no magnet link on the clipboard.\n\nCopy a magnet link (or an info-hash), then press Ctrl+V or click Add magnet.",
            MB_ICONINFORMATION,
        );
    } else {
        add_sources(hwnd, &links);
    }
}

fn selected(_hwnd: HWND) -> Vec<InfoHash> {
    with_app(|app| app.view.selected()).unwrap_or_default()
}

/// Carry out a command. Runs outside `with_app` wherever a modal dialog may
/// open, since dialogs re-enter the window procedure.
fn command(hwnd: HWND, cmd: Command) {
    match cmd {
        Command::AddTorrent => {
            let files = unsafe { pick_torrents(hwnd) };
            add_sources(hwnd, &files);
        }
        Command::AddMagnet => add_magnet_from_clipboard(hwnd),
        Command::Resume | Command::Pause => {
            with_app(|app| {
                for h in app.view.selected() {
                    let _ = if cmd == Command::Resume { app.ctrl.session.resume(&h) } else { app.ctrl.session.pause(&h) };
                }
            });
        }
        Command::SelectFiles => select_files(hwnd),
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
                let dir = w(&dir.to_string_lossy());
                unsafe { ShellExecuteW(hwnd, w("open").as_ptr(), dir.as_ptr(), null(), null(), SW_SHOWNORMAL) };
            }
        }
        Command::Remove => {
            let hashes = selected(hwnd);
            if hashes.is_empty() {
                return;
            }
            let what = if hashes.len() == 1 { "this torrent".to_string() } else { format!("{} torrents", hashes.len()) };
            let text = format!(
                "Remove {what} from the list?\n\nYes: also delete the downloaded files.\nNo: keep the files on disk."
            );
            let confirm = with_app(|app| app.ctrl.config().interface.confirm_delete).unwrap_or(true);
            // Without confirmation the safe choice applies: files stay on disk.
            let delete_files = confirm
                && match message_box(hwnd, &text, MB_YESNOCANCEL | MB_ICONQUESTION | MB_DEFBUTTON2) {
                    IDYES => true,
                    IDNO => false,
                    _ => return,
                };
            with_app(|app| {
                for h in hashes {
                    let _ = app.ctrl.session.remove(&h, delete_files);
                }
            });
        }
    }
    refresh(hwnd);
}

fn context_menu(hwnd: HWND, x: f32, y: f32) {
    unsafe {
        let scale = with_app(|app| app.scale).unwrap_or(1.0);
        let mut pt = POINT { x: (x * scale) as i32, y: (y * scale) as i32 };
        ClientToScreen(hwnd, &mut pt);
        let menu = CreatePopupMenu();
        let item = |id: usize, text: &str| {
            AppendMenuW(menu, MF_STRING, id, w(text).as_ptr());
        };
        // The categories there are, with the selection's own one ticked.
        let (categories, current) = with_app(|app| {
            let picked = app.view.selected();
            let first = picked.first().map(|h| app.ctrl.category_of(h));
            let same = picked.iter().all(|h| Some(app.ctrl.category_of(h)) == first);
            (app.ctrl.categories().into_keys().collect::<Vec<_>>(), first.filter(|_| same))
        })
        .unwrap_or_default();
        let submenu = CreatePopupMenu();
        let tick = |name: &str| if current.as_deref() == Some(name) { MF_STRING | MF_CHECKED } else { MF_STRING };
        AppendMenuW(submenu, tick(""), ID_CATEGORY, w("(None)").as_ptr());
        for (i, name) in categories.iter().enumerate() {
            // An ampersand would otherwise underline the next letter.
            AppendMenuW(submenu, tick(name), ID_CATEGORY + 1 + i, w(&name.replace('&', "&&")).as_ptr());
        }

        item(ID_RESUME, "&Resume");
        item(ID_PAUSE, "&Pause");
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        item(ID_DETAILS, "De&tails…\tEnter");
        item(ID_OPEN_FOLDER, "Open &destination folder");
        item(ID_SELECT_FILES, "Select &files…");
        AppendMenuW(menu, MF_POPUP, submenu as usize, w("&Category").as_ptr());
        item(ID_RECHECK, "Check files a&gain");
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        item(ID_QUEUE_TOP, "Move to &top of queue");
        item(ID_QUEUE_BOTTOM, "Move to &bottom of queue");
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        item(ID_REMOVE, "Re&move…\tDel");
        let chosen = TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_RETURNCMD, pt.x, pt.y, 0, hwnd, null());
        DestroyMenu(menu);
        let cmd = match chosen as usize {
            ID_DETAILS => {
                with_app(|app| app.view.open_details());
                send_requests(hwnd);
                invalidate(hwnd);
                return;
            }
            ID_RECHECK => {
                with_app(|app| {
                    for h in app.view.selected() {
                        let _ = app.ctrl.session.recheck(&h);
                    }
                    app.view.toast("Checking the files again", true);
                });
                refresh(hwnd);
                invalidate(hwnd);
                return;
            }
            id if id >= ID_CATEGORY && id <= ID_CATEGORY + categories.len() => {
                let name = if id == ID_CATEGORY { "" } else { categories[id - ID_CATEGORY - 1].as_str() };
                with_app(|app| {
                    for h in app.view.selected() {
                        if let Err(e) = app.ctrl.set_category(&h, name) {
                            app.view.toast(e, false);
                        }
                    }
                });
                refresh(hwnd);
                invalidate(hwnd);
                return;
            }
            ID_RESUME => Command::Resume,
            ID_PAUSE => Command::Pause,
            ID_OPEN_FOLDER => Command::OpenFolder,
            ID_SELECT_FILES => Command::SelectFiles,
            ID_QUEUE_TOP => Command::QueueTop,
            ID_QUEUE_BOTTOM => Command::QueueBottom,
            ID_REMOVE => Command::Remove,
            _ => return,
        };
        command(hwnd, cmd);
    }
}

fn perform(hwnd: HWND, action: Option<Action>) {
    match action {
        Some(Action::Redraw) => invalidate(hwnd),
        Some(Action::Command(cmd)) => {
            invalidate(hwnd);
            command(hwnd, cmd);
        }
        Some(Action::ContextMenu { x, y }) => {
            invalidate(hwnd);
            unsafe { UpdateWindow(hwnd) }; // show the new selection under the menu
            context_menu(hwnd, x, y);
        }
        Some(Action::Set { key, value }) => set_setting(hwnd, key, &value),
        Some(Action::Browse { key }) => {
            if let Some(dir) = native::pick_folder(hwnd, "Select folder") {
                set_setting(hwnd, key, &dir);
            }
        }
        Some(Action::CopyText(text)) => {
            native::set_clipboard_text(hwnd, &text);
        }
        Some(Action::OpenConfigFile) => open_config_file(hwnd),
        Some(Action::Update) => update_clicked(hwnd),
        Some(Action::DialogBrowse) => {
            if let Some(dir) = native::pick_folder(hwnd, "Save to") {
                with_app(|app| {
                    if let Some(d) = app.view.dialog_mut() {
                        d.set_save_dir(dir);
                    }
                });
                invalidate(hwnd);
            }
        }
        Some(Action::DialogConfirm) => finish_dialog(hwnd, true),
        Some(Action::DialogCancel) => finish_dialog(hwnd, false),
        Some(Action::PanelBrowse) => {
            if let Some(dir) = native::pick_folder(hwnd, "Move to") {
                with_app(|app| app.view.panel_folder(dir));
                invalidate(hwnd);
            }
        }
        Some(Action::PickTorrent) => {
            if let Some(path) = unsafe { pick_torrents(hwnd) }.into_iter().next() {
                with_app(|app| app.view.panel_torrent(path));
                invalidate(hwnd);
            }
        }
        Some(Action::None) | None => {}
    }
    // Whatever just happened may have made a panel ask for something.
    send_requests(hwnd);
}

fn modifiers() -> Modifiers {
    unsafe { Modifiers { ctrl: GetKeyState(VK_CONTROL as i32) < 0, shift: GetKeyState(VK_SHIFT as i32) < 0 } }
}

/// Mouse position in logical pixels.
fn point(app: &App, lparam: LPARAM) -> (f32, f32) {
    let x = (lparam & 0xFFFF) as i16 as f32;
    let y = ((lparam >> 16) & 0xFFFF) as i16 as f32;
    (x / app.scale, y / app.scale)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if msg == SHOW_MESSAGE.load(Ordering::Relaxed) && msg != 0 {
            restore_window(hwnd);
            return 0;
        }
        match msg {
            WM_CLOSE => {
                if with_app(|app| app.ctrl.config().interface.close_to_tray) == Some(true) {
                    hide_to_tray(hwnd);
                } else {
                    DestroyWindow(hwnd);
                }
            }
            WM_ANSWERS => take_answers(hwnd),
            WM_TRAY => match lparam as u32 & 0xFFFF {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => restore_window(hwnd),
                WM_RBUTTONUP => tray_menu(hwnd),
                _ => {}
            },
            WM_DESTROY => {
                with_app(|app| {
                    if app.tray {
                        let mut data: NOTIFYICONDATAW = zeroed();
                        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
                        data.hWnd = hwnd;
                        data.uID = 1;
                        Shell_NotifyIconW(NIM_DELETE, &data);
                        app.tray = false;
                    }
                });
                KillTimer(hwnd, REFRESH_TIMER);
                PostQuitMessage(0);
            }
            // The GPU paints every pixel, but during a fast resize Windows
            // shows the newly uncovered strip before the next frame arrives.
            // Left alone that strip is white; give it the window's colour.
            WM_ERASEBKGND => {
                if let Some(ferrite_ui::scene::Rgba(r, g, b, _)) = with_app(|app| app.view.theme.bg) {
                    let mut area: RECT = zeroed();
                    GetClientRect(hwnd, &mut area);
                    let brush = CreateSolidBrush(r as u32 | (g as u32) << 8 | (b as u32) << 16);
                    FillRect(wparam as HDC, &area, brush);
                    DeleteObject(brush as _);
                }
                return 1;
            }
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = zeroed();
                BeginPaint(hwnd, &mut ps);
                let again = with_app(paint) == Some(true);
                EndPaint(hwnd, &ps);
                if again {
                    invalidate(hwnd);
                }
            }
            WM_SIZE => {
                if wparam as u32 == SIZE_MINIMIZED {
                    if with_app(|app| app.ctrl.config().interface.minimize_to_tray) == Some(true) {
                        hide_to_tray(hwnd);
                    }
                } else {
                    let (width, height) = client_size(hwnd);
                    // Render right away so the content tracks a live resize.
                    with_app(|app| {
                        app.canvas.resize(width, height);
                        app.view.resize(width as f32 / app.scale, height as f32 / app.scale);
                        paint(app);
                    });
                }
            }
            WM_DPICHANGED => {
                let suggested = &*(lparam as *const RECT);
                with_app(|app| app.scale = (wparam & 0xFFFF) as f32 / 96.0);
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            WM_GETMINMAXINFO => {
                let scale = GetDpiForWindow(hwnd) as f32 / 96.0;
                let info = &mut *(lparam as *mut MINMAXINFO);
                info.ptMinTrackSize = POINT { x: (MIN_SIZE.0 as f32 * scale) as i32, y: (MIN_SIZE.1 as f32 * scale) as i32 };
            }
            WM_SETTINGCHANGE => {
                apply_theme(hwnd);
                invalidate(hwnd);
            }
            WM_TIMER => {
                // Settings changed by an agent or by editing the config file.
                let stale = with_app(|app| {
                    app.ctrl.tick();
                    app.ctrl.generation() != app.generation
                });
                if stale == Some(true) {
                    sync_config(hwnd);
                }
                // Notifications time out, and an open details panel follows its torrent.
                if with_app(|app| app.view.tick()) == Some(true) {
                    invalidate(hwnd);
                }
                send_requests(hwnd);
                // Nothing to draw while minimised or hidden; showing it repaints.
                if IsIconic(hwnd) == 0 && IsWindowVisible(hwnd) != 0 {
                    refresh(hwnd);
                }
            }
            WM_MOUSEMOVE => {
                let dirty = with_app(|app| {
                    if !app.tracking_mouse {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        TrackMouseEvent(&mut tme);
                        app.tracking_mouse = true;
                    }
                    let (x, y) = point(app, lparam);
                    app.view.mouse_move(x, y)
                });
                if dirty == Some(true) {
                    invalidate(hwnd);
                }
            }
            WM_MOUSELEAVE => {
                let dirty = with_app(|app| {
                    app.tracking_mouse = false;
                    app.view.mouse_leave()
                });
                if dirty == Some(true) {
                    invalidate(hwnd);
                }
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN => {
                SetFocus(hwnd);
                let button = if msg == WM_RBUTTONDOWN { MouseButton::Right } else { MouseButton::Left };
                if button == MouseButton::Left {
                    SetCapture(hwnd);
                }
                let action = with_app(|app| {
                    let (x, y) = point(app, lparam);
                    app.view.mouse_down(x, y, button, modifiers(), msg == WM_LBUTTONDBLCLK)
                });
                perform(hwnd, action);
            }
            WM_LBUTTONUP => {
                ReleaseCapture();
                let action = with_app(|app| {
                    let (x, y) = point(app, lparam);
                    app.view.mouse_up(x, y)
                });
                perform(hwnd, action);
            }
            WM_MOUSEWHEEL => {
                let notches = ((wparam >> 16) & 0xFFFF) as i16 as f32 / 120.0;
                if with_app(|app| app.view.wheel(-notches * 3.0)) == Some(true) {
                    invalidate(hwnd);
                }
            }
            WM_KEYDOWN => {
                let mods = modifiers();
                let vk = wparam as u16;
                let typing = with_app(|app| app.view.wants_text()).unwrap_or(false);
                let key = match vk {
                    // In a text field these move the caret and delete; in
                    // the list Delete removes the selected torrents.
                    VK_LEFT if typing => Some(Key::Left),
                    VK_RIGHT if typing => Some(Key::Right),
                    VK_DELETE if typing => Some(Key::Delete),
                    VK_UP => Some(Key::Up),
                    VK_DOWN => Some(Key::Down),
                    VK_PRIOR => Some(Key::PageUp),
                    VK_NEXT => Some(Key::PageDown),
                    VK_HOME => Some(Key::Home),
                    VK_END => Some(Key::End),
                    VK_ESCAPE => Some(Key::Escape),
                    VK_RETURN => Some(Key::Enter),
                    VK_BACK => Some(Key::Backspace),
                    VK_TAB => Some(Key::Tab),
                    0x41 if mods.ctrl => Some(Key::SelectAll), // Ctrl+A
                    _ => None,
                };
                let in_settings =
                    with_app(|app| app.view.settings_open() || app.view.dialog_open() || app.view.panel_open()).unwrap_or(false);
                // In a text field the view takes Ctrl+A for its text.
                if let Some(key) = key {
                    perform(hwnd, with_app(|app| app.view.key(key, mods)));
                } else if typing {
                    // The clipboard, for the text field being edited.
                    match vk {
                        0x56 if mods.ctrl => {
                            let text = clipboard_text(hwnd).unwrap_or_default();
                            if with_app(|app| app.view.text_input(&text)) == Some(true) {
                                invalidate(hwnd);
                            }
                        }
                        0x43 if mods.ctrl => {
                            if let Some(text) = with_app(|app| app.view.selected_text()).flatten() {
                                native::set_clipboard_text(hwnd, &text);
                            }
                        }
                        0x58 if mods.ctrl => {
                            if let Some(text) = with_app(|app| app.view.cut_text()).flatten() {
                                native::set_clipboard_text(hwnd, &text);
                                invalidate(hwnd);
                            }
                        }
                        _ => {}
                    }
                } else if !in_settings {
                    match vk {
                        VK_DELETE => command(hwnd, Command::Remove),
                        0x4F if mods.ctrl => command(hwnd, Command::AddTorrent), // Ctrl+O
                        0x56 if mods.ctrl => command(hwnd, Command::AddMagnet),  // Ctrl+V
                        0x46 if mods.ctrl => {
                            // Ctrl+F
                            if with_app(|app| app.view.focus_search()) == Some(true) {
                                invalidate(hwnd);
                            }
                        }
                        _ => {}
                    }
                } else if vk == 0x46 && mods.ctrl {
                    // Ctrl+F on the settings page: its own search field.
                    if with_app(|app| app.view.focus_search()) == Some(true) {
                        invalidate(hwnd);
                    }
                }
            }
            WM_CHAR => {
                // Control characters arrive as key presses instead.
                if let Some(c) = char::from_u32(wparam as u32).filter(|c| !c.is_control()) {
                    if with_app(|app| app.view.text_input(c.encode_utf8(&mut [0; 4]))) == Some(true) {
                        invalidate(hwnd);
                    }
                }
            }
            WM_DROPFILES => {
                let files = dropped_files(wparam as HDROP);
                add_sources(hwnd, &files);
            }
            _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
        }
        0
    }
}
