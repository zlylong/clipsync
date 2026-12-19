//! 用 Unix 套接字通知正在运行的图形界面，例如再次打开程序时显示已有窗口。

use std::fs;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

use anyhow::Result;

use crate::config::config_dir;
use crate::log::log;

pub const SHOW: &str = "show";
/// 有文件等待发送。
pub const SEND: &str = "send";
pub const QUIT: &str = "quit";

/// 通知正在运行的图形界面；没有界面在监听时返回 false。
pub fn raise(signal: &str) -> bool {
    socket(signal).is_ok_and(|path| UnixStream::connect(path).is_ok())
}

/// 在后台线程中监听，每次收到通知时调用 `action`。只由持有实例锁的进程调用。
pub fn listen(signal: &str, action: impl Fn() + Send + 'static) {
    let listener = socket(signal).and_then(|path| {
        let _ = fs::remove_file(&path); // 上次运行留下的
        Ok(UnixListener::bind(path)?)
    });
    match listener {
        Ok(listener) => {
            std::thread::spawn(move || {
                while listener.accept().is_ok() {
                    action();
                }
            });
        }
        Err(error) => log(format!("无法接收其他进程的通知：{error:#}")),
    }
}

/// 放在配置目录中，使用不同配置目录的实例互不影响。
fn socket(signal: &str) -> Result<PathBuf> {
    Ok(config_dir()?.join(format!("{signal}.sock")))
}
