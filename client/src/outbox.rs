//! 把文件管理器中选中的文件交给正在运行的图形界面发送。

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::config_dir;
use crate::protocol::random_id;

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
