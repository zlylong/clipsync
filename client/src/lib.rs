pub mod autostart;
pub mod clipboard;
pub mod config;
#[cfg(windows)]
pub mod gui;
pub mod icon;
pub mod instance;
pub mod log;
pub mod protocol;
#[cfg(windows)]
pub mod signal;
pub mod sync;

/// 后台模式：日志写入配置目录，并取代已在运行的实例。
pub fn run_background() -> anyhow::Result<()> {
    let config = config::Config::load()?;
    let _guard = instance::acquire(true)?;
    log::to_file(&config::config_dir()?.join("clipsync.log"))?;
    let result = sync::run(&config, &Default::default(), &|_| {});
    if let Err(error) = &result {
        log::log(format!("退出：{error:#}"));
    }
    result
}
