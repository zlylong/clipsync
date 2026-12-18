//! 用 Windows 命名事件通知正在运行的图形界面，例如再次双击程序时显示已有窗口。

use std::ffi::c_void;

use sha2::{Digest, Sha256};

use crate::config::config_dir;
use crate::protocol::hex;

pub const SHOW: &str = "show";
/// 有文件等待发送。
pub const SEND: &str = "send";
pub const QUIT: &str = "quit";

type Handle = *mut c_void;

const EVENT_MODIFY_STATE: u32 = 0x0002;
const INFINITE: u32 = u32::MAX;
const WAIT_OBJECT_0: u32 = 0;
const ASFW_ANY: u32 = u32::MAX;

#[link(name = "kernel32")]
extern "system" {
    fn CreateEventW(attributes: *const c_void, manual: i32, initial: i32, name: *const u16) -> Handle;
    fn OpenEventW(access: u32, inherit: i32, name: *const u16) -> Handle;
    fn SetEvent(event: Handle) -> i32;
    fn WaitForSingleObject(handle: Handle, timeout: u32) -> u32;
    fn CloseHandle(handle: Handle) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn AllowSetForegroundWindow(process: u32) -> i32;
}

/// 通知正在运行的图形界面；没有界面在监听时返回 false。
pub fn raise(signal: &str) -> bool {
    let Some(name) = event_name(signal) else {
        return false;
    };
    // SAFETY: name 以 NUL 结尾；句柄非空时才使用，并且只关闭一次。
    unsafe {
        let event = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
        if event.is_null() {
            return false;
        }
        // 允许对方把窗口带到前台，否则只会在任务栏闪烁。
        AllowSetForegroundWindow(ASFW_ANY);
        let raised = SetEvent(event) != 0;
        CloseHandle(event);
        raised
    }
}

/// 在后台线程中监听，每次收到通知时调用 `action`。
pub fn listen(signal: &str, action: impl Fn() + Send + 'static) {
    let Some(name) = event_name(signal) else {
        return;
    };
    std::thread::spawn(move || {
        // SAFETY: name 以 NUL 结尾；事件句柄由本线程独占，直到进程退出。
        unsafe {
            let event = CreateEventW(std::ptr::null(), 0, 0, name.as_ptr());
            if event.is_null() {
                return;
            }
            while WaitForSingleObject(event, INFINITE) == WAIT_OBJECT_0 {
                action();
            }
        }
    });
}

/// 名称包含配置目录的摘要，使用不同配置目录的实例互不影响。
fn event_name(signal: &str) -> Option<Vec<u16>> {
    let directory = config_dir().ok()?;
    let digest = hex(&Sha256::digest(directory.to_string_lossy().as_bytes())[..8]);
    Some(format!("Local\\ClipSync-{digest}-{signal}").encode_utf16().chain([0]).collect())
}
