//! 保证同一用户只有一个客户端在运行。

use std::fs::{self, File, TryLockError};
use std::time::Duration;

use anyhow::{bail, Result};

use crate::autostart::command;
use crate::config::config_dir;

/// 持有期间独占；进程退出（包括崩溃）时由系统自动释放。
pub struct Guard {
    _lock: File,
}

/// `replace` 为真时会结束已在运行的实例，用于自动启动和升级。
pub fn acquire(replace: bool) -> Result<Guard> {
    if let Some(guard) = try_acquire()? {
        return Ok(guard);
    }
    if replace {
        if let Some(guard) = end_running()? {
            return Ok(guard);
        }
    }
    bail!("clipsync 已在运行；可先执行 clipsync stop")
}

pub fn is_running() -> Result<bool> {
    Ok(try_acquire()?.is_none())
}

/// 返回是否有实例被结束。
pub fn stop() -> Result<bool> {
    if try_acquire()?.is_some() {
        return Ok(false);
    }
    end_running()?;
    Ok(true)
}

/// 结束正在运行的实例，并取得它释放的锁。
fn end_running() -> Result<Option<Guard>> {
    // 图形界面可以自行退出，这样托盘图标会立即消失。
    #[cfg(windows)]
    if crate::signal::raise(crate::signal::QUIT) {
        if let Some(guard) = wait_for_lock()? {
            return Ok(Some(guard));
        }
    }
    kill_running()?;
    wait_for_lock()
}

fn wait_for_lock() -> Result<Option<Guard>> {
    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(100));
        if let Some(guard) = try_acquire()? {
            return Ok(Some(guard));
        }
    }
    Ok(None)
}

pub fn try_acquire() -> Result<Option<Guard>> {
    let dir = config_dir()?;
    fs::create_dir_all(&dir)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("clipsync.lock"))?;
    match lock.try_lock() {
        Ok(()) => {
            fs::write(dir.join("clipsync.pid"), std::process::id().to_string())?;
            Ok(Some(Guard { _lock: lock }))
        }
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// 只在锁被占用时调用，此时 PID 文件一定属于仍在运行的实例。
fn kill_running() -> Result<()> {
    let pid: u32 = fs::read_to_string(config_dir()?.join("clipsync.pid"))?.trim().parse()?;
    let pid = pid.to_string();
    let output = if cfg!(windows) {
        command("taskkill").args(["/F", "/PID", &pid]).output()?
    } else {
        command("kill").arg(&pid).output()?
    };
    if !output.status.success() {
        bail!("无法结束进程 {pid}");
    }
    Ok(())
}
