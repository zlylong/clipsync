pub mod autostart;
#[cfg(windows)]
mod balloon;
pub mod clipboard;
pub mod config;
#[cfg(windows)]
pub mod explorer;
pub mod files;
#[cfg(windows)]
pub mod gui;
pub mod icon;
pub mod instance;
pub mod log;
pub mod protocol;
#[cfg(windows)]
pub mod signal;
pub mod sync;

/// 收到文件时显示桌面通知。系统没有 notify-send 时忽略；Windows 由图形界面负责。
pub fn desktop_notify(event: sync::Event) {
    if cfg!(windows) {
        return;
    }
    let (title, body) = match event {
        sync::Event::File(files::Event::Received { path, device, .. }) => {
            (format!("收到来自 {device} 的文件"), path.display().to_string())
        }
        sync::Event::File(files::Event::Failed { name, reason, .. }) => {
            (format!("未能接收 {name}"), reason)
        }
        _ => return,
    };
    let _ = autostart::command("notify-send").args(["-a", "ClipSync", "--", &title, &body]).output();
}

/// 后台模式：日志写入配置目录，并取代已在运行的实例。
pub fn run_background() -> anyhow::Result<()> {
    let config = config::Config::load()?;
    let _guard = instance::acquire(true)?;
    log::to_file(&config::config_dir()?.join("clipsync.log"))?;
    let result = sync::run(&config, &Default::default(), &desktop_notify);
    if let Err(error) = &result {
        log::log(format!("退出：{error:#}"));
    }
    result
}
