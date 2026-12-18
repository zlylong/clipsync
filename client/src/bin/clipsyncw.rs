//! Windows 图形界面版本：托盘图标和设置窗口，没有控制台窗口。
//! 参数 `--tray` 表示只显示托盘图标，用于登录时自动启动。
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::process::ExitCode;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(windows)]
fn run() -> anyhow::Result<()> {
    let tray_only = std::env::args().any(|argument| argument == "--tray");
    clipsync_core::gui::run(tray_only)
        .inspect_err(|error| clipsync_core::gui::message_box(&format!("ClipSync 无法启动：{error:#}")))
}

#[cfg(not(windows))]
fn run() -> anyhow::Result<()> {
    clipsync_core::run_background()
}
