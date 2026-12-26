//! 保证同一用户只有一个客户端在运行。

use std::fs::{self, File, TryLockError};
use std::time::Duration;

use anyhow::{bail, Result};

use crate::autostart::command;
use crate::config::{config_dir, create_config_dir};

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
    let dir = create_config_dir()?;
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

/// 该进程运行的程序是不是本程序（clipsync 或 clipsync-gui）。只用于 Linux。
fn is_clipsync(pid: &str) -> bool {
    fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|program| {
        program.file_name().is_some_and(|name| name.to_string_lossy().starts_with("clipsync"))
    })
}

/// 只在锁被占用时调用，此时 PID 文件属于仍在运行的实例。但它可能恰好在这时退出，
/// 进程号随即被别的程序占用，所以结束之前还要确认那确实是本程序。
fn kill_running() -> Result<()> {
    let pid: u32 = fs::read_to_string(config_dir()?.join("clipsync.pid"))?.trim().parse()?;
    let pid = pid.to_string();
    let output = if cfg!(windows) {
        // 加上这个条件后，进程不是本程序时 taskkill 什么也不做。
        command("taskkill").args(["/F", "/PID", &pid, "/FI", "IMAGENAME eq clipsync*"]).output()?
    } else {
        if !is_clipsync(&pid) {
            bail!("进程 {pid} 不是 clipsync");
        }
        command("kill").arg(&pid).output()?
    };
    if !output.status.success() {
        bail!("无法结束进程 {pid}");
    }
    Ok(())
}
