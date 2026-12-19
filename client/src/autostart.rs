//! 登录时自动启动：Windows 用注册表 Run 键，Linux 用 XDG autostart。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

/// 创建子进程；在 Windows 上不会闪出控制台窗口。
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// 注册登录时自动启动。
pub fn enable() -> Result<()> {
    register(&background_program()?)
}

/// 注册自动启动并立即在后台运行，返回所启动的程序路径。
pub fn install() -> Result<PathBuf> {
    enable()?;
    let program = background_program()?;
    start(&program)?;
    Ok(program)
}

/// 在后台运行 `program`，它会取代已在运行的实例。
pub fn start(program: &Path) -> Result<()> {
    let mut command = command(program);
    #[cfg(windows)]
    command.arg("--tray");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // 独立进程组，关闭终端时不会被一并结束。
        command.args(["run", "--background"]).process_group(0);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("无法启动 {}", program.display()))?;
    Ok(())
}

#[cfg(windows)]
fn background_program() -> Result<PathBuf> {
    let program = std::env::current_exe()?.with_file_name("clipsyncw.exe");
    if !program.exists() {
        anyhow::bail!("找不到 {}，它应与 clipsync.exe 放在同一目录", program.display());
    }
    Ok(program)
}

#[cfg(windows)]
fn register(program: &Path) -> Result<()> {
    let value = format!("\"{}\" --tray", program.display());
    let output = command("reg")
        .args(["add", RUN_KEY, "/v", "ClipSync", "/t", "REG_SZ", "/d", &value, "/f"])
        .output()?;
    if !output.status.success() {
        anyhow::bail!("写入注册表失败：{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

#[cfg(windows)]
pub fn is_enabled() -> bool {
    command("reg")
        .args(["query", RUN_KEY, "/v", "ClipSync"])
        .output()
        .is_ok_and(|output| output.status.success())
}

#[cfg(windows)]
pub fn uninstall() -> Result<()> {
    // 键值不存在时 reg 也会报错，可以忽略。
    command("reg").args(["delete", RUN_KEY, "/v", "ClipSync", "/f"]).output()?;
    Ok(())
}

/// 图形界面的文件名，与命令行程序放在同一目录。
#[cfg(not(windows))]
pub const GUI_PROGRAM: &str = "clipsync-gui";

/// 自动启动的总是命令行程序，由它决定是否使用图形界面。
#[cfg(not(windows))]
pub fn background_program() -> Result<PathBuf> {
    let program = std::env::current_exe()?;
    if !is_gui(&program) {
        return Ok(program);
    }
    let program = program.with_file_name("clipsync");
    if !program.exists() {
        anyhow::bail!("找不到 {}，它应与 {GUI_PROGRAM} 放在同一目录", program.display());
    }
    Ok(program)
}

#[cfg(not(windows))]
pub fn is_gui(program: &Path) -> bool {
    program.file_name().is_some_and(|name| name == GUI_PROGRAM)
}

/// 可用的图形界面程序；没有安装它或它所需的系统库时为 None。
#[cfg(not(windows))]
pub fn gui_program() -> Option<PathBuf> {
    let program = std::env::current_exe().ok()?.with_file_name(GUI_PROGRAM);
    let works = command(&program).arg("--version").output().is_ok_and(|o| o.status.success());
    works.then_some(program)
}

/// 用图形界面取代当前进程；不可用时返回。
#[cfg(not(windows))]
pub fn switch_to_gui() {
    use std::os::unix::process::CommandExt;
    if let Some(program) = gui_program() {
        let error = command(program).arg("--tray").exec();
        crate::log::log(format!("无法启动图形界面：{error}"));
    }
}

#[cfg(not(windows))]
pub fn is_enabled() -> bool {
    desktop_file().is_ok_and(|path| path.exists())
}

#[cfg(not(windows))]
fn desktop_file() -> Result<PathBuf> {
    Ok(crate::config::user_config_base()?.join("autostart").join("clipsync.desktop"))
}

#[cfg(not(windows))]
fn register(program: &Path) -> Result<()> {
    let path = desktop_file()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=ClipSync\nComment=剪贴板同步\nExec=\"{}\" run --background\nNoDisplay=true\n",
        program.display()
    );
    std::fs::write(&path, entry).with_context(|| format!("无法写入 {}", path.display()))
}

#[cfg(not(windows))]
pub fn uninstall() -> Result<()> {
    match std::fs::remove_file(desktop_file()?) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}
