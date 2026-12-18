use std::time::Duration;

use arboard::{Clipboard, Error};

pub enum Read {
    /// 自上次读取后没有变化（仅 Windows 能廉价判断）。
    Unchanged,
    /// 为空、不是文本，或被来源程序标记为不可记录。
    NoText,
    Text(String),
}

pub struct SystemClipboard {
    inner: Clipboard,
    #[cfg(windows)]
    sequence: Option<u32>,
}

impl SystemClipboard {
    pub fn new() -> Result<Self, Error> {
        Ok(Self {
            inner: Clipboard::new()?,
            #[cfg(windows)]
            sequence: None,
        })
    }

    #[cfg(windows)]
    pub fn read(&mut self) -> Result<Read, Error> {
        let sequence = win32::sequence_number();
        if self.sequence == Some(sequence) {
            return Ok(Read::Unchanged);
        }
        let read = if win32::is_private() { Read::NoText } else { self.read_text()? };
        // 只有成功读取才记录，剪贴板被占用时下次会重试。
        self.sequence = Some(sequence);
        Ok(read)
    }

    #[cfg(not(windows))]
    pub fn read(&mut self) -> Result<Read, Error> {
        self.read_text()
    }

    /// 写入不应被剪贴板历史、云剪贴板或其他同步工具记录的内容，例如配对链接。
    #[cfg(windows)]
    pub fn write_private(&mut self, text: &str) -> Result<(), Error> {
        use arboard::SetExtWindows;
        self.inner
            .set()
            .exclude_from_monitoring()
            .exclude_from_cloud()
            .exclude_from_history()
            .text(text)
    }

    fn read_text(&mut self) -> Result<Read, Error> {
        match self.inner.get_text() {
            Ok(text) if text.is_empty() => Ok(Read::NoText),
            Ok(text) => Ok(Read::Text(text)),
            Err(Error::ContentNotAvailable | Error::ConversionFailure) => Ok(Read::NoText),
            Err(error) => Err(error),
        }
    }

    pub fn write(&mut self, text: &str) -> Result<(), Error> {
        // Windows 上剪贴板可能正被其他程序占用，短暂重试。
        for _ in 0..5 {
            match self.inner.set_text(text) {
                Err(Error::ClipboardOccupied) => std::thread::sleep(Duration::from_millis(50)),
                result => return result,
            }
        }
        self.inner.set_text(text)
    }
}

#[cfg(windows)]
mod win32 {
    #[link(name = "user32")]
    extern "system" {
        fn GetClipboardSequenceNumber() -> u32;
        fn RegisterClipboardFormatW(name: *const u16) -> u32;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
    }

    pub fn sequence_number() -> u32 {
        // SAFETY: 无参数，无前置条件。
        unsafe { GetClipboardSequenceNumber() }
    }

    /// 密码管理器用这些格式声明“不要记录本次内容”。
    pub fn is_private() -> bool {
        ["ExcludeClipboardContentFromMonitorProcessing", "Clipboard Viewer Ignore"]
            .iter()
            .any(|name| {
                let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
                // SAFETY: wide 以 NUL 结尾，且在调用期间有效。
                unsafe {
                    let format = RegisterClipboardFormatW(wide.as_ptr());
                    format != 0 && IsClipboardFormatAvailable(format) != 0
                }
            })
    }
}
