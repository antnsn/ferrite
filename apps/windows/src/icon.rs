//! The window and notification-area icon.

use std::ptr::null_mut;

use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};

use crate::logo::render;

pub fn app_icon(size: usize) -> HICON {
    let pixels = render(size);
    let mask = vec![0u8; size * size / 8 + size];
    unsafe {
        let color = CreateBitmap(size as i32, size as i32, 1, 32, pixels.as_ptr().cast());
        let mono = CreateBitmap(size as i32, size as i32, 1, 1, mask.as_ptr().cast());
        let info = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mono, hbmColor: color };
        let icon = CreateIconIndirect(&info);
        DeleteObject(color);
        DeleteObject(mono);
        if icon.is_null() { null_mut() } else { icon }
    }
}
