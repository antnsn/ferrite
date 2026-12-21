//! The Windows setup program: puts Ferrite in the user's own program folder,
//! adds it to the Start menu and to Windows' list of installed apps, and
//! starts it. Run with `--update` it only replaces the programs, silently:
//! that is how an installed Ferrite updates itself.
//!
//! Everything is per user, so it never asks for administrator rights.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("ferrite-setup only runs on Windows.");
}

#[cfg(windows)]
fn main() {
    std::process::exit(setup::run());
}

#[cfg(windows)]
mod setup {
    use std::ffi::c_void;
    use std::mem::zeroed;
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::S_OK;
    use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_DWORD, REG_SZ, RegSetKeyValueW};
    use windows_sys::Win32::UI::Controls::{
        TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TDCBF_CANCEL_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION, TDF_VERIFICATION_FLAG_CHECKED,
        TaskDialogIndirect,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};
    use windows_sys::core::GUID;

    /// The programs, packed by the build script.
    static PAYLOAD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/payload.bin"));
    const VERSION: &str = env!("CARGO_PKG_VERSION");
    const APP: &str = "ferrite.exe";
    const UNINSTALL_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Ferrite";
    const ID_INSTALL: i32 = 100;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// The files inside a packed payload: (name, contents).
    pub fn unpack(payload: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
        if payload.is_empty() {
            return Err("This setup program was built without the programs to install.".into());
        }
        let broken = || "This setup program is damaged. Download it again.".to_string();
        let data = miniz_oxide::inflate::decompress_to_vec(payload).map_err(|_| broken())?;
        let mut rest = data.as_slice();
        let mut take = |n: usize| -> Result<&[u8], String> {
            if rest.len() < n {
                return Err(broken());
            }
            let (head, tail) = rest.split_at(n);
            rest = tail;
            Ok(head)
        };
        let count = u32::from_le_bytes(take(4)?.try_into().unwrap());
        let mut files = Vec::new();
        for _ in 0..count {
            let len = u32::from_le_bytes(take(4)?.try_into().unwrap()) as usize;
            let name = String::from_utf8(take(len)?.to_vec()).map_err(|_| broken())?;
            // A name is a file in the install folder, never a path out of it.
            if name.is_empty() || name.contains(['/', '\\', ':']) {
                return Err(broken());
            }
            let len = u64::from_le_bytes(take(8)?.try_into().unwrap()) as usize;
            files.push((name, take(len)?.to_vec()));
        }
        Ok(files)
    }

    /// A name next to `target` that is free to move the old file to. A
    /// program that is running can be renamed but not deleted, so an earlier
    /// leftover may still be in the way.
    fn aside(target: &Path) -> PathBuf {
        let name = target.file_name().unwrap_or_default().to_string_lossy().into_owned();
        (0..100)
            .map(|n| target.with_file_name(if n == 0 { format!("{name}.old") } else { format!("{name}.old{n}") }))
            .find(|p| {
                let _ = std::fs::remove_file(p);
                !p.exists()
            })
            .unwrap_or_else(|| target.with_file_name(format!("{name}.old")))
    }

    /// Put the files in `dir`, moving what is there out of the way first:
    /// that works even for a program that is running. Either every file is
    /// replaced or, on failure, the folder is as it was.
    pub fn place(dir: &Path, files: &[(String, Vec<u8>)]) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
        let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut written: Vec<PathBuf> = Vec::new();
        let result = files.iter().try_for_each(|(name, data)| {
            let target = dir.join(name);
            if target.exists() {
                let old = aside(&target);
                std::fs::rename(&target, &old).map_err(|e| format!("Could not replace {}: {e}", target.display()))?;
                moved.push((target.clone(), old));
            }
            written.push(target.clone());
            std::fs::write(&target, data).map_err(|e| format!("Could not write {}: {e}", target.display()))
        });
        if result.is_err() {
            for target in &written {
                let _ = std::fs::remove_file(target);
            }
            for (target, old) in moved.iter().rev() {
                let _ = std::fs::rename(old, target);
            }
        }
        result
    }

    fn install_dir() -> Result<PathBuf, String> {
        let base = std::env::var_os("LOCALAPPDATA").ok_or("Windows did not say where your programs go (LOCALAPPDATA is not set).")?;
        Ok(PathBuf::from(base).join("Programs").join("Ferrite"))
    }

    fn set_text(key: &str, name: &str, value: &str) {
        let (key, name, value) = (w(key), w(name), w(value));
        unsafe {
            RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_SZ, value.as_ptr() as *const c_void, (value.len() * 2) as u32);
        }
    }

    fn set_number(key: &str, name: &str, value: u32) {
        let (key, name) = (w(key), w(name));
        unsafe {
            RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_DWORD, &value as *const u32 as *const c_void, 4);
        }
    }

    /// The entry in Windows' list of installed apps.
    fn register(dir: &Path, bytes: usize) {
        let app = dir.join(APP);
        set_text(UNINSTALL_KEY, "DisplayName", "Ferrite");
        set_text(UNINSTALL_KEY, "DisplayVersion", VERSION);
        set_text(UNINSTALL_KEY, "Publisher", "Ferrite");
        set_text(UNINSTALL_KEY, "URLInfoAbout", "https://ferrite.antnsn.dev");
        set_text(UNINSTALL_KEY, "DisplayIcon", &format!("{},0", app.display()));
        set_text(UNINSTALL_KEY, "InstallLocation", &dir.to_string_lossy());
        set_text(UNINSTALL_KEY, "UninstallString", &format!("\"{}\" --uninstall", app.display()));
        set_number(UNINSTALL_KEY, "EstimatedSize", (bytes / 1024) as u32);
        set_number(UNINSTALL_KEY, "NoModify", 1);
        set_number(UNINSTALL_KEY, "NoRepair", 1);
    }

    const CLSID_SHELL_LINK: GUID = GUID { data1: 0x0002_1401, data2: 0, data3: 0, data4: [0xC0, 0, 0, 0, 0, 0, 0, 0x46] };
    const IID_SHELL_LINK_W: GUID = GUID { data1: 0x0002_14F9, data2: 0, data3: 0, data4: [0xC0, 0, 0, 0, 0, 0, 0, 0x46] };
    const IID_PERSIST_FILE: GUID = GUID { data1: 0x0000_010B, data2: 0, data3: 0, data4: [0xC0, 0, 0, 0, 0, 0, 0, 0x46] };

    /// Slot `index` of a COM object's vtable.
    unsafe fn method(obj: *mut c_void, index: usize) -> *const c_void {
        unsafe { *(*(obj as *const *const *const c_void)).add(index) }
    }

    /// A Start menu shortcut to the app. windows-sys has no COM interface
    /// definitions, so the few methods needed are called by vtable slot.
    fn shortcut(dir: &Path) {
        let Some(appdata) = std::env::var_os("APPDATA") else { return };
        let folder = PathBuf::from(appdata).join("Microsoft\\Windows\\Start Menu\\Programs");
        let _ = std::fs::create_dir_all(&folder);
        type SetString = unsafe extern "system" fn(*mut c_void, *const u16) -> i32;
        type QueryInterface = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32;
        type Save = unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32;
        type Release = unsafe extern "system" fn(*mut c_void) -> u32;
        unsafe {
            CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
            let mut link: *mut c_void = null_mut();
            if CoCreateInstance(&CLSID_SHELL_LINK, null_mut(), CLSCTX_INPROC_SERVER, &IID_SHELL_LINK_W, &mut link) != S_OK || link.is_null() {
                return;
            }
            std::mem::transmute::<_, SetString>(method(link, 20))(link, w(&dir.join(APP).to_string_lossy()).as_ptr()); // SetPath
            std::mem::transmute::<_, SetString>(method(link, 9))(link, w(&dir.to_string_lossy()).as_ptr()); // SetWorkingDirectory
            std::mem::transmute::<_, SetString>(method(link, 7))(link, w("A BitTorrent client").as_ptr()); // SetDescription
            let mut file: *mut c_void = null_mut();
            if std::mem::transmute::<_, QueryInterface>(method(link, 0))(link, &IID_PERSIST_FILE, &mut file) == S_OK && !file.is_null() {
                let path = w(&folder.join("Ferrite.lnk").to_string_lossy());
                std::mem::transmute::<_, Save>(method(file, 6))(file, path.as_ptr(), 1);
                std::mem::transmute::<_, Release>(method(file, 2))(file);
            }
            std::mem::transmute::<_, Release>(method(link, 2))(link);
        }
    }

    fn error_box(text: &str) {
        unsafe { MessageBoxW(null_mut(), w(text).as_ptr(), w("Ferrite Setup").as_ptr(), MB_ICONERROR) };
    }

    /// Ask before doing anything. `None`: the user said no. Otherwise
    /// whether Ferrite should open torrent files and magnet links.
    fn ask(dir: &Path, upgrade: bool) -> Option<bool> {
        let title = w("Ferrite Setup");
        let heading = w(&if upgrade { format!("Update Ferrite to {VERSION}?") } else { format!("Install Ferrite {VERSION}?") });
        let body = w(&format!(
            "Ferrite is installed for you only, in\n{}\n\nNo administrator rights are needed, and it keeps itself up to date.",
            dir.display()
        ));
        let button_text = w(if upgrade { "Update" } else { "Install" });
        let tick = w("Open .torrent files and magnet links with Ferrite");
        let buttons = [TASKDIALOG_BUTTON { nButtonID: ID_INSTALL, pszButtonText: button_text.as_ptr() }];
        unsafe {
            let mut config: TASKDIALOGCONFIG = zeroed();
            config.cbSize = size_of::<TASKDIALOGCONFIG>() as u32;
            config.hInstance = GetModuleHandleW(null());
            config.dwFlags = TDF_ALLOW_DIALOG_CANCELLATION | TDF_VERIFICATION_FLAG_CHECKED;
            config.dwCommonButtons = TDCBF_CANCEL_BUTTON;
            config.pszWindowTitle = title.as_ptr();
            config.Anonymous1.pszMainIcon = 1 as *const u16; // the icon resource
            config.pszMainInstruction = heading.as_ptr();
            config.pszContent = body.as_ptr();
            config.cButtons = 1;
            config.pButtons = buttons.as_ptr();
            config.nDefaultButton = ID_INSTALL;
            // An update keeps the choice that was made at install.
            if !upgrade {
                config.pszVerificationText = tick.as_ptr();
            }
            let (mut pressed, mut ticked) = (0i32, 0i32);
            if TaskDialogIndirect(&config, &mut pressed, null_mut(), &mut ticked) != S_OK || pressed != ID_INSTALL {
                return None;
            }
            Some(!upgrade && ticked != 0)
        }
    }

    fn install(silent: bool) -> Result<(), String> {
        let files = unpack(PAYLOAD)?;
        let dir = install_dir()?;
        let upgrade = dir.join(APP).exists();
        if silent && !upgrade {
            return Err("Ferrite is not installed here.".into());
        }
        let default_app = if silent { false } else { ask(&dir, upgrade).ok_or(String::new())? };
        place(&dir, &files)?;
        register(&dir, files.iter().map(|(_, data)| data.len()).sum());
        if !silent {
            shortcut(&dir);
            let mut app = std::process::Command::new(dir.join(APP));
            if default_app {
                app.arg("--default-app");
            }
            app.current_dir(&dir).spawn().map_err(|e| format!("Ferrite is installed, but did not start: {e}"))?;
        }
        Ok(())
    }

    pub fn run() -> i32 {
        let silent = std::env::args().skip(1).any(|a| a == "--update");
        match install(silent) {
            Ok(()) => 0,
            Err(message) => {
                // An empty message is the user saying no.
                if !silent && !message.is_empty() {
                    error_box(&message);
                }
                1
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn packed(files: &[(&str, &[u8])]) -> Vec<u8> {
            let mut out = (files.len() as u32).to_le_bytes().to_vec();
            for (name, data) in files {
                out.extend((name.len() as u32).to_le_bytes());
                out.extend(name.as_bytes());
                out.extend((data.len() as u64).to_le_bytes());
                out.extend(*data);
            }
            miniz_oxide::deflate::compress_to_vec(&out, 6)
        }

        #[test]
        fn a_payload_unpacks_to_its_files() {
            let files = unpack(&packed(&[("a.exe", b"one"), ("b.exe", b"")])).unwrap();
            assert_eq!(files, vec![("a.exe".to_string(), b"one".to_vec()), ("b.exe".to_string(), Vec::new())]);
        }

        #[test]
        fn an_empty_cut_or_escaping_payload_is_refused() {
            assert!(unpack(&[]).is_err());
            assert!(unpack(b"not deflate").is_err());
            let whole = packed(&[("a.exe", b"contents")]);
            let raw = miniz_oxide::inflate::decompress_to_vec(&whole).unwrap();
            let cut = miniz_oxide::deflate::compress_to_vec(&raw[..raw.len() - 3], 6);
            assert!(unpack(&cut).is_err());
            assert!(unpack(&packed(&[("..\\evil.exe", b"x")])).is_err());
            assert!(unpack(&packed(&[("sub/evil.exe", b"x")])).is_err());
        }

        #[test]
        fn placing_replaces_files_and_keeps_the_old_ones_aside() {
            let dir = tempfile::tempdir().unwrap();
            let files = |v: &[u8]| vec![("a.exe".to_string(), v.to_vec()), ("b.exe".to_string(), v.to_vec())];
            place(dir.path(), &files(b"one")).unwrap();
            assert_eq!(std::fs::read(dir.path().join("a.exe")).unwrap(), b"one");
            assert!(!dir.path().join("a.exe.old").exists());

            place(dir.path(), &files(b"two")).unwrap();
            assert_eq!(std::fs::read(dir.path().join("b.exe")).unwrap(), b"two");
            assert_eq!(std::fs::read(dir.path().join("b.exe.old")).unwrap(), b"one");

            // The earlier leftover cannot be deleted, as a running program
            // cannot: the next one gets another name.
            use std::os::windows::fs::OpenOptionsExt;
            let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(dir.path().join("a.exe.old")).unwrap();
            place(dir.path(), &files(b"three")).unwrap();
            assert_eq!(std::fs::read(dir.path().join("a.exe")).unwrap(), b"three");
            assert_eq!(std::fs::read(dir.path().join("a.exe.old1")).unwrap(), b"two");
            drop(held);
        }

        #[test]
        fn a_failed_placing_leaves_the_folder_as_it_was() {
            let dir = tempfile::tempdir().unwrap();
            place(dir.path(), &[("a.exe".to_string(), b"one".to_vec())]).unwrap();
            // The second name cannot be written: a folder is in its place.
            std::fs::create_dir(dir.path().join("b.exe")).unwrap();
            std::fs::write(dir.path().join("b.exe").join("keep"), b"").unwrap();
            let files = [("a.exe".to_string(), b"two".to_vec()), ("c.exe".to_string(), b"two".to_vec()), ("b.exe\u{0}".to_string(), b"two".to_vec())];
            assert!(place(dir.path(), &files).is_err());
            assert_eq!(std::fs::read(dir.path().join("a.exe")).unwrap(), b"one");
            assert!(!dir.path().join("c.exe").exists());
        }
    }
}
