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
pub mod update;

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
    notify_send(&title, &body);
}

fn notify_send(title: &str, body: &str) {
    let _ = autostart::command("notify-send").args(["-a", "ClipSync", "--", title, body]).output();
}

/// 命令行版本的同步：运行期间每天检查一次新版本。
pub fn run(config: &config::Config) -> anyhow::Result<()> {
    let updates = config.updates;
    update::watch(
        move || updates,
        |release| {
            let title = format!("ClipSync 有新版本 {}", release.version);
            notify_send(&title, "在终端运行 clipsync update 即可更新");
        },
    );
    sync::run(config, &Default::default(), &desktop_notify)
}

/// 后台模式：日志写入配置目录，并取代已在运行的实例。
pub fn run_background() -> anyhow::Result<()> {
    let config = config::Config::load()?;
    let _guard = instance::acquire(true)?;
    log::to_file(&config::config_dir()?.join("clipsync.log"))?;
    let result = run(&config);
    if let Err(error) = &result {
        log::log(format!("退出：{error:#}"));
    }
    result
}
