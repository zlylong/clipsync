//! Linux 桌面的应用菜单入口和图标。deb 安装包自带，免安装版由 `clipsync install` 写入。

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

use crate::clipboard::Image;
use crate::config::user_data_base;
use crate::icon;

/// 桌面用这个名称把窗口与应用菜单入口、图标对应起来。
pub const APP_ID: &str = "clipsync";
const ICON_SIZES: [u32; 5] = [32, 48, 64, 128, 256];

/// 写入 `share` 文件夹，即 /usr/share 或 ~/.local/share。
pub fn write_entries(share: &Path, program: &Path) -> Result<()> {
    let entry = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=ClipSync\n\
         Comment=Sync the clipboard and files between your devices\n\
         Comment[zh_CN]=在你的设备之间同步剪贴板和文件\n\
         Exec=\"{}\"\n\
         Icon={APP_ID}\n\
         Terminal=false\n\
         Categories=Utility;\n\
         Keywords=clipboard;sync;剪贴板;同步;\n\
         StartupWMClass={APP_ID}\n",
        program.display()
    );
    write(&share.join(entry_path()), entry.as_bytes())?;
    for size in ICON_SIZES {
        let pixels = icon::render(icon::CONNECTED, size);
        let image = Image { width: size as usize, height: size as usize, pixels };
        write(&share.join(icon_path(size)), &image.encode()?)?;
    }
    Ok(())
}

/// 为当前用户加入应用菜单。
pub fn install(program: &Path) -> Result<()> {
    if program.starts_with("/usr") {
        return Ok(()); // 安装包已经包含。
    }
    write_entries(&user_data_base()?, program)
}

pub fn uninstall() -> Result<()> {
    let share = user_data_base()?;
    for path in std::iter::once(entry_path()).chain(ICON_SIZES.map(icon_path)) {
        match fs::remove_file(share.join(path)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
    }
    Ok(())
}

fn entry_path() -> String {
    format!("applications/{APP_ID}.desktop")
}

fn icon_path(size: u32) -> String {
    format!("icons/hicolor/{size}x{size}/apps/{APP_ID}.png")
}

fn write(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(path, data).with_context(|| format!("无法写入 {}", path.display()))
}
