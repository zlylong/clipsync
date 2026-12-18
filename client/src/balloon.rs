//! 通过托盘图标显示 Windows 通知。托盘库没有提供这项功能，因此直接调用系统接口。

use std::ffi::c_void;

#[repr(C)]
struct NotifyIconData {
    size: u32,
    window: *mut c_void,
    id: u32,
    flags: u32,
    callback_message: u32,
    icon: *mut c_void,
    tip: [u16; 128],
    state: u32,
    state_mask: u32,
    info: [u16; 256],
    version: u32,
    info_title: [u16; 64],
    info_flags: u32,
    guid: [u32; 4],
    balloon_icon: *mut c_void,
}

const NIM_MODIFY: u32 = 1;
const NIF_INFO: u32 = 0x10;
const NIIF_INFO: u32 = 1;
const NIIF_WARNING: u32 = 2;
/// 托盘库不公开图标编号，它从很小的数字开始分配。
const MAX_ICON_ID: u32 = 64;

#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconW(message: u32, data: *const NotifyIconData) -> i32;
}

/// 显示一条通知。`window` 是托盘图标所属的窗口。
pub fn show(window: *mut c_void, title: &str, text: &str, warning: bool) {
    let mut data = NotifyIconData {
        size: size_of::<NotifyIconData>() as u32,
        window,
        id: 0,
        flags: NIF_INFO,
        callback_message: 0,
        icon: std::ptr::null_mut(),
        tip: [0; 128],
        state: 0,
        state_mask: 0,
        info: wide(text),
        version: 0,
        info_title: wide(title),
        info_flags: if warning { NIIF_WARNING } else { NIIF_INFO },
        guid: [0; 4],
        balloon_icon: std::ptr::null_mut(),
    };
    for id in 0..MAX_ICON_ID {
        data.id = id;
        // SAFETY: data 的布局与 NOTIFYICONDATAW 相同，且在调用期间有效。
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) } != 0 {
            return;
        }
    }
}

/// 截断到缓冲区能容纳的长度，并保证以 NUL 结尾。
fn wide<const N: usize>(text: &str) -> [u16; N] {
    let mut out = [0; N];
    let mut length = 0;
    for c in text.chars() {
        if length + c.len_utf16() >= N {
            break;
        }
        length += c.encode_utf16(&mut out[length..]).len();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_system_layout() {
        assert_eq!(size_of::<NotifyIconData>(), 976);
    }

    #[test]
    fn truncates_text() {
        assert_eq!(wide::<4>("ab"), [97, 98, 0, 0]);
        assert_eq!(wide::<4>("abcdef"), [97, 98, 99, 0]);
        assert_eq!(wide::<3>("a😀"), [97, 0, 0]);
    }
}
