use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Cursor;
use std::time::Duration;

use anyhow::{anyhow, Context};
use arboard::{Clipboard, Error, ImageData};
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageReader, Limits};

/// 收到的图片每边最多这么多像素，解码时最多占用这么多内存；8K 的截图远小于此。
/// 没有上限的话，一个很小的文件可以声称自己是一张极大的图片，把内存占满。
const MAX_IMAGE_SIDE: u32 = 16_384;
const MAX_IMAGE_MEMORY: u64 = 256 * 1024 * 1024;

pub enum Read {
    /// 自上次读取后没有变化。
    Unchanged,
    /// 为空、类型不支持，或被来源程序标记为不可记录。
    Nothing,
    Text(String),
    Image(Image),
}

/// 剪贴板中的图片，逐行排列的 RGBA 像素。
#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) pixels: Vec<u8>,
}

impl Image {
    pub fn encode(&self) -> anyhow::Result<Vec<u8>> {
        let mut png = Vec::new();
        PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Adaptive)
            .write_image(
                &self.pixels,
                self.width as u32,
                self.height as u32,
                ExtendedColorType::Rgba8,
            )
            .context("无法编码图片")?;
        Ok(png)
    }

    /// 手机可能发来 JPEG，其中的旋转信息需要应用到像素上。
    pub fn decode(data: &[u8]) -> anyhow::Result<Self> {
        let mut reader = ImageReader::new(Cursor::new(data)).with_guessed_format()?;
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_IMAGE_SIDE);
        limits.max_image_height = Some(MAX_IMAGE_SIDE);
        limits.max_alloc = Some(MAX_IMAGE_MEMORY);
        reader.limits(limits);
        let mut decoder = reader.into_decoder()?;
        let orientation = decoder.orientation()?;
        let mut image = DynamicImage::from_decoder(decoder)?;
        image.apply_orientation(orientation);
        let image = image.into_rgba8();
        Ok(Self {
            width: image.width() as usize,
            height: image.height() as usize,
            pixels: image.into_raw(),
        })
    }

    /// 用来判断两张图片是否相同。
    pub fn fingerprint(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        (self.width, self.height, &self.pixels).hash(&mut hasher);
        hasher.finish()
    }
}

pub struct SystemClipboard {
    inner: Clipboard,
    #[cfg(windows)]
    sequence: Option<u32>,
    #[cfg(not(windows))]
    changes: x11::Changes,
}

impl SystemClipboard {
    pub fn new() -> Result<Self, Error> {
        Ok(Self {
            inner: Clipboard::new()?,
            #[cfg(windows)]
            sequence: None,
            #[cfg(not(windows))]
            changes: x11::Changes::new(),
        })
    }

    /// 没有文本时才尝试读取图片；`images` 为假时不读取图片。
    #[cfg(windows)]
    pub fn read(&mut self, images: bool) -> Result<Read, Error> {
        let sequence = win32::sequence_number();
        if self.sequence == Some(sequence) {
            return Ok(Read::Unchanged);
        }
        let read = if win32::is_private() {
            Read::Nothing
        } else {
            match self.read_text()? {
                Read::Nothing if images => self.read_image()?,
                read => read,
            }
        };
        // 只有成功读取才记录，剪贴板被占用时下次会重试。
        self.sequence = Some(sequence);
        Ok(read)
    }

    #[cfg(not(windows))]
    pub fn read(&mut self, images: bool) -> Result<Read, Error> {
        use x11::Offer;
        let read = match self.changes.check() {
            Offer::Unchanged => Ok(Read::Unchanged),
            Offer::Text => self.read_text(),
            Offer::Image if images => self.read_image(),
            Offer::Image | Offer::Nothing => Ok(Read::Nothing),
            Offer::Unknown { try_image } => match self.read_text() {
                Ok(Read::Nothing) if images && try_image => self.read_image(),
                read => read,
            },
        };
        if read.is_err() {
            self.changes.retry();
        }
        read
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

    #[cfg(not(windows))]
    pub fn write_private(&mut self, text: &str) -> Result<(), Error> {
        use arboard::SetExtLinux;
        self.inner.set().exclude_from_history().text(text)
    }

    fn read_text(&mut self) -> Result<Read, Error> {
        match self.inner.get_text() {
            Ok(text) if text.is_empty() => Ok(Read::Nothing),
            // Linux 上无法识别“不要记录”的标记，至少不发送含有密钥的配对链接。
            Ok(text) if text.starts_with("clipsync://pair?") => Ok(Read::Nothing),
            Ok(text) => Ok(Read::Text(text)),
            Err(Error::ContentNotAvailable | Error::ConversionFailure) => Ok(Read::Nothing),
            Err(error) => Err(error),
        }
    }

    fn read_image(&mut self) -> Result<Read, Error> {
        match self.inner.get_image() {
            Ok(image) => Ok(Read::Image(Image {
                width: image.width,
                height: image.height,
                pixels: image.bytes.into_owned(),
            })),
            Err(Error::ContentNotAvailable | Error::ConversionFailure) => Ok(Read::Nothing),
            Err(error) => Err(error),
        }
    }

    pub fn write(&mut self, text: &str) -> Result<(), Error> {
        self.retry(|clipboard| clipboard.set_text(text))
    }

    /// 写入图片，返回剪贴板中实际内容的指纹：系统转换格式时可能改变个别像素。
    pub fn write_image(&mut self, image: &Image) -> anyhow::Result<u64> {
        self.retry(|clipboard| {
            clipboard.set_image(ImageData {
                width: image.width,
                height: image.height,
                bytes: (&image.pixels[..]).into(),
            })
        })
        .map_err(|error| anyhow!(error))?;
        Ok(match self.read_image() {
            Ok(Read::Image(stored)) => stored.fingerprint(),
            _ => image.fingerprint(),
        })
    }

    /// Windows 上剪贴板可能正被其他程序占用，短暂重试。
    fn retry(&mut self, write: impl Fn(&mut Clipboard) -> Result<(), Error>) -> Result<(), Error> {
        for _ in 0..5 {
            match write(&mut self.inner) {
                Err(Error::ClipboardOccupied) => std::thread::sleep(Duration::from_millis(50)),
                result => return result,
            }
        }
        write(&mut self.inner)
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

#[cfg(not(windows))]
mod x11 {
    use std::error::Error;
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    use wl_clipboard_rs::paste::{get_mime_types, ClipboardType, Seat};
    use wl_clipboard_rs::utils::is_primary_selection_supported;
    use x11rb::connection::Connection;
    use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
    use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, Window, WindowClass};
    use x11rb::protocol::Event;
    use x11rb::rust_connection::RustConnection;
    use x11rb::{CURRENT_TIME, NONE};

    type Result<T> = std::result::Result<T, Box<dyn Error>>;

    /// Wayland 上无法得知剪贴板何时变化；读取图片的开销较大，所以隔一段时间才检查一次。
    const IMAGE_POLL: Duration = Duration::from_secs(2);
    const ANSWER_TIMEOUT: Duration = Duration::from_secs(1);
    const TEXT_TYPES: [&str; 5] = ["UTF8_STRING", "text/plain;charset=utf-8", "STRING", "TEXT", "text/plain"];
    /// 密码管理器（如 KeePassXC）随密码一起提供这个类型，表示“不要记录本次内容”。源自 KDE。
    pub const SECRET_TYPE: &str = "x-kde-passwordManagerHint";

    /// 剪贴板中有什么。
    pub enum Offer {
        Unchanged,
        Nothing,
        Text,
        Image,
        /// 无法得知，需要直接尝试读取。
        Unknown { try_image: bool },
    }

    pub enum Changes {
        Watch(Watch),
        Poll { last_image: Option<Instant>, secrets: Secrets },
    }

    /// 轮询时怎样得知内容是否来自密码管理器。
    pub enum Secrets {
        /// 桌面提供 data-control 协议（KDE、Sway 等），arboard 用它读写。
        Wayland,
        /// 否则 arboard 经由 X11 读写，在 GNOME 的 Wayland 会话中就是 XWayland。
        X11(Watch),
        Unknown,
    }

    impl Secrets {
        fn found(&mut self) -> bool {
            match self {
                Self::Wayland => get_mime_types(ClipboardType::Regular, Seat::Unspecified)
                    .is_ok_and(|types| types.contains(SECRET_TYPE)),
                Self::X11(watch) => watch.is_secret().unwrap_or_else(|_| {
                    // 与 X 服务器的连接已断开。
                    *self = Self::Unknown;
                    false
                }),
                Self::Unknown => false,
            }
        }
    }

    impl Changes {
        pub fn new() -> Self {
            if std::env::var_os("WAYLAND_DISPLAY").is_none() {
                return match Watch::new() {
                    Ok(watch) => Self::Watch(watch),
                    Err(_) => Self::Poll { last_image: None, secrets: Secrets::Unknown },
                };
            }
            // arboard 也是这样决定用哪种方式读写的。
            let secrets = if is_primary_selection_supported().is_ok() {
                Secrets::Wayland
            } else {
                Watch::new().map_or(Secrets::Unknown, Secrets::X11)
            };
            Self::Poll { last_image: None, secrets }
        }

        /// 与 GNOME 的 Wayland 会话相同：轮询，并经由 X11 查看内容的类型。
        #[cfg(test)]
        pub fn poll_x11() -> Self {
            Self::Poll { last_image: None, secrets: Secrets::X11(Watch::new().unwrap()) }
        }

        #[cfg(test)]
        pub fn describe(&self) -> &'static str {
            match self {
                Self::Watch(_) => "watch",
                Self::Poll { secrets: Secrets::Wayland, .. } => "poll, wayland",
                Self::Poll { secrets: Secrets::X11(_), .. } => "poll, x11",
                Self::Poll { secrets: Secrets::Unknown, .. } => "poll",
            }
        }

        pub fn check(&mut self) -> Offer {
            match self {
                Self::Watch(watch) => watch.check().unwrap_or_else(|_| {
                    // 与 X 服务器的连接已断开。
                    *self = Self::Poll { last_image: None, secrets: Secrets::Unknown };
                    Offer::Unknown { try_image: true }
                }),
                Self::Poll { last_image, secrets } => {
                    if secrets.found() {
                        return Offer::Nothing;
                    }
                    let try_image = last_image.is_none_or(|last| last.elapsed() >= IMAGE_POLL);
                    if try_image {
                        *last_image = Some(Instant::now());
                    }
                    Offer::Unknown { try_image }
                }
            }
        }

        /// 读取失败后调用，下次检查时重新读取。
        pub fn retry(&mut self) {
            if let Self::Watch(watch) = self {
                watch.changed = true;
            }
        }
    }

    /// 由 X 服务器通知剪贴板的变化，并先询问有哪些类型再读取：
    /// xclip 等程序不管对方要什么类型都会给出图片，直接索取文本会出错。
    pub struct Watch {
        connection: RustConnection,
        window: Window,
        clipboard: Atom,
        targets: Atom,
        property: Atom,
        png: Atom,
        secret: Atom,
        text: Vec<Atom>,
        changed: bool,
    }

    impl Watch {
        fn new() -> Result<Self> {
            let (connection, screen) = x11rb::connect(None)?;
            let screen = &connection.setup().roots[screen];
            let (root, visual) = (screen.root, screen.root_visual);
            let window = connection.generate_id()?;
            let class = WindowClass::INPUT_OUTPUT;
            let options = CreateWindowAux::new();
            connection.create_window(0, window, root, 0, 0, 1, 1, 0, class, visual, &options)?;

            let atom = |name: &str| -> Result<Atom> {
                Ok(connection.intern_atom(false, name.as_bytes())?.reply()?.atom)
            };
            let clipboard = atom("CLIPBOARD")?;
            let targets = atom("TARGETS")?;
            let property = atom("CLIPSYNC_TARGETS")?;
            let png = atom("image/png")?;
            let secret = atom(SECRET_TYPE)?;
            let text = TEXT_TYPES.iter().map(|name| atom(name)).collect::<Result<Vec<_>>>()?;

            connection.xfixes_query_version(5, 0)?.reply()?;
            let mask = SelectionEventMask::SET_SELECTION_OWNER;
            connection.xfixes_select_selection_input(window, clipboard, mask)?.check()?;
            Ok(Self { connection, window, clipboard, targets, property, png, secret, text, changed: true })
        }

        fn check(&mut self) -> Result<Offer> {
            while let Some(event) = self.connection.poll_for_event()? {
                self.changed |= matches!(event, Event::XfixesSelectionNotify(_));
            }
            if !std::mem::take(&mut self.changed) {
                return Ok(Offer::Unchanged);
            }
            let Some(types) = self.types()? else {
                // 对方没有回答，按文本试一次。
                return Ok(Offer::Text);
            };
            Ok(if types.contains(&self.secret) {
                Offer::Nothing
            } else if self.text.iter().any(|text| types.contains(text)) {
                Offer::Text
            } else if types.contains(&self.png) {
                Offer::Image
            } else {
                Offer::Nothing
            })
        }

        /// 轮询时使用：当前的内容是否带有密码管理器的标记。
        fn is_secret(&mut self) -> Result<bool> {
            // 上次询问超时后才到的回答不能算作这一次的。
            while self.connection.poll_for_event()?.is_some() {}
            Ok(self.types()?.is_some_and(|types| types.contains(&self.secret)))
        }

        /// 询问剪贴板的所有者能提供哪些类型；超时返回 None。
        fn types(&mut self) -> Result<Option<Vec<Atom>>> {
            let (window, property) = (self.window, self.property);
            self.connection
                .convert_selection(window, self.clipboard, self.targets, property, CURRENT_TIME)?;
            self.connection.flush()?;
            let deadline = Instant::now() + ANSWER_TIMEOUT;
            while Instant::now() < deadline {
                match self.connection.poll_for_event()? {
                    Some(Event::SelectionNotify(event)) if event.property == NONE => {
                        return Ok(Some(Vec::new()));
                    }
                    Some(Event::SelectionNotify(_)) => {
                        let reply = self
                            .connection
                            .get_property(true, window, property, AtomEnum::ANY, 0, 1024)?
                            .reply()?;
                        return Ok(Some(reply.value32().into_iter().flatten().collect()));
                    }
                    Some(Event::XfixesSelectionNotify(_)) => self.changed = true,
                    Some(_) => {}
                    None => sleep(Duration::from_millis(2)),
                }
            }
            Ok(None)
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// 改写系统剪贴板的测试不能同时运行。
    pub(crate) static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 像其他程序那样，以自己的窗口占用剪贴板，释放时归还。
    #[cfg(windows)]
    pub(crate) struct Holder {
        release: Option<std::sync::mpsc::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    #[cfg(windows)]
    impl Holder {
        /// `copied` 是占用期间放入剪贴板的文本。
        pub(crate) fn new(copied: Option<&str>) -> Self {
            use std::ffi::c_void;
            #[link(name = "user32")]
            extern "system" {
                fn CreateWindowExW(
                    extended_style: u32,
                    class: *const u16,
                    name: *const u16,
                    style: u32,
                    x: i32,
                    y: i32,
                    width: i32,
                    height: i32,
                    parent: *mut c_void,
                    menu: *mut c_void,
                    instance: *mut c_void,
                    parameter: *mut c_void,
                ) -> *mut c_void;
                fn DestroyWindow(window: *mut c_void) -> i32;
                fn OpenClipboard(window: *mut c_void) -> i32;
                fn EmptyClipboard() -> i32;
                fn SetClipboardData(format: u32, data: *mut c_void) -> *mut c_void;
                fn CloseClipboard() -> i32;
            }
            #[link(name = "kernel32")]
            extern "system" {
                fn GlobalAlloc(flags: u32, size: usize) -> *mut c_void;
                fn GlobalLock(memory: *mut c_void) -> *mut c_void;
                fn GlobalUnlock(memory: *mut c_void) -> i32;
            }
            const GMEM_MOVEABLE: u32 = 2;
            const CF_UNICODETEXT: u32 = 13;

            let copied: Option<Vec<u16>> = copied.map(|text| text.encode_utf16().chain([0]).collect());
            let (ready, is_ready) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                // SAFETY: 打开成功后才使用剪贴板；内存按文本长度分配，放入后归系统所有。
                unsafe {
                    let (class, null) = ("STATIC\0".encode_utf16().collect::<Vec<_>>(), std::ptr::null_mut());
                    let window =
                        CreateWindowExW(0, class.as_ptr(), std::ptr::null(), 0, 0, 0, 0, 0, null, null, null, null);
                    assert!(!window.is_null());
                    while OpenClipboard(window) == 0 {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    if let Some(text) = copied {
                        assert_ne!(EmptyClipboard(), 0);
                        let memory = GlobalAlloc(GMEM_MOVEABLE, text.len() * 2);
                        let target = GlobalLock(memory);
                        assert!(!target.is_null());
                        std::ptr::copy_nonoverlapping(text.as_ptr(), target.cast(), text.len());
                        GlobalUnlock(memory);
                        assert!(!SetClipboardData(CF_UNICODETEXT, memory).is_null());
                    }
                    ready.send(()).unwrap();
                    let _ = released.recv();
                    CloseClipboard();
                    DestroyWindow(window);
                }
            });
            is_ready.recv().unwrap();
            Self { release: Some(release), thread: Some(thread) }
        }
    }

    #[cfg(windows)]
    impl Drop for Holder {
        fn drop(&mut self) {
            drop(self.release.take());
            let _ = self.thread.take().map(std::thread::JoinHandle::join);
        }
    }

    #[test]
    fn images_round_trip_through_png() {
        let pixels = (0..4 * 3 * 2).map(|i| i * 10).collect();
        let image = Image { width: 3, height: 2, pixels };
        let decoded = Image::decode(&image.encode().unwrap()).unwrap();
        assert_eq!(decoded, image);
        assert_eq!(decoded.fingerprint(), image.fingerprint());
        assert!(Image::decode(b"not an image").is_err());
        // 超过上限的图片不解码。
        let wide = Image { width: 20_000, height: 1, pixels: vec![0; 80_000] };
        assert!(Image::decode(&wide.encode().unwrap()).is_err());
    }

    /// 会改写系统剪贴板，所以只在 CI 中执行。
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn exchanges_images_with_other_programs() {
        let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let powershell = |script: &str| {
            let script = format!(
                "$ErrorActionPreference = 'Stop'
                Add-Type -AssemblyName System.Windows.Forms, System.Drawing; {script}"
            );
            let output = std::process::Command::new("powershell")
                .args(["-NoProfile", "-STA", "-Command", &script])
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        let mut clipboard = SystemClipboard::new().unwrap();

        // 与截图相同：另一个程序放入一张没有透明度的位图。
        powershell(
            "$b = New-Object Drawing.Bitmap 5, 3, ([Drawing.Imaging.PixelFormat]::Format24bppRgb)
            $b.SetPixel(1, 0, [Drawing.Color]::FromArgb(10, 20, 30))
            [Windows.Forms.Clipboard]::SetImage($b)",
        );
        let Ok(Read::Image(shot)) = clipboard.read(true) else { panic!("没有读到图片") };
        assert_eq!((shot.width, shot.height), (5, 3));
        assert_eq!(shot.pixels[..8], [0, 0, 0, 255, 10, 20, 30, 255]);
        assert!(matches!(clipboard.read(true), Ok(Read::Unchanged)));

        let mut image = shot.clone();
        image.pixels[4..8].copy_from_slice(&[200, 100, 50, 255]);
        let fingerprint = clipboard.write_image(&image).unwrap();
        let Ok(Read::Image(stored)) = clipboard.read(true) else { panic!("没有读到写入的图片") };
        assert_eq!(stored.fingerprint(), fingerprint);
        let pasted = powershell(
            "$b = [Windows.Forms.Clipboard]::GetImage(); $c = $b.GetPixel(1, 0)
            \"$($b.Width)x$($b.Height) $($c.R),$($c.G),$($c.B)\"",
        );
        assert_eq!(pasted, "5x3 200,100,50");

        clipboard.write("文本").unwrap();
        assert!(matches!(clipboard.read(true), Ok(Read::Text(text)) if text == "文本"));
    }

    /// 像密码管理器那样在 X11 上提供文本；`secret` 为真时带上“不要记录”的标记。
    #[cfg(not(windows))]
    struct Owner {
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    #[cfg(not(windows))]
    impl Owner {
        fn new(text: &'static str, secret: bool) -> Self {
            use std::sync::atomic::Ordering;
            use x11rb::connection::Connection;
            use x11rb::protocol::xproto::{
                AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, SelectionNotifyEvent,
                WindowClass, SELECTION_NOTIFY_EVENT,
            };
            use x11rb::protocol::Event;
            use x11rb::wrapper::ConnectionExt as _;

            let (connection, screen) = x11rb::connect(None).unwrap();
            let screen = &connection.setup().roots[screen];
            let (root, visual) = (screen.root, screen.root_visual);
            let window = connection.generate_id().unwrap();
            let (class, options) = (WindowClass::INPUT_OUTPUT, CreateWindowAux::new());
            connection.create_window(0, window, root, 0, 0, 1, 1, 0, class, visual, &options).unwrap();
            let atom = |name: &str| connection.intern_atom(false, name.as_bytes()).unwrap().reply().unwrap().atom;
            let (clipboard, targets, utf8) = (atom("CLIPBOARD"), atom("TARGETS"), atom("UTF8_STRING"));
            let hint = atom(x11::SECRET_TYPE);
            connection.set_selection_owner(window, clipboard, x11rb::CURRENT_TIME).unwrap();
            assert_eq!(connection.get_selection_owner(clipboard).unwrap().reply().unwrap().owner, window);

            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stopped = stop.clone();
            let thread = std::thread::spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    let Some(event) = connection.poll_for_event().unwrap() else {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    };
                    let Event::SelectionRequest(request) = event else { continue };
                    let (to, mut property) = (request.requestor, request.property);
                    let replace = PropMode::REPLACE;
                    if request.target == targets {
                        let mut offered = vec![targets, utf8];
                        offered.extend(secret.then_some(hint));
                        connection.change_property32(replace, to, property, AtomEnum::ATOM, &offered).unwrap();
                    } else if request.target == utf8 {
                        connection.change_property8(replace, to, property, utf8, text.as_bytes()).unwrap();
                    } else if secret && request.target == hint {
                        connection.change_property8(replace, to, property, hint, b"secret").unwrap();
                    } else {
                        property = x11rb::NONE;
                    }
                    let answer = SelectionNotifyEvent {
                        response_type: SELECTION_NOTIFY_EVENT,
                        sequence: 0,
                        time: request.time,
                        requestor: to,
                        selection: request.selection,
                        target: request.target,
                        property,
                    };
                    connection.send_event(false, to, EventMask::NO_EVENT, answer).unwrap();
                    connection.flush().unwrap();
                }
            });
            Self { stop, thread: Some(thread) }
        }
    }

    #[cfg(not(windows))]
    impl Drop for Owner {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[cfg(not(windows))]
    fn assert_reads(clipboard: &mut SystemClipboard, text: &str, secret: bool) {
        let how = clipboard.changes.describe();
        match clipboard.read(false) {
            Ok(Read::Text(read)) if !secret => assert_eq!(read, text, "{how}"),
            Ok(Read::Nothing) if secret => {}
            Ok(Read::Text(_)) => panic!("{how}: 读到了带有标记的内容"),
            Ok(Read::Nothing) => panic!("{how}: 没有读到内容"),
            Ok(_) => panic!("{how}: 不是文本"),
            Err(error) => panic!("{how}: {error}"),
        }
    }

    /// 须在 X 服务器上运行，例如 xvfb-run。
    #[cfg(not(windows))]
    #[test]
    #[ignore]
    fn secrets_are_not_read_on_x11() {
        let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
        for secret in [false, true, false] {
            let _owner = Owner::new("hunter2", secret);
            let mut watching = SystemClipboard::new().unwrap();
            assert_eq!(watching.changes.describe(), "watch");
            let changes = x11::Changes::poll_x11();
            let mut polling = SystemClipboard { inner: Clipboard::new().unwrap(), changes };
            for _ in 0..3 {
                assert_reads(&mut polling, "hunter2", secret);
            }
            assert_reads(&mut watching, "hunter2", secret);
            assert!(matches!(watching.read(false), Ok(Read::Unchanged)));
        }
    }

    /// 须在提供 data-control 协议的 Wayland 桌面上运行，例如无显示器的 Sway。
    #[cfg(not(windows))]
    #[test]
    #[ignore]
    fn secrets_are_not_read_on_wayland() {
        use wl_clipboard_rs::copy::{MimeSource, MimeType, Options, Source};

        let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
        for secret in [false, true, false] {
            let source = |data: &[u8], mime_type| MimeSource { source: Source::Bytes(data.into()), mime_type };
            let mut sources = vec![source(b"hunter2", MimeType::Text)];
            if secret {
                sources.push(source(b"secret", MimeType::Specific(x11::SECRET_TYPE.into())));
            }
            Options::new().copy_multi(sources).unwrap();
            std::thread::sleep(Duration::from_millis(300));

            let mut clipboard = SystemClipboard::new().unwrap();
            assert_eq!(clipboard.changes.describe(), "poll, wayland");
            for _ in 0..3 {
                assert_reads(&mut clipboard, "hunter2", secret);
            }
        }
    }
}
