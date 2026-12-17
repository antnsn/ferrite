//! Small Win32 helpers that are not about the main window: the folder
//! picker, the clipboard, launch-at-login and instance identity.

use std::ffi::c_void;
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{HWND, S_OK};
use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW};
use windows_sys::core::GUID;

const CF_UNICODETEXT: u32 = 13;
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

/// NUL-terminated UTF-16.
pub fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

const CLSID_FILE_OPEN_DIALOG: GUID =
    GUID { data1: 0xDC1C5A9C, data2: 0xE88A, data3: 0x4DDE, data4: [0xA5, 0xA1, 0x60, 0xF8, 0x2A, 0x20, 0xAE, 0xF7] };
const IID_IFILE_OPEN_DIALOG: GUID =
    GUID { data1: 0xD57C7288, data2: 0xD4AD, data3: 0x4768, data4: [0xBE, 0x02, 0x9D, 0x96, 0x95, 0x32, 0xD9, 0x60] };
const FOS_PICKFOLDERS: u32 = 0x20;
const FOS_FORCEFILESYSTEM: u32 = 0x40;
const SIGDN_FILESYSPATH: u32 = 0x8005_8000;

/// Slot `index` of a COM object's vtable.
unsafe fn method(obj: *mut c_void, index: usize) -> *const c_void {
    unsafe { *(*(obj as *const *const *const c_void)).add(index) }
}

unsafe fn release(obj: *mut c_void) {
    unsafe {
        let f: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(method(obj, 2));
        f(obj);
    }
}

/// The modern "Select Folder" dialog (IFileOpenDialog). windows-sys has no
/// COM interface definitions, so the few methods needed are called by
/// vtable slot.
pub fn pick_folder(owner: HWND, title: &str) -> Option<String> {
    unsafe {
        let mut dialog: *mut c_void = null_mut();
        if CoCreateInstance(&CLSID_FILE_OPEN_DIALOG, null_mut(), CLSCTX_INPROC_SERVER, &IID_IFILE_OPEN_DIALOG, &mut dialog) != S_OK
            || dialog.is_null()
        {
            return None;
        }
        type SetOptions = unsafe extern "system" fn(*mut c_void, u32) -> i32;
        type SetTitle = unsafe extern "system" fn(*mut c_void, *const u16) -> i32;
        type Show = unsafe extern "system" fn(*mut c_void, HWND) -> i32;
        type GetResult = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
        type GetDisplayName = unsafe extern "system" fn(*mut c_void, u32, *mut *mut u16) -> i32;

        std::mem::transmute::<_, SetOptions>(method(dialog, 9))(dialog, FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM);
        std::mem::transmute::<_, SetTitle>(method(dialog, 17))(dialog, w(title).as_ptr());
        let mut path = None;
        if std::mem::transmute::<_, Show>(method(dialog, 3))(dialog, owner) == S_OK {
            let mut item: *mut c_void = null_mut();
            if std::mem::transmute::<_, GetResult>(method(dialog, 20))(dialog, &mut item) == S_OK && !item.is_null() {
                let mut name: *mut u16 = null_mut();
                if std::mem::transmute::<_, GetDisplayName>(method(item, 5))(item, SIGDN_FILESYSPATH, &mut name) == S_OK
                    && !name.is_null()
                {
                    let len = (0..).take_while(|&i| *name.add(i) != 0).count();
                    path = Some(String::from_utf16_lossy(std::slice::from_raw_parts(name, len)));
                    CoTaskMemFree(name as *const c_void);
                }
                release(item);
            }
        }
        release(dialog);
        path
    }
}

pub fn set_clipboard_text(owner: HWND, text: &str) -> bool {
    let wide = w(text);
    unsafe {
        if OpenClipboard(owner) == 0 {
            return false;
        }
        EmptyClipboard();
        let handle = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2);
        let mut ok = false;
        if !handle.is_null() {
            let ptr = GlobalLock(handle) as *mut u16;
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
                GlobalUnlock(handle);
                // On success the clipboard owns the memory.
                ok = !SetClipboardData(CF_UNICODETEXT, handle).is_null();
            }
        }
        CloseClipboard();
        ok
    }
}

/// Register or unregister Ferrite under the user's "Run" key.
pub fn set_start_on_login(enabled: bool) {
    let (key, name) = (w(RUN_KEY), w("Ferrite"));
    unsafe {
        if enabled {
            let Ok(exe) = std::env::current_exe() else { return };
            let command = w(&format!("\"{}\" --minimized", exe.display()));
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                command.as_ptr() as *const c_void,
                (command.len() * 2) as u32,
            );
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr());
        }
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
