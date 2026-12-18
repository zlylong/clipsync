//! Windows 图形界面版本：托盘图标和设置窗口，没有控制台窗口。
//! 参数 `--tray` 表示只显示托盘图标，用于登录时自动启动；
//! `--send <文件>` 由文件右键菜单调用。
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
    use clipsync_core::gui;

    // 文件名可能含有任意字符，所以用 args_os。
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let (result, problem) = match arguments.as_slice() {
        [flag, path] if flag == "--send" => (gui::send(path.as_ref()), "无法发送文件"),
        [flag] if flag == "--tray" => (gui::run(true), "ClipSync 无法启动"),
        _ => (gui::run(false), "ClipSync 无法启动"),
    };
    result.inspect_err(|error| gui::message_box(&format!("{problem}：{error:#}")))
}

#[cfg(not(windows))]
fn run() -> anyhow::Result<()> {
    clipsync_core::run_background()
}
