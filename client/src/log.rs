//! 极简日志：默认写到标准错误，后台模式写到配置目录。绝不记录剪贴板内容。

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static FILE: OnceLock<Mutex<File>> = OnceLock::new();

/// 每次启动都会覆盖旧日志。
pub fn to_file(path: &Path) -> std::io::Result<()> {
    let _ = FILE.set(Mutex::new(File::create(path)?));
    Ok(())
}

pub fn log(message: impl AsRef<str>) {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) % 86_400;
    let line = format!(
        "{:02}:{:02}:{:02}Z {}",
        secs / 3600,
        secs / 60 % 60,
        secs % 60,
        message.as_ref()
    );
    match FILE.get() {
        Some(file) => {
            if let Ok(mut file) = file.lock() {
                let _ = writeln!(file, "{line}");
            }
        }
        None => {
            let _ = writeln!(std::io::stderr(), "{line}");
        }
    }
}
