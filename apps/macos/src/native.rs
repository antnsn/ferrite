//! Small AppKit helpers that are not about the main window: alerts, file
//! panels, the clipboard, the system theme, launch-at-login and instance
//! identity.

use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{ClassType, MainThreadMarker};
use objc2_app_kit::{
    NSAboutPanelOptionVersion, NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSAppearance, NSAppearanceNameAqua,
    NSAppearanceNameDarkAqua, NSApplication, NSButton, NSControlStateValueOn, NSModalResponseOK, NSOpenPanel,
    NSPasteboard, NSPasteboardTypeString, NSWorkspace,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSURL, NSUserDefaults};
use objc2_uniform_type_identifiers::UTType;

/// The bundle identifier (`Info.plist`), and the label of the login item.
/// The system files what it keeps for the application under it, the place of
/// the window among that, so it stays as it is once a release is out.
pub const BUNDLE_ID: &str = "dev.antnsn.ferrite";

/// Everything in the shell runs on the main thread: AppKit calls us there.
pub fn mtm() -> MainThreadMarker {
    MainThreadMarker::new().expect("the shell runs on the main thread")
}

pub fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

/// A key held down in a text field repeats, as on the other platforms. To
/// a view that takes text AppKit would otherwise show the accent popup,
/// which belongs at the caret, and the view does not say where that is.
/// This registers a default and writes nothing: what the user has set for
/// the app still wins.
pub fn repeat_held_keys() {
    let key = ns("ApplePressAndHoldEnabled");
    let off = NSNumber::new_bool(false);
    let off: &AnyObject = &off;
    let defaults = NSDictionary::from_slices(&[&*key], &[off]);
    unsafe { NSUserDefaults::standardUserDefaults().registerDefaults(&defaults) };
}

/// The standard About panel. The bundle has one version, not a version and
/// a build number, and the panel would show it twice: "Version 0.1.0
/// (0.1.0)". With an empty build it leaves the brackets out.
pub fn about() {
    let build = ns("");
    let build: &AnyObject = &build;
    let options = NSDictionary::from_slices(&[unsafe { NSAboutPanelOptionVersion }], &[build]);
    unsafe { NSApplication::sharedApplication(mtm()).orderFrontStandardAboutPanelWithOptions(&options) };
}

fn path_of(url: &NSURL) -> Option<String> {
    url.path().map(|p| p.to_string())
}

#[derive(Clone, Copy)]
pub enum Alert {
    Info,
    Warning,
    Error,
}

/// An alert with the app's icon. AppKit takes the icon from the bundle,
/// and for a bare binary that is the folder the binary is in.
fn new_alert() -> Retained<NSAlert> {
    let mtm = mtm();
    let alert = NSAlert::new(mtm);
    if let Some(icon) = NSApplication::sharedApplication(mtm).applicationIconImage() {
        unsafe { alert.setIcon(Some(&icon)) };
    }
    alert
}

/// A modal message. The first paragraph of `text` is the headline, the rest
/// the explanation under it.
pub fn alert(text: &str, kind: Alert) {
    let mtm = mtm();
    let app = NSApplication::sharedApplication(mtm);
    if !app.isActive() {
        // Otherwise the alert opens behind whatever the user is looking at.
        #[allow(deprecated)] // `activate` needs macOS 14.
        app.activateIgnoringOtherApps(true);
    }
    let (headline, detail) = text.split_once("\n\n").unwrap_or((text, ""));
    let alert = new_alert();
    alert.setMessageText(&ns(headline));
    alert.setInformativeText(&ns(detail));
    alert.setAlertStyle(match kind {
        Alert::Info => NSAlertStyle::Informational,
        Alert::Warning => NSAlertStyle::Warning,
        Alert::Error => NSAlertStyle::Critical,
    });
    alert.runModal();
}

/// Ask before removing `count` torrents. `Some(true)` means the downloaded
/// files go too, `None` that the user thought better of it.
pub fn confirm_remove(count: usize) -> Option<bool> {
    let mtm = mtm();
    let what = if count == 1 { "this torrent".to_string() } else { format!("{count} torrents") };
    let alert = new_alert();
    alert.setMessageText(&ns(&format!("Remove {what} from the list?")));
    alert.setInformativeText(&ns("The downloaded files stay on disk unless you choose to delete them."));
    // Deleting is a box to tick, never the default.
    let delete = unsafe { NSButton::checkboxWithTitle_target_action(&ns("Also delete the downloaded files"), None, None, mtm) };
    delete.sizeToFit();
    alert.setAccessoryView(Some(&delete));
    alert.addButtonWithTitle(&ns("Remove")).setHasDestructiveAction(true);
    alert.addButtonWithTitle(&ns("Cancel"));
    (alert.runModal() == NSAlertFirstButtonReturn).then(|| delete.state() == NSControlStateValueOn)
}

/// The standard Open panel; returns the chosen `.torrent` files, of which
/// there can be several if `many`.
pub fn pick_torrents(many: bool) -> Vec<String> {
    let panel = NSOpenPanel::openPanel(mtm());
    panel.setCanChooseFiles(true);
    panel.setCanChooseDirectories(false);
    panel.setAllowsMultipleSelection(many);
    if let Some(torrent) = UTType::typeWithFilenameExtension(&ns("torrent")) {
        panel.setAllowedContentTypes(&NSArray::from_retained_slice(&[torrent]));
    }
    if panel.runModal() != NSModalResponseOK {
        return Vec::new();
    }
    panel.URLs().to_vec().iter().filter_map(|url| path_of(url)).collect()
}

/// The Open panel in its folder mode, with `message` above the file list.
pub fn pick_folder(message: &str) -> Option<String> {
    let panel = NSOpenPanel::openPanel(mtm());
    panel.setCanChooseFiles(false);
    panel.setCanChooseDirectories(true);
    panel.setCanCreateDirectories(true);
    panel.setAllowsMultipleSelection(false);
    panel.setMessage(Some(&ns(message)));
    panel.setPrompt(Some(&ns("Select")));
    if panel.runModal() != NSModalResponseOK {
        return None;
    }
    panel.URL().and_then(|url| path_of(&url))
}

pub fn clipboard_text() -> Option<String> {
    NSPasteboard::generalPasteboard().stringForType(unsafe { NSPasteboardTypeString }).map(|s| s.to_string())
}

pub fn set_clipboard_text(text: &str) {
    let board = NSPasteboard::generalPasteboard();
    board.clearContents();
    board.setString_forType(&ns(text), unsafe { NSPasteboardTypeString });
}

/// Files on a pasteboard: what was dropped on the window.
pub fn file_paths(board: &NSPasteboard) -> Vec<String> {
    let classes = NSArray::from_slice(&[NSURL::class()]);
    let Some(urls) = (unsafe { board.readObjectsForClasses_options(&classes, None) }) else { return Vec::new() };
    urls.to_vec().into_iter().filter_map(|url| url.downcast::<NSURL>().ok()).filter_map(|url| path_of(&url)).collect()
}

/// What a file or link handed to the app by the system is, as the add flow
/// wants it: a path for a file, the link itself for `magnet:`.
pub fn source_of(url: &NSURL) -> Option<String> {
    if url.isFileURL() { path_of(url) } else { url.absoluteString().map(|s| s.to_string()) }
}

/// The light or dark system appearance, to pin a window to.
pub fn appearance(dark: bool) -> Option<Retained<NSAppearance>> {
    NSAppearance::appearanceNamed(unsafe { if dark { NSAppearanceNameDarkAqua } else { NSAppearanceNameAqua } })
}

pub fn system_prefers_dark() -> bool {
    let (light, dark) = unsafe { (NSAppearanceNameAqua, NSAppearanceNameDarkAqua) };
    // The application's appearance follows the system as long as nothing
    // overrides it; the shell only ever overrides the window's.
    let app = NSApplication::sharedApplication(mtm());
    app.effectiveAppearance().bestMatchFromAppearancesWithNames(&NSArray::from_slice(&[light, dark])).is_some_and(|best| &*best == dark)
}

/// Show a folder in the Finder.
pub fn open_folder(dir: &Path) {
    let url = NSURL::fileURLWithPath_isDirectory(&ns(&dir.to_string_lossy()), true);
    NSWorkspace::sharedWorkspace().openURL(&url);
}

/// Open a web page in the browser.
pub fn open_url(url: &str) {
    if let Some(url) = NSURL::URLWithString(&ns(url)) {
        NSWorkspace::sharedWorkspace().openURL(&url);
    }
}

/// Open a file in the default text editor: a `.toml` file has no
/// application of its own to open it with.
pub fn open_in_editor(path: &Path) {
    let _ = std::process::Command::new("/usr/bin/open").arg("-t").arg(path).status();
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Start Ferrite at login, or stop doing so, with a launch agent: unlike a
/// login item registered through `SMAppService` it can pass `--minimized`,
/// and it works for a binary that is not in an app bundle.
pub fn set_start_on_login(enabled: bool) {
    let (Some(home), Ok(exe)) = (std::env::var_os("HOME"), std::env::current_exe()) else { return };
    let dir = PathBuf::from(home).join("Library").join("LaunchAgents");
    let file = dir.join(format!("{BUNDLE_ID}.plist"));
    let program = format!("<string>{}</string>", xml_escape(&exe.to_string_lossy()));
    let current = std::fs::read_to_string(&file).unwrap_or_default();
    if !enabled {
        // Another copy of Ferrite may have asked to start at login; that is
        // not this copy's to undo.
        if current.contains(&program) {
            let _ = std::fs::remove_file(&file);
        }
        return;
    }
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{BUNDLE_ID}</string>
    <key>ProgramArguments</key>
    <array>
        {program}
        <string>--minimized</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#
    );
    if current != plist {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(&file, plist);
    }
}

/// A short stable id for the profile in use, so separate profiles (state
/// directories) count as separate instances.
pub fn instance_tag(state_dir: &Path) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for b in state_dir.to_string_lossy().to_lowercase().bytes() {
        hash = (hash ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

unsafe extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
}
const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;

/// Claim the profile for this process. False means another Ferrite already
/// runs on it. The lock is the kernel's, so it cannot outlive a crash.
pub fn claim_instance(state_dir: &Path) -> bool {
    let _ = std::fs::create_dir_all(state_dir);
    let Ok(file) = OpenOptions::new().create(true).append(true).open(state_dir.join("instance.lock")) else {
        // Nothing to lock on. Starting is more use than refusing to.
        return true;
    };
    let claimed = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0;
    if claimed {
        // Held for as long as the process lives.
        std::mem::forget(file);
    }
    claimed
}
