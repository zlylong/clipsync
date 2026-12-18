//! 保证同一用户只有一个客户端在运行。

use std::fs::{self, File, TryLockError};
use std::process::Command;
use std::time::Duration;

use anyhow::{bail, Result};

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
        kill_running()?;
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(100));
            if let Some(guard) = try_acquire()? {
                return Ok(guard);
            }
        }
    }
    bail!("clipsync 已在运行；可先执行 clipsync stop")
}

/// 返回是否有实例被结束。
pub fn stop() -> Result<bool> {
    if try_acquire()?.is_some() {
        return Ok(false);
    }
    kill_running()?;
    Ok(true)
}

fn try_acquire() -> Result<Option<Guard>> {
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
        Command::new("taskkill").args(["/F", "/PID", &pid]).output()?
    } else {
        Command::new("kill").arg(&pid).output()?
    };
    if !output.status.success() {
        bail!("无法结束进程 {pid}");
    }
    Ok(())
}
