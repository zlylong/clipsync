//! 与 Windows 资源管理器集成：文件右键菜单，以及把待发送的文件交给正在运行的程序。

use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::autostart::command;
use crate::config::config_dir;
use crate::protocol::random_id;

const MENU_KEY: &str = r"Software\Classes\*\shell\ClipSync";
const MENU_TEXT: &str = "发送到我的设备（ClipSync）";

/// 在所有文件的右键菜单中加入发送命令，只影响当前用户。
pub fn enable_menu() -> Result<()> {
    let program = std::env::current_exe()?;
    add_value(MENU_KEY, None, MENU_TEXT)?;
    add_value(MENU_KEY, Some("Icon"), &program.display().to_string())?;
    add_value(&format!(r"{MENU_KEY}\command"), None, &menu_command(&program))
}

pub fn disable_menu() -> Result<()> {
    // 键不存在时 reg 也会报错，可以忽略。
    command("reg").args(["delete", &format!(r"HKCU\{MENU_KEY}"), "/f"]).output()?;
    Ok(())
}

/// 程序移动过位置时，旧的菜单项已经失效，视为未启用。
pub fn is_menu_enabled() -> bool {
    std::env::current_exe().is_ok_and(|program| {
        read_default(&format!(r"{MENU_KEY}\command")) == Some(menu_command(&program))
    })
}

fn menu_command(program: &Path) -> String {
    format!("\"{}\" --send \"%1\"", program.display())
}

fn add_value(key: &str, name: Option<&str>, data: &str) -> Result<()> {
    let key = format!(r"HKCU\{key}");
    let mut reg = command("reg");
    reg.args(["add", &key]);
    match name {
        Some(name) => reg.args(["/v", name]),
        None => reg.arg("/ve"),
    };
    let output = reg.args(["/t", "REG_SZ", "/d", data, "/f"]).output()?;
    if !output.status.success() {
        bail!("写入注册表失败：{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

/// 直接调用系统接口读取，避免 reg.exe 输出编码的问题。
fn read_default(key: &str) -> Option<String> {
    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            root: *mut c_void,
            key: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut c_void,
            size: *mut u32,
        ) -> i32;
    }
    const HKEY_CURRENT_USER: *mut c_void = 0x8000_0001_u32 as i32 as isize as *mut c_void;
    const RRF_RT_REG_SZ: u32 = 2;

    let key: Vec<u16> = key.encode_utf16().chain([0]).collect();
    let mut data = [0u16; 1024];
    let mut size = size_of_val(&data) as u32;
    // SAFETY: key 以 NUL 结尾；size 是缓冲区的字节数，系统不会写出界。
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            std::ptr::null(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            data.as_mut_ptr().cast(),
            &mut size,
        )
    };
    let length = data.iter().position(|&unit| unit == 0)?;
    (result == 0).then(|| String::from_utf16_lossy(&data[..length]))
}

fn outbox() -> Result<PathBuf> {
    Ok(config_dir()?.join("outbox"))
}

/// 登记一个待发送的文件。多选时每个文件由一个独立的进程登记，互不干扰。
pub fn enqueue(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    let text = path.to_str().context("文件名含有无法识别的字符")?;
    let folder = outbox()?;
    fs::create_dir_all(&folder)?;
    let entry = folder.join(random_id()?);
    // 先写临时文件再改名，读取方不会看到写了一半的内容。
    let draft = entry.with_extension("tmp");
    fs::write(&draft, text)?;
    fs::rename(&draft, &entry)?;
    Ok(entry)
}

/// 取出所有待发送的文件。
pub fn take_queued() -> Vec<PathBuf> {
    let Ok(entries) = outbox().and_then(|folder| Ok(fs::read_dir(folder)?)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|entry| entry.extension().is_none())
        .filter_map(|entry| {
            let path = fs::read_to_string(&entry).ok()?;
            fs::remove_file(&entry).ok()?;
            Some(PathBuf::from(path))
        })
        .collect()
}
