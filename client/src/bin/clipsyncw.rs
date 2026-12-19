//! 图形界面版本：托盘图标和设置窗口。Windows 上是 clipsyncw.exe，Linux 上安装为 clipsync-gui。
//! 参数 `--tray` 表示只显示托盘图标，用于登录时自动启动；
//! `--send <文件>` 由文件右键菜单调用。
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::ffi::OsString;
use std::process::ExitCode;

use clipsync_core::gui;

fn main() -> ExitCode {
    // 文件名可能含有任意字符，所以用 args_os。
    let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    #[cfg(not(windows))]
    if let Some(result) = without_display(&arguments) {
        return finish(result);
    }
    let (result, problem) = match arguments.as_slice() {
        [flag, path] if flag == "--send" => (gui::send(path.as_ref()), "无法发送文件"),
        [flag] if flag == "--tray" => (gui::run(true), "ClipSync 无法启动"),
        _ => (gui::run(false), "ClipSync 无法启动"),
    };
    finish(result.inspect_err(|error| gui::message_box(&format!("{problem}：{error:#}"))))
}

fn finish(result: anyhow::Result<()>) -> ExitCode {
    if result.is_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

/// 不需要图形界面的命令；没有桌面时也只能在后台同步。
#[cfg(not(windows))]
fn without_display(arguments: &[OsString]) -> Option<anyhow::Result<()>> {
    use std::path::Path;

    match arguments {
        // 能执行到这里，就说明图形界面所需的系统库齐全。
        [flag] if flag == "--version" => {
            println!("clipsync {}", env!("CARGO_PKG_VERSION"));
            Some(Ok(()))
        }
        // 打包时使用。
        [flag, share, program] if flag == "--desktop-files" => {
            Some(clipsync_core::desktop::write_entries(Path::new(share), Path::new(program)))
        }
        _ => match gui::prepare() {
            Ok(()) => None,
            Err(_) if arguments.iter().any(|flag| flag == "--tray") => {
                Some(clipsync_core::run_without_gui())
            }
            Err(error) => {
                eprintln!("无法打开图形界面：{error:#}");
                Some(Err(error))
            }
        },
    }
}
