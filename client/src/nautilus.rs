//! 与 GNOME 的“文件”应用集成：在右键菜单的“脚本”中加入发送命令。

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::config::user_data_base;

const MENU_TEXT: &str = "发送到我的设备（ClipSync）";

pub fn enable_menu() -> Result<()> {
    let path = script_path()?;
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(&path, script()?).with_context(|| format!("无法写入 {}", path.display()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

pub fn disable_menu() -> Result<()> {
    match fs::remove_file(script_path()?) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// 程序移动过位置时，旧的脚本已经失效，视为未启用。
pub fn is_menu_enabled() -> bool {
    let Ok(path) = script_path() else { return false };
    fs::read_to_string(path).is_ok_and(|text| script().is_ok_and(|script| script == text))
}

fn script_path() -> Result<PathBuf> {
    Ok(user_data_base()?.join("nautilus").join("scripts").join(MENU_TEXT))
}

/// “文件”应用把选中的文件作为参数传入。
fn script() -> Result<String> {
    let program = std::env::current_exe()?;
    let program = program.to_str().context("程序路径含有无法识别的字符")?.replace('\'', r"'\''");
    Ok(format!("#!/bin/sh\nfor file in \"$@\"; do\n  '{program}' --send \"$file\"\ndone\n"))
}
