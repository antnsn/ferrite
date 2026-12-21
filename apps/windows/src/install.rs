//! Ferrite's place in Windows: opening `.torrent` files and magnet links,
//! knowing whether this copy was installed by the setup program, and
//! removing an installed copy again. Everything is per user (HKCU and the
//! user's own folders), so nothing here needs administrator rights.

use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegDeleteKeyW, RegDeleteTreeW, RegGetValueW, RegSetKeyValueW,
};
use windows_sys::Win32::UI::Shell::{ASSOCSTR_EXECUTABLE, AssocQueryStringW, SHChangeNotify, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::native::w;

/// Where per-user registrations live, below HKCU.
const SOFTWARE: &str = "Software";
const TORRENT_ID: &str = "Ferrite.torrent";
const MAGNET_ID: &str = "Ferrite.magnet";
const UNINSTALL_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Ferrite";
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn set(key: &str, name: &str, value: &str) {
    let (key, name, value) = (w(key), w(name), w(value));
    unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_SZ, value.as_ptr() as *const c_void, (value.len() * 2) as u32);
    }
}

fn get(key: &str, name: &str) -> Option<String> {
    let (key, name) = (w(key), w(name));
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, null_mut(), buf.as_mut_ptr() as *mut c_void, &mut size)
    };
    (status == 0).then(|| {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
        String::from_utf16_lossy(&buf[..len])
    })
}

fn delete_key(key: &str) {
    unsafe {
        RegDeleteTreeW(HKEY_CURRENT_USER, w(key).as_ptr());
        RegDeleteKeyW(HKEY_CURRENT_USER, w(key).as_ptr());
    }
}

fn delete_value(key: &str, name: &str) {
    unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, w(key).as_ptr(), w(name).as_ptr()) };
}

fn exe() -> Option<String> {
    std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned())
}

fn open_command(exe: &str) -> String {
    format!("\"{exe}\" \"%1\"")
}

/// Register Ferrite as the app for `.torrent` files and magnet links, or
/// take the registration away again. Safe to repeat: it runs whenever the
/// configuration is applied, which also keeps the path right after a move.
pub fn set_default_app(enabled: bool) {
    let Some(exe) = exe() else { return };
    if register(SOFTWARE, &exe, enabled) {
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, 0, null(), null()) };
    }
}

/// Write or remove the registration below `root`. True if anything changed.
fn register(root: &str, exe: &str, enabled: bool) -> bool {
    let command = open_command(exe);
    let class = |id: &str| format!("{root}\\Classes\\{id}");
    let capabilities = format!("{root}\\Ferrite\\Capabilities");
    let registered = format!("{root}\\RegisteredApplications");
    let (capabilities, registered) = (capabilities.as_str(), registered.as_str());
    let magnet = class("magnet");
    let torrent_ext = class(".torrent");
    if enabled {
        set(&class(TORRENT_ID), "", "BitTorrent file");
        set(&format!("{}\\DefaultIcon", class(TORRENT_ID)), "", &format!("\"{exe}\",0"));
        set(&format!("{}\\shell\\open\\command", class(TORRENT_ID)), "", &command);
        set(&torrent_ext, "", TORRENT_ID);
        set(&torrent_ext, "Content Type", "application/x-bittorrent");
        set(&format!("{torrent_ext}\\OpenWithProgids"), TORRENT_ID, "");

        for id in [MAGNET_ID, "magnet"] {
            set(&class(id), "", "URL:Magnet link");
            set(&class(id), "URL Protocol", "");
            set(&format!("{}\\DefaultIcon", class(id)), "", &format!("\"{exe}\",0"));
            set(&format!("{}\\shell\\open\\command", class(id)), "", &command);
        }

        set(capabilities, "ApplicationName", "Ferrite");
        set(capabilities, "ApplicationDescription", "A BitTorrent client");
        set(&format!("{capabilities}\\FileAssociations"), ".torrent", TORRENT_ID);
        set(&format!("{capabilities}\\URLAssociations"), "magnet", MAGNET_ID);
        set(registered, "Ferrite", capabilities);
    } else {
        // Only what points at Ferrite is removed (wherever that copy is);
        // another client's registration under the same names is left alone.
        let ours = |key: &str| get(&format!("{key}\\shell\\open\\command"), "").is_some_and(|c| c.to_lowercase().contains("\\ferrite.exe\""));
        if get(capabilities, "ApplicationName").is_none() && get(&class(TORRENT_ID), "").is_none() {
            return false; // never registered: nothing to tell Explorer either
        }
        if ours(&magnet) {
            delete_key(&magnet);
        }
        if get(&torrent_ext, "").as_deref() == Some(TORRENT_ID) {
            delete_value(&torrent_ext, "");
        }
        delete_value(&format!("{torrent_ext}\\OpenWithProgids"), TORRENT_ID);
        delete_key(&class(TORRENT_ID));
        delete_key(&class(MAGNET_ID));
        delete_value(registered, "Ferrite");
        delete_key(&format!("{root}\\Ferrite"));
    }
    true
}

/// The program Windows would start for this extension or URL scheme.
fn handler(of: &str) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let status = unsafe { AssocQueryStringW(0, ASSOCSTR_EXECUTABLE, w(of).as_ptr(), w("open").as_ptr(), buf.as_mut_ptr(), &mut len) };
    (status == 0).then(|| {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
        String::from_utf16_lossy(&buf[..end])
    })
}

/// Whether Windows really opens both torrent files and magnet links with
/// this copy. Registering is not enough when the user has picked another
/// client before: only they can change that choice.
pub fn is_default_app() -> bool {
    let Some(exe) = exe() else { return false };
    [".torrent", "magnet"].iter().all(|of| handler(of).is_some_and(|h| h.eq_ignore_ascii_case(&exe)))
}

/// Open the Windows page where the user confirms Ferrite as the default.
pub fn open_default_apps_settings() {
    unsafe {
        ShellExecuteW(null_mut(), w("open").as_ptr(), w("ms-settings:defaultapps?registeredAppUser=Ferrite").as_ptr(), null(), null(), SW_SHOWNORMAL);
    }
}

/// Where the setup program puts Ferrite.
pub fn install_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Programs").join("Ferrite"))
}

/// Whether this copy runs from where the setup program put it. Only such a
/// copy updates itself: a portable one may sit anywhere, read-only included.
pub fn is_installed() -> bool {
    let here = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    match (here, install_dir()) {
        (Some(a), Some(b)) => a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()),
        _ => false,
    }
}

/// Remove what an update left behind: a running program cannot be
/// overwritten, so the setup program moves it aside as `*.old`.
pub fn remove_leftovers() {
    let Some(dir) = install_dir().filter(|_| is_installed()) else { return };
    // Right after an update the program we replaced may still be closing,
    // and its file cannot be deleted until it has: try a few times.
    std::thread::spawn(move || {
        for _ in 0..4 {
            let mut left = false;
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                if entry.file_name().to_string_lossy().contains(".exe.old") {
                    left |= std::fs::remove_file(entry.path()).is_err();
                }
            }
            if !left {
                return;
            }
            std::thread::sleep(std::time::Duration::from_secs(5));
        }
    });
}

/// Run the downloaded setup program silently and wait for it.
pub fn run_setup(setup: &Path) -> Result<(), String> {
    let status = std::process::Command::new(setup)
        .arg("--update")
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("the setup program did not start: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("the setup program failed ({status})")) }
}

fn start_menu_shortcut() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join("Microsoft\\Windows\\Start Menu\\Programs\\Ferrite.lnk"))
}

/// Take an installed Ferrite out of Windows: its registrations and its
/// shortcut. Settings and torrents stay. Follow with [`remove_program_folder`].
pub fn uninstall() {
    set_default_app(false);
    delete_value(RUN_KEY, "Ferrite");
    delete_key(UNINSTALL_KEY);
    if let Some(shortcut) = start_menu_shortcut() {
        let _ = std::fs::remove_file(shortcut);
    }
}

/// Delete the folder Ferrite was installed in. This program is still running
/// from it, so a detached command does it a moment after we are gone: call
/// this last, right before exiting.
pub fn remove_program_folder() {
    if let Some(dir) = install_dir().filter(|_| is_installed()) {
        let script = format!("ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{}\"", dir.display());
        let _ = std::process::Command::new("cmd.exe")
            .raw_arg(format!("/c {script}"))
            .current_dir(std::env::temp_dir())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch key below HKCU, removed again when the test ends.
    struct Scratch(String);
    impl Scratch {
        fn new(name: &str) -> Scratch {
            Scratch(format!("Software\\Ferrite-test-{name}-{}", std::process::id()))
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            delete_key(&self.0);
        }
    }

    #[test]
    fn registering_writes_what_windows_reads_and_unregistering_removes_it() {
        let scratch = Scratch::new("register");
        let root = scratch.0.as_str();
        let exe = "C:\\Programs\\Ferrite\\ferrite.exe";
        assert!(!register(root, exe, false), "nothing to remove before the first registration");

        assert!(register(root, exe, true));
        let command = Some("\"C:\\Programs\\Ferrite\\ferrite.exe\" \"%1\"".to_string());
        assert_eq!(get(&format!("{root}\\Classes\\.torrent"), "").as_deref(), Some("Ferrite.torrent"));
        assert_eq!(get(&format!("{root}\\Classes\\Ferrite.torrent\\shell\\open\\command"), ""), command);
        assert_eq!(get(&format!("{root}\\Classes\\magnet\\shell\\open\\command"), ""), command);
        assert_eq!(get(&format!("{root}\\Classes\\magnet"), "URL Protocol").as_deref(), Some(""));
        assert_eq!(get(&format!("{root}\\Ferrite\\Capabilities\\URLAssociations"), "magnet").as_deref(), Some("Ferrite.magnet"));
        assert_eq!(get(&format!("{root}\\RegisteredApplications"), "Ferrite"), Some(format!("{root}\\Ferrite\\Capabilities")));

        assert!(register(root, exe, false));
        for gone in ["Classes\\Ferrite.torrent", "Classes\\Ferrite.magnet", "Classes\\magnet", "Ferrite\\Capabilities"] {
            assert_eq!(get(&format!("{root}\\{gone}"), ""), None, "{gone} is still there");
        }
        assert_eq!(get(&format!("{root}\\Classes\\.torrent"), ""), None);
        assert_eq!(get(&format!("{root}\\RegisteredApplications"), "Ferrite"), None);
    }

    #[test]
    fn another_clients_registration_survives_unregistering() {
        let scratch = Scratch::new("other");
        let root = scratch.0.as_str();
        let exe = "C:\\Programs\\Ferrite\\ferrite.exe";
        register(root, exe, true);
        // The user then installs another client, which takes both over.
        let other = "\"C:\\Other\\other.exe\" \"%1\"";
        set(&format!("{root}\\Classes\\magnet\\shell\\open\\command"), "", other);
        set(&format!("{root}\\Classes\\.torrent"), "", "Other.torrent");

        register(root, exe, false);
        assert_eq!(get(&format!("{root}\\Classes\\magnet\\shell\\open\\command"), "").as_deref(), Some(other));
        assert_eq!(get(&format!("{root}\\Classes\\.torrent"), "").as_deref(), Some("Other.torrent"));
    }
}
