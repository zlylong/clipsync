//! 图形界面：托盘图标（Ubuntu 上在顶栏）常驻，设置窗口按需创建，关闭后即释放。
//!
//! 同步在后台线程运行，所有界面操作都在主线程，通过 `UserEvent` 汇总到事件循环。

use std::sync::atomic::{AtomicBool, Ordering};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use qrcode::{Color, QrCode};
use serde::{Deserialize, Serialize};
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
#[cfg(not(windows))]
use tao::platform::unix::WindowExtUnix;
#[cfg(windows)]
use tao::platform::windows::WindowExtWindows;
use tao::window::{Window, WindowBuilder};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use wry::http::Request;
#[cfg(not(windows))]
use wry::WebViewBuilderExtUnix;
#[cfg(windows)]
use wry::WebViewBuilderExtWindows;
use wry::{WebContext, WebView, WebViewBuilder};

use crate::clipboard::SystemClipboard;
use crate::config::{cache_dir, config_dir, config_path, Config};
use crate::icon::{self, Style};
use crate::log::log;
use crate::protocol::{now_ms, Device, MAX_DEVICE_NAME};
use crate::update::{self, Release};
#[cfg(windows)]
use crate::explorer as file_manager;
#[cfg(not(windows))]
use crate::nautilus as file_manager;
use crate::{autostart, files, instance, outbox, signal, sync};

const PAGE: &str = include_str!("../ui/settings.html");
/// 默认为单栏；屏幕放不下时改用较宽的两栏。
const TALL_WINDOW: LogicalSize<f64> = LogicalSize::new(460.0, 880.0);
const WIDE_WINDOW: LogicalSize<f64> = LogicalSize::new(860.0, 600.0);
const SMALLEST_WINDOW: LogicalSize<f64> = LogicalSize::new(340.0, 320.0);
/// 标题栏和任务栏占用的高度。
const SCREEN_MARGIN: f64 = 100.0;
const TRAY_ICON_SIZE: u32 = 32;
const WINDOW_ICON_SIZE: u32 = 64;
/// 更大的文件要传一会儿，开始发送时就给出提示。
const LARGE_FILE: u64 = 10_000_000;
/// 刚启动时还不知道有哪些设备，最多等这么久再决定是否询问发给谁。
const DEVICE_LIST_WAIT: Duration = Duration::from_secs(5);

enum UserEvent {
    Show,
    Quit,
    /// 右键菜单登记了新的待发送文件。
    SendQueued,
    /// 由本机发起的文件发送的进展。
    Upload(files::Event),
    /// 用户选择了新的存放文件夹。
    Folder(PathBuf),
    Menu(MenuEvent),
    Update(UpdateEvent),
    /// 设置页面发来的命令（JSON）。
    Page(String),
    Sync { generation: u64, event: sync::Event },
    /// 同步线程结束；有错误说明它无法继续。
    Stopped { generation: u64, error: Option<String> },
}

enum UpdateEvent {
    /// 发现新版本；`manual` 表示由用户发起检查。
    Available { release: Release, manual: bool },
    /// 用户发起检查，但没有新版本。
    Latest,
    Failed(String),
    /// 已替换程序，启动它即可。
    Installed(PathBuf),
    /// 本程序刚刚更新过。
    Updated,
}

/// 与 settings.html 中 `send()` 的调用对应。
#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase")]
enum Command {
    /// 页面脚本已加载，可以接收状态。
    Ready,
    /// 首次渲染完成，可以显示窗口。
    Shown,
    Create { server: String },
    Pair { link: String },
    Unpair,
    Set { name: String, value: bool },
    Device { value: String },
    Retry,
    Share,
    CopyLink,
    OpenLog,
    OpenFolder,
    ChooseFolder,
    /// 检查新版本；已经发现时开始更新。
    Update,
    /// 把等待选择的文件发给这些设备；为空表示所有设备。
    SendTo { to: Vec<String> },
    /// 不发送等待选择的文件。
    CancelSend,
}

#[derive(Clone, PartialEq)]
enum Status {
    Unpaired,
    Paused,
    Connecting,
    Connected,
    Waiting(String),
    Error(String),
}

impl Status {
    /// 页面使用的状态名。
    fn name(&self) -> &'static str {
        match self {
            Self::Unpaired => "unpaired",
            Self::Paused => "paused",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Waiting(_) => "waiting",
            Self::Error(_) => "error",
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Self::Unpaired => "尚未配对",
            Self::Paused => "已暂停",
            Self::Connecting => "正在连接…",
            Self::Connected => "已连接",
            Self::Waiting(_) => "连接已断开，等待重试",
            Self::Error(_) => "无法同步",
        }
    }

    fn detail(&self) -> Option<&str> {
        match self {
            Self::Waiting(detail) | Self::Error(detail) => Some(detail),
            _ => None,
        }
    }

    fn style(&self) -> Style {
        match self {
            Self::Connected => icon::CONNECTED,
            Self::Unpaired | Self::Connecting => icon::CONNECTING,
            Self::Paused => icon::PAUSED,
            Self::Waiting(_) | Self::Error(_) => icon::PROBLEM,
        }
    }
}

/// 最近一次同步。`device` 为空表示由本机发出。
#[derive(Clone, Serialize)]
struct Activity {
    /// 图片或文件名；为空表示文本。
    item: Option<String>,
    bytes: u64,
    device: Option<String>,
    at: u64,
}

/// 正在进行的文件传输。
#[derive(Clone, Serialize)]
struct Transfer {
    name: String,
    sending: bool,
    percent: u8,
}

/// 传给页面 `render()` 的数据。
#[derive(Serialize)]
struct PageState<'a> {
    state: &'a str,
    detail: Option<&'a str>,
    server: &'a str,
    device: &'a str,
    send: bool,
    receive: bool,
    images: bool,
    updates: bool,
    autostart: bool,
    menu: bool,
    folder: String,
    last: Option<&'a Activity>,
    transfer: Option<&'a Transfer>,
    /// 其他设备；中转不支持时为空。
    devices: &'a [Device],
    /// 等待选择接收设备的文件名。
    outgoing: Vec<String>,
    version: &'a str,
    /// 可以更新到的版本。
    update: Option<&'a str>,
    /// 正在检查或更新。
    updating: bool,
    linux: bool,
}

struct Tray {
    icon: TrayIcon,
    status: MenuItem,
    open: MenuItem,
    pause: CheckMenuItem,
    update: MenuItem,
    quit: MenuItem,
}

/// 字段按声明顺序释放：必须先释放网页，再释放它所在的窗口。
struct SettingsWindow {
    webview: WebView,
    window: Window,
    ready: bool,
}

struct App {
    proxy: EventLoopProxy<UserEvent>,
    config: Option<Config>,
    autostart: bool,
    menu: bool,
    status: Status,
    last: Option<Activity>,
    transfer: Option<Transfer>,
    /// 文件、接收设备（为空表示所有设备）。
    uploads: Sender<(Config, PathBuf, Vec<String>)>,
    devices: Vec<Device>,
    /// 本次同步已收到过设备列表。
    devices_listed: bool,
    /// 从右键菜单发来、还在等设备列表的文件，以及开始等待的时间。
    queued: Vec<PathBuf>,
    queued_since: Option<Instant>,
    /// 正在询问发给哪台设备的文件。
    outgoing: Vec<PathBuf>,
    update: Option<Release>,
    updating: bool,
    /// 是否自动检查新版本，供后台线程读取。
    check_updates: Arc<AtomicBool>,
    /// 当前同步线程的停止标志。
    stop: Option<Arc<AtomicBool>>,
    /// 每次重启同步都会递增，用来忽略旧线程迟到的事件。
    generation: u64,
    tray: Option<Tray>,
    settings: Option<SettingsWindow>,
    context: WebContext,
    /// 复制过配对链接后保留：Linux 的剪贴板内容由复制它的程序提供。
    clipboard: Option<SystemClipboard>,
}

/// 连接桌面环境，须在其他界面操作之前调用。没有桌面时返回错误。
#[cfg(not(windows))]
pub fn prepare() -> Result<()> {
    use crate::desktop::APP_ID;
    // 这种渲染方式在部分显卡驱动上会显示空白窗口，简单的页面也用不到它。
    const RENDERER: &str = "WEBKIT_DISABLE_DMABUF_RENDERER";
    if std::env::var_os(RENDERER).is_none() {
        std::env::set_var(RENDERER, "1");
    }
    gtk::glib::set_prgname(Some(APP_ID));
    gtk::init().context("无法连接桌面")?;
    gtk::Window::set_default_icon_name(APP_ID);
    Ok(())
}

/// 启动图形界面。`tray_only` 为真时只显示托盘图标，用于登录时自动启动。
pub fn run(tray_only: bool) -> Result<()> {
    if !tray_only && signal::raise(signal::SHOW) {
        return Ok(()); // 已在运行，由它显示窗口。
    }
    run_with(instance::acquire(true)?, tray_only)
}

/// 由文件右键菜单调用：交给正在运行的程序发送；没有运行时由本进程启动并发送。
pub fn send(path: &Path) -> Result<()> {
    let entry = outbox::enqueue(path)?;
    // 多选时会同时启动多个进程，只有一个能成为主程序，其余的等它就绪。
    for _ in 0..50 {
        if signal::raise(signal::SEND) {
            return Ok(());
        }
        if let Some(guard) = instance::try_acquire()? {
            return run_with(guard, true);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = std::fs::remove_file(entry);
    bail!("clipsync 正以命令行方式运行，请改用 clipsync send")
}

fn run_with(guard: instance::Guard, tray_only: bool) -> Result<()> {
    crate::log::to_file(&config_dir()?.join("clipsync.log"))?;

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    forward_signal(signal::SHOW, &proxy, || UserEvent::Show);
    forward_signal(signal::QUIT, &proxy, || UserEvent::Quit);
    forward_signal(signal::SEND, &proxy, || UserEvent::SendQueued);
    forward_tray_events(&proxy);

    let config = load_config();
    let check_updates = Arc::new(AtomicBool::new(config.as_ref().is_none_or(|c| c.updates)));
    start_update_checks(&proxy, &check_updates);

    let mut app = App {
        config,
        update: None,
        updating: false,
        check_updates,
        autostart: autostart::is_enabled(),
        menu: file_manager::is_menu_enabled(),
        transfer: None,
        uploads: start_uploader(&proxy),
        devices: Vec::new(),
        devices_listed: false,
        queued: Vec::new(),
        queued_since: None,
        outgoing: Vec::new(),
        status: Status::Unpaired,
        last: None,
        stop: None,
        generation: 0,
        tray: None,
        settings: None,
        context: WebContext::new(Some(cache_dir()?)),
        clipboard: None,
        proxy,
    };

    event_loop.run(move |event, target, control_flow| {
        let _ = &guard; // 移入闭包，使锁一直保持到进程退出。
        *control_flow = ControlFlow::Wait;
        match event {
            Event::NewEvents(StartCause::Init) => {
                match Tray::new() {
                    Ok(tray) => app.tray = Some(tray),
                    Err(error) => log(format!("无法创建托盘图标：{error:#}")),
                }
                app.restart_sync();
                app.send_queued(target);
                // 没有托盘图标就没有其他入口，此时也要显示窗口。
                if !tray_only || app.tray.is_none() {
                    app.show(target);
                }
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => app.close_settings(),
            Event::UserEvent(UserEvent::Quit) => app.quit(control_flow),
            Event::UserEvent(UserEvent::Show) => app.show(target),
            Event::UserEvent(UserEvent::SendQueued) => app.send_queued(target),
            Event::UserEvent(UserEvent::Upload(event)) => app.file_event(event),
            Event::UserEvent(UserEvent::Folder(folder)) => {
                let result = app.change(|config| config.folder = Some(folder));
                app.report(result);
            }
            Event::UserEvent(UserEvent::Menu(event)) => app.menu(&event, target, control_flow),
            Event::UserEvent(UserEvent::Update(event)) => app.update_event(event),
            Event::UserEvent(UserEvent::Page(message)) => app.page(&message),
            Event::UserEvent(UserEvent::Sync { generation, event }) => {
                if generation == app.generation {
                    app.sync_event(event, target);
                }
            }
            Event::UserEvent(UserEvent::Stopped { generation, error }) => {
                if let (true, Some(error)) = (generation == app.generation, error) {
                    log(format!("同步停止：{error}"));
                    app.status = Status::Error(error);
                    app.refresh();
                }
            }
            _ => {}
        }
    })
}

fn load_config() -> Option<Config> {
    if !config_path().is_ok_and(|path| path.exists()) {
        return None;
    }
    Config::load().map_err(|error| log(format!("{error:#}"))).ok()
}

fn forward_signal(
    name: &str,
    proxy: &EventLoopProxy<UserEvent>,
    event: impl Fn() -> UserEvent + Send + 'static,
) {
    let proxy = proxy.clone();
    signal::listen(name, move || {
        let _ = proxy.send_event(event());
    });
}

/// 依次发送文件的后台线程；不依赖同步连接，暂停时也能发送。
fn start_uploader(proxy: &EventLoopProxy<UserEvent>) -> Sender<(Config, PathBuf, Vec<String>)> {
    let proxy = proxy.clone();
    let (sender, jobs) = mpsc::channel::<(Config, PathBuf, Vec<String>)>();
    std::thread::spawn(move || {
        for (config, path, to) in jobs {
            let name = files::file_name(&path);
            let notify = |event| {
                let _ = proxy.send_event(UserEvent::Upload(event));
            };
            let progress = |percent| {
                notify(files::Event::Progress { name: name.clone(), sending: true, percent });
            };
            let result =
                files::Relay::new(&config).and_then(|relay| relay.send_file(&path, &to, &progress));
            notify(match result {
                Ok(bytes) => files::Event::Sent { name, bytes },
                Err(error) => {
                    files::Event::Failed { name, sending: true, reason: format!("{error:#}") }
                }
            });
        }
    });
    sender
}

fn start_update_checks(proxy: &EventLoopProxy<UserEvent>, enabled: &Arc<AtomicBool>) {
    let cleaner = proxy.clone();
    std::thread::spawn(move || {
        if update::clean_up() {
            let _ = cleaner.send_event(UserEvent::Update(UpdateEvent::Updated));
        }
    });
    let proxy = proxy.clone();
    let enabled = enabled.clone();
    update::watch(
        move || enabled.load(Ordering::Relaxed),
        move |release| {
            let event = UpdateEvent::Available { release, manual: false };
            let _ = proxy.send_event(UserEvent::Update(event));
        },
    );
}

fn forward_tray_events(proxy: &EventLoopProxy<UserEvent>) {
    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event| {
        let _ = menu_proxy.send_event(UserEvent::Menu(event));
    })));
    let click_proxy = proxy.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            let _ = click_proxy.send_event(UserEvent::Show);
        }
    }));
}

impl Tray {
    fn new() -> Result<Self> {
        let status = MenuItem::new("ClipSync", false, None);
        let open = MenuItem::new("打开 ClipSync", true, None);
        let pause = CheckMenuItem::new("暂停同步", true, false, None);
        let update = MenuItem::new("检查更新", true, None);
        let quit = MenuItem::new("退出", true, None);
        let menu = Menu::new();
        menu.append_items(&[
            &status,
            &PredefinedMenuItem::separator(),
            &open,
            &pause,
            &update,
            &PredefinedMenuItem::separator(),
            &quit,
        ])?;
        let builder = TrayIconBuilder::new();
        #[cfg(not(windows))]
        let builder = builder.with_id(crate::desktop::APP_ID).with_title("ClipSync");
        let icon = builder
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_icon(tray_icon_image(icon::CONNECTING)?)
            .with_tooltip("ClipSync")
            .build()?;
        Ok(Self { icon, status, open, pause, update, quit })
    }
}

fn tray_icon_image(style: Style) -> Result<tray_icon::Icon> {
    let pixels = icon::render(style, TRAY_ICON_SIZE);
    Ok(tray_icon::Icon::from_rgba(pixels, TRAY_ICON_SIZE, TRAY_ICON_SIZE)?)
}

fn window_icon_image(style: Style) -> Option<tao::window::Icon> {
    let pixels = icon::render(style, WINDOW_ICON_SIZE);
    tao::window::Icon::from_rgba(pixels, WINDOW_ICON_SIZE, WINDOW_ICON_SIZE).ok()
}

impl App {
    // ---- 同步 ----

    /// 停止当前的同步线程，并按最新配置重新开始。
    fn restart_sync(&mut self) {
        self.stop_sync();
        self.devices_listed = false;
        self.status = match &self.config {
            None => Status::Unpaired,
            Some(config) if config.paused => Status::Paused,
            Some(config) => {
                let config = config.clone();
                let stop = Arc::new(AtomicBool::new(false));
                self.stop = Some(stop.clone());
                let generation = self.generation;
                let proxy = self.proxy.clone();
                std::thread::spawn(move || {
                    let notify = |event| {
                        let _ = proxy.send_event(UserEvent::Sync { generation, event });
                    };
                    let result = sync::run(&config, &stop, &notify);
                    let error = result.err().map(|error| format!("{error:#}"));
                    let _ = proxy.send_event(UserEvent::Stopped { generation, error });
                });
                Status::Connecting
            }
        };
        self.refresh();
    }

    fn stop_sync(&mut self) {
        self.generation += 1;
        // 接收会随同步一起中止，之后重新开始。
        if self.transfer.as_ref().is_some_and(|transfer| !transfer.sending) {
            self.transfer = None;
        }
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }

    fn sync_event(&mut self, event: sync::Event, target: &EventLoopWindowTarget<UserEvent>) {
        match event {
            // 重试期间保留断线原因，避免图标来回闪烁。
            sync::Event::Connecting if matches!(self.status, Status::Waiting(_)) => return,
            sync::Event::Connecting => self.status = Status::Connecting,
            sync::Event::Connected => self.status = Status::Connected,
            sync::Event::Waiting { reason } => self.status = Status::Waiting(reason),
            sync::Event::Sent { bytes, image } => {
                self.last = Some(Activity::now(image_label(image), bytes as u64, None));
            }
            sync::Event::Received { bytes, image, device } => {
                self.last = Some(Activity::now(image_label(image), bytes as u64, Some(device)));
            }
            sync::Event::NotSent { reason } => self.balloon("复制的内容没有同步", &reason, true),
            sync::Event::Devices(devices) => {
                self.devices = devices;
                self.devices_listed = true;
                self.offer_files(target);
            }
            sync::Event::File(event) => return self.file_event(event),
        }
        self.refresh();
    }

    // ---- 文件 ----

    fn send_queued(&mut self, target: &EventLoopWindowTarget<UserEvent>) {
        let paths = outbox::take_queued();
        if paths.is_empty() {
            // 等设备列表的时间到了。
            return self.offer_files(target);
        }
        if self.config.is_none() {
            self.balloon("文件未发送", "这台电脑尚未配对", true);
            return self.show(target);
        }
        self.queued.extend(paths);
        self.offer_files(target);
    }

    /// 有其他设备时询问发给谁。多选时文件陆续到达，都放进同一个选择框。
    fn offer_files(&mut self, target: &EventLoopWindowTarget<UserEvent>) {
        let Some(config) = self.config.clone() else { return };
        if self.queued.is_empty() {
            self.queued_since = None;
            return;
        }
        if !self.devices.is_empty() {
            self.queued_since = None;
            self.outgoing.append(&mut self.queued);
            self.show(target);
            return self.refresh();
        }
        // 刚启动的程序要等连上中转才知道有哪些设备。
        let first = self.queued_since.is_none();
        let since = *self.queued_since.get_or_insert_with(Instant::now);
        if !self.devices_listed && self.stop.is_some() && since.elapsed() < DEVICE_LIST_WAIT {
            if first {
                let proxy = self.proxy.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(DEVICE_LIST_WAIT);
                    let _ = proxy.send_event(UserEvent::SendQueued);
                });
            }
            return;
        }
        // 没有其他设备，或者中转不支持设备列表：与以前一样发给所有设备。
        self.queued_since = None;
        for path in std::mem::take(&mut self.queued) {
            self.upload(&config, path, Vec::new());
        }
    }

    fn upload(&self, config: &Config, path: PathBuf, to: Vec<String>) {
        if path.metadata().is_ok_and(|info| info.len() > LARGE_FILE) {
            self.balloon("正在发送", &files::file_name(&path), false);
        }
        let _ = self.uploads.send((config.clone(), path, to));
    }

    fn file_event(&mut self, event: files::Event) {
        if !matches!(event, files::Event::Progress { .. }) {
            self.transfer = None;
        }
        match event {
            files::Event::Progress { name, sending, percent } => {
                self.transfer = Some(Transfer { name, sending, percent });
            }
            files::Event::Sent { name, bytes } => {
                log(format!("发送文件（{bytes} 字节）"));
                self.balloon("文件已发送", &name, false);
                self.last = Some(Activity::now(Some(name), bytes, None));
            }
            files::Event::Received { path, bytes, device } => {
                let name = files::file_name(&path);
                self.balloon(&format!("收到来自 {device} 的文件"), &name, false);
                self.last = Some(Activity::now(Some(name), bytes, Some(device)));
            }
            files::Event::Failed { name, sending, reason } => {
                if sending {
                    log(format!("未发送文件：{reason}"));
                }
                let title = if sending { "文件未发送" } else { "文件未能接收" };
                self.balloon(title, &format!("{name}：{reason}"), true);
            }
        }
        self.refresh();
    }

    #[cfg(windows)]
    fn balloon(&self, title: &str, text: &str, warning: bool) {
        if let Some(tray) = &self.tray {
            crate::balloon::show(tray.icon.window_handle().cast(), title, text, warning);
        }
    }

    #[cfg(not(windows))]
    fn balloon(&self, title: &str, text: &str, _warning: bool) {
        let (title, text) = (title.to_string(), text.to_string());
        std::thread::spawn(move || crate::notify_send(&title, &text));
    }

    // ---- 更新 ----

    /// 检查新版本；已经发现时下载并安装。
    fn start_update(&mut self) -> Result<()> {
        if self.updating {
            return Ok(());
        }
        if self.update.is_some() && self.transfer.is_some() {
            bail!("正在传输文件，请在完成后更新");
        }
        self.updating = true;
        self.refresh();
        let release = self.update.clone();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let result = match release {
                Some(release) => update::install(&release).map(UpdateEvent::Installed),
                None => update::check().map(|found| match found {
                    Some(release) => UpdateEvent::Available { release, manual: true },
                    None => UpdateEvent::Latest,
                }),
            };
            let event = result.unwrap_or_else(|error| UpdateEvent::Failed(format!("{error:#}")));
            let _ = proxy.send_event(UserEvent::Update(event));
        });
        Ok(())
    }

    fn update_event(&mut self, event: UpdateEvent) {
        match event {
            UpdateEvent::Available { release, manual } => {
                // 自动检查可能恰好在安装期间完成，不能因此允许再次开始。
                if manual {
                    self.updating = false;
                }
                if self.settings.is_none() {
                    let title = format!("有新版本 {}", release.version);
                    let hint = if cfg!(windows) { "右键点托盘图标即可更新" } else { "点顶栏中的图标即可更新" };
                    self.balloon(&title, hint, false);
                }
                self.update = Some(release);
            }
            UpdateEvent::Latest => {
                self.updating = false;
                self.tell("已是最新版本", false);
            }
            UpdateEvent::Failed(reason) => {
                self.updating = false;
                log(&reason);
                self.tell(&reason, true);
            }
            UpdateEvent::Installed(program) => {
                // 新程序启动后会让本程序退出。
                if let Err(error) = autostart::start(&program) {
                    self.updating = false;
                    self.tell(&format!("{error:#}"), true);
                }
            }
            UpdateEvent::Updated => {
                let version = update::current_version();
                log(format!("已更新到 {version}"));
                self.balloon("ClipSync 已更新", &format!("当前版本 {version}"), false);
            }
        }
        self.refresh();
    }

    /// 设置窗口打开时在其中提示，否则用托盘通知。
    fn tell(&self, text: &str, warning: bool) {
        if self.settings.is_some() {
            self.notice(text);
        } else {
            self.balloon("ClipSync 更新", text, warning);
        }
    }

    fn update_label(&self) -> String {
        match &self.update {
            Some(release) if self.updating => format!("正在更新到 {}…", release.version),
            Some(release) => format!("更新到 {}", release.version),
            None if self.updating => "正在检查更新…".into(),
            None => "检查更新".into(),
        }
    }

    // ---- 托盘与窗口 ----

    /// 把当前状态反映到托盘、任务栏图标和设置页面。
    fn refresh(&self) {
        let style = self.status.style();
        if let Some(tray) = &self.tray {
            if let Ok(image) = tray_icon_image(style) {
                let _ = tray.icon.set_icon(Some(image));
            }
            let title = self.status.title();
            let tooltip = match &self.transfer {
                None => format!("ClipSync：{title}"),
                Some(transfer) => {
                    let action = if transfer.sending { "发送" } else { "接收" };
                    let name: String = transfer.name.chars().take(60).collect();
                    format!("ClipSync：正在{action} {name}（{}%）", transfer.percent)
                }
            };
            let _ = tray.icon.set_tooltip(Some(tooltip));
            tray.status.set_text(title);
            tray.update.set_text(self.update_label());
            tray.update.set_enabled(!self.updating);
            tray.pause.set_enabled(self.config.is_some());
            tray.pause.set_checked(self.config.as_ref().is_some_and(|config| config.paused));
        }
        if let Some(settings) = &self.settings {
            settings.window.set_window_icon(window_icon_image(style));
            #[cfg(windows)]
            settings.window.set_taskbar_icon(window_icon_image(style));
            let config = self.config.as_ref();
            settings.call(
                "render",
                &[&PageState {
                    state: self.status.name(),
                    detail: self.status.detail(),
                    server: config.map_or("", |c| &c.server),
                    device: config.map_or("", |c| &c.device),
                    send: config.is_some_and(|c| c.send),
                    receive: config.is_some_and(|c| c.receive),
                    images: config.is_some_and(|c| c.images),
                    updates: config.is_some_and(|c| c.updates),
                    autostart: self.autostart,
                    menu: self.menu,
                    folder: config
                        .and_then(|c| c.folder().ok())
                        .map_or_else(String::new, |folder| folder.display().to_string()),
                    last: self.last.as_ref(),
                    transfer: self.transfer.as_ref(),
                    devices: &self.devices,
                    outgoing: self.outgoing.iter().map(|path| files::file_name(path)).collect(),
                    version: update::current_version(),
                    update: self.update.as_ref().map(|release| release.version.as_str()),
                    updating: self.updating,
                    linux: cfg!(not(windows)),
                }],
            );
        }
    }

    fn show(&mut self, target: &EventLoopWindowTarget<UserEvent>) {
        if let Some(settings) = &self.settings {
            if settings.ready {
                settings.reveal();
            }
            return;
        }
        match self.open_settings(target) {
            // 页面完成首次渲染后会发来 shown，那时才显示窗口，避免闪现空白页。
            Ok(settings) => self.settings = Some(settings),
            Err(error) => {
                log(format!("无法打开设置窗口：{error:#}"));
                let hint = if cfg!(windows) {
                    "请确认已安装 Microsoft Edge WebView2 运行时。同步不受影响，也可以用 clipsync.exe 在命令行中设置。"
                } else {
                    "同步不受影响，也可以用 clipsync 在命令行中设置。"
                };
                message_box(&format!("无法打开设置窗口：{error:#}\n\n{hint}"));
            }
        }
    }

    fn open_settings(&mut self, target: &EventLoopWindowTarget<UserEvent>) -> Result<SettingsWindow> {
        let screen = target
            .primary_monitor()
            // Wayland 没有主显示器的概念。
            .or_else(|| target.available_monitors().next())
            .map(|monitor| monitor.size().to_logical::<f64>(monitor.scale_factor()));
        let saved = WindowState::load();
        let size = window_size(saved.as_ref(), screen);
        let window = WindowBuilder::new()
            .with_title("ClipSync")
            .with_inner_size(size)
            .with_min_inner_size(SMALLEST_WINDOW)
            .with_maximized(saved.is_some_and(|saved| saved.maximized))
            .with_visible(false)
            .build(target)?;
        let proxy = self.proxy.clone();
        let builder = WebViewBuilder::new_with_web_context(&mut self.context)
            .with_html(PAGE)
            .with_ipc_handler(move |request: Request<String>| {
                let _ = proxy.send_event(UserEvent::Page(request.into_body()));
            })
            // 只显示内置页面，不允许跳转到其他地址。
            .with_navigation_handler(|url| url.starts_with("data:") || url.starts_with("about:"))
            .with_devtools(false)
            .with_hotkeys_zoom(false);
        #[cfg(windows)]
        let webview = builder.with_browser_accelerator_keys(false).build(&window)?;
        #[cfg(not(windows))]
        let webview = builder.build_gtk(window.default_vbox().context("窗口没有内容区域")?)?;
        #[cfg(not(windows))]
        redraw_on_scale_change(&webview);
        Ok(SettingsWindow { webview, window, ready: false })
    }

    /// 关闭窗口，并记住它的大小。
    fn close_settings(&mut self) {
        if !self.outgoing.is_empty() {
            log(format!("关闭了窗口，{} 个文件未发送", self.outgoing.len()));
            self.outgoing.clear();
        }
        let Some(settings) = self.settings.take() else { return };
        if let Err(error) = WindowState::of(&settings.window).save() {
            log(format!("无法保存窗口大小：{error:#}"));
        }
    }

    fn menu(
        &mut self,
        event: &MenuEvent,
        target: &EventLoopWindowTarget<UserEvent>,
        control_flow: &mut ControlFlow,
    ) {
        let Some(tray) = &self.tray else { return };
        if event.id == *tray.open.id() {
            self.show(target);
        } else if event.id == *tray.pause.id() {
            let paused = self.config.as_ref().is_some_and(|config| config.paused);
            let result = self.change(|config| config.paused = !paused);
            self.report(result);
        } else if event.id == *tray.update.id() {
            if let Err(error) = self.start_update() {
                self.tell(&format!("{error:#}"), true);
            }
        } else if event.id == *tray.quit.id() {
            self.quit(control_flow);
        }
    }

    fn quit(&mut self, control_flow: &mut ControlFlow) {
        self.stop_sync();
        self.close_settings();
        self.tray = None; // 立即移除图标，不留残影。
        *control_flow = ControlFlow::Exit;
    }

    // ---- 设置页面 ----

    fn page(&mut self, message: &str) {
        let result = serde_json::from_str(message)
            .context("无法识别的命令")
            .and_then(|command| self.execute(command));
        self.report(result);
    }

    /// 出错时在页面上提示，并把开关等控件恢复为实际状态。
    fn report(&self, result: Result<()>) {
        if let Err(error) = result {
            let text = format!("{error:#}");
            log(&text);
            self.refresh();
            self.notice(&text);
        }
    }

    fn notice(&self, text: &str) {
        if let Some(settings) = &self.settings {
            settings.call("notice", &[&text]);
        }
    }

    fn execute(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Ready => {
                if let Some(settings) = &mut self.settings {
                    settings.ready = true;
                }
                self.refresh();
            }
            Command::Shown => {
                if let Some(settings) = &self.settings {
                    settings.reveal();
                }
            }
            Command::Create { server } => {
                self.join(Config::generate(&server)?)?;
                self.share()?;
            }
            Command::Pair { link } => self.join(Config::from_link(&link)?)?,
            Command::Unpair => {
                self.stop_sync();
                std::fs::remove_file(config_path()?).context("无法删除配置")?;
                self.config = None;
                self.last = None;
                self.devices.clear();
                self.queued.clear();
                self.outgoing.clear();
                self.restart_sync();
            }
            Command::Set { name, value } => match name.as_str() {
                "send" => self.change(|config| config.send = value)?,
                "receive" => self.change(|config| config.receive = value)?,
                "images" => self.change(|config| config.images = value)?,
                "paused" => self.change(|config| config.paused = value)?,
                "updates" => self.change(|config| config.updates = value)?,
                "autostart" => {
                    if value {
                        autostart::enable()?;
                    } else {
                        autostart::uninstall()?;
                    }
                    self.autostart = autostart::is_enabled();
                    self.refresh();
                }
                "menu" => {
                    if value {
                        file_manager::enable_menu()?;
                    } else {
                        file_manager::disable_menu()?;
                    }
                    self.menu = file_manager::is_menu_enabled();
                    self.refresh();
                }
                _ => bail!("未知设置 {name}"),
            },
            Command::Device { value } => {
                let name: String = value.trim().chars().take(MAX_DEVICE_NAME).collect();
                if name.is_empty() {
                    bail!("设备名称不能为空");
                }
                self.change(|config| config.device = name)?;
            }
            Command::SendTo { to } => {
                let config = self.paired()?.clone();
                for path in std::mem::take(&mut self.outgoing) {
                    self.upload(&config, path, to.clone());
                }
                self.refresh();
            }
            Command::CancelSend => {
                self.outgoing.clear();
                self.refresh();
            }
            Command::Retry => self.restart_sync(),
            Command::Update => self.start_update()?,
            Command::Share => self.share()?,
            Command::CopyLink => {
                let mut clipboard = SystemClipboard::new()?;
                clipboard.write_private(&self.paired()?.link())?;
                self.clipboard = Some(clipboard);
                self.notice("已复制配对链接");
            }
            Command::OpenLog => open(&config_dir()?.join("clipsync.log"))?,
            Command::OpenFolder => {
                let folder = self.paired()?.folder()?;
                std::fs::create_dir_all(&folder).context("无法创建文件夹")?;
                open(&folder)?;
            }
            Command::ChooseFolder => {
                let current = self.paired()?.folder()?;
                let proxy = self.proxy.clone();
                // 对话框会一直等到用户操作完，放在单独的线程中，不影响主线程。
                std::thread::spawn(move || {
                    let dialog = rfd::FileDialog::new().set_title("选择收到的文件存放的位置");
                    let dialog = match current.ancestors().find(|folder| folder.is_dir()) {
                        Some(folder) => dialog.set_directory(folder),
                        None => dialog,
                    };
                    if let Some(folder) = dialog.pick_folder() {
                        let _ = proxy.send_event(UserEvent::Folder(folder));
                    }
                });
            }
        }
        Ok(())
    }

    fn paired(&self) -> Result<&Config> {
        self.config.as_ref().ok_or_else(|| anyhow!("尚未配对"))
    }

    /// 首次配对，并加入文件右键菜单；之后可以在设置中关闭。
    fn join(&mut self, config: Config) -> Result<()> {
        self.adopt(config)?;
        file_manager::enable_menu()?;
        self.menu = file_manager::is_menu_enabled();
        self.refresh();
        Ok(())
    }

    fn adopt(&mut self, config: Config) -> Result<()> {
        config.save()?;
        self.check_updates.store(config.updates, Ordering::Relaxed);
        self.config = Some(config);
        self.restart_sync();
        Ok(())
    }

    /// 修改并保存配置，成功后才生效。
    fn change(&mut self, edit: impl FnOnce(&mut Config)) -> Result<()> {
        let mut config = self.paired()?.clone();
        edit(&mut config);
        if self.config.as_ref() != Some(&config) {
            self.adopt(config)?;
        }
        Ok(())
    }

    /// 在页面上显示配对二维码。
    fn share(&self) -> Result<()> {
        let code = QrCode::new(self.paired()?.link())?;
        let modules: String = code
            .to_colors()
            .into_iter()
            .map(|color| if color == Color::Dark { '1' } else { '0' })
            .collect();
        if let Some(settings) = &self.settings {
            settings.call("share", &[&code.width(), &modules]);
        }
        Ok(())
    }
}

/// 设置窗口的大小，重新打开时恢复。
#[derive(Serialize, Deserialize)]
struct WindowState {
    width: f64,
    height: f64,
    maximized: bool,
}

impl WindowState {
    fn path() -> Result<PathBuf> {
        Ok(cache_dir()?.with_file_name("window.json"))
    }

    fn load() -> Option<Self> {
        serde_json::from_slice(&std::fs::read(Self::path().ok()?).ok()?).ok()
    }

    fn of(window: &Window) -> Self {
        let maximized = window.is_maximized();
        let size = content_size(window);
        // 最大化或最小化时，窗口当前的大小没有意义，保留之前记住的。
        let normal = !maximized && !window.is_minimized();
        let previous = Self::load().filter(|_| !normal);
        let (width, height) = match previous {
            Some(previous) => (previous.width, previous.height),
            None if normal => (size.width, size.height),
            None => (0.0, 0.0),
        };
        Self { width, height, maximized }
    }

    fn save(&self) -> Result<()> {
        let path = Self::path()?;
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        Ok(std::fs::write(path, serde_json::to_vec(self)?)?)
    }
}

#[cfg(windows)]
fn content_size(window: &Window) -> LogicalSize<f64> {
    window.inner_size().to_logical(window.scale_factor())
}

/// tao 给出的大小包括 GNOME 窗口自带的标题栏和阴影，直接用来恢复会越来越大。
#[cfg(not(windows))]
fn content_size(window: &Window) -> LogicalSize<f64> {
    use gtk::prelude::GtkWindowExt;
    let (width, height) = window.gtk_window().size();
    LogicalSize::new(width.into(), height.into())
}

/// 用系统默认的程序打开文件或文件夹。
fn open(path: &Path) -> Result<()> {
    let program = if cfg!(windows) { "explorer" } else { "xdg-open" };
    let mut child = autostart::command(program).arg(path).spawn().context("无法打开")?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// 打开窗口时的大小，不超出屏幕。
fn window_size(saved: Option<&WindowState>, screen: Option<LogicalSize<f64>>) -> LogicalSize<f64> {
    let fits = |size: LogicalSize<f64>| {
        screen.is_none_or(|s| size.width <= s.width && size.height <= s.height - SCREEN_MARGIN)
    };
    let mut size = match saved {
        Some(saved) if saved.width > 0.0 => LogicalSize::new(saved.width, saved.height),
        _ if fits(TALL_WINDOW) || !fits(WIDE_WINDOW) => TALL_WINDOW,
        _ => WIDE_WINDOW,
    };
    if let Some(screen) = screen {
        size.width = size.width.min(screen.width);
        size.height = size.height.min(screen.height - SCREEN_MARGIN);
    }
    size.width = size.width.max(SMALLEST_WINDOW.width);
    size.height = size.height.max(SMALLEST_WINDOW.height);
    size
}

/// 窗口移到缩放比例不同的显示器上时，WebKitGTK 仍按原来的比例提交画面：页面变成空白或花屏，
/// 只有之后变动的小块会画出来。重新显示一次页面，它才会按新的比例整页重画。
#[cfg(not(windows))]
fn redraw_on_scale_change(webview: &WebView) {
    use gtk::prelude::WidgetExt;
    use wry::WebViewExtUnix;
    webview.webview().connect_scale_factor_notify(|view| {
        view.hide();
        let view = view.clone();
        gtk::glib::idle_add_local_once(move || view.show());
    });
}

impl SettingsWindow {
    fn reveal(&self) {
        // GNOME 不让程序自行把已打开的窗口带到前面，只会弹出一条通知；重新显示窗口则可以。
        #[cfg(not(windows))]
        if self.window.is_visible() && !self.window.is_focused() {
            self.window.set_visible(false);
        }
        self.window.set_visible(true);
        self.window.set_minimized(false);
        self.window.set_focus();
    }

    /// 调用页面中的函数，参数以 JSON 传递，因此内容不会被当作代码执行。
    fn call(&self, function: &str, arguments: &[&dyn JsonArgument]) {
        if !self.ready {
            return;
        }
        let arguments: Vec<String> = arguments.iter().map(|argument| argument.json()).collect();
        let script = format!("{function}({})", arguments.join(","));
        if let Err(error) = self.webview.evaluate_script(&script) {
            log(format!("无法更新设置页面：{error}"));
        }
    }
}

/// `Serialize` 不能用作 trait 对象，这里只保留需要的部分。
trait JsonArgument {
    fn json(&self) -> String;
}

impl<T: Serialize> JsonArgument for T {
    fn json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "null".to_string())
    }
}

impl Activity {
    fn now(item: Option<String>, bytes: u64, device: Option<String>) -> Self {
        let device = device.map(|name| name.chars().take(MAX_DEVICE_NAME).collect());
        Self { item, bytes, device, at: now_ms() }
    }
}

fn image_label(image: bool) -> Option<String> {
    image.then(|| "图片".to_string())
}

/// 显示错误对话框；用于设置窗口本身无法使用的情况。
#[cfg(windows)]
pub fn message_box(text: &str) {
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(
            owner: *mut std::ffi::c_void,
            text: *const u16,
            caption: *const u16,
            kind: u32,
        ) -> i32;
    }
    const MB_ICONWARNING: u32 = 0x30;
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (text, caption) = (wide(text), wide("ClipSync"));
    // SAFETY: 两个字符串都以 NUL 结尾，且在调用期间有效。
    unsafe {
        MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_ICONWARNING);
    }
}

#[cfg(not(windows))]
pub fn message_box(text: &str) {
    eprintln!("{text}");
    crate::notify_send("ClipSync", text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_fits_the_screen() {
        let open = |saved: Option<(f64, f64)>, width, height| {
            let saved = saved.map(|(width, height)| WindowState { width, height, maximized: false });
            window_size(saved.as_ref(), Some(LogicalSize::new(width, height)))
        };
        assert_eq!(open(None, 1920.0, 1080.0), TALL_WINDOW);
        assert_eq!(open(None, 1280.0, 720.0), WIDE_WINDOW); // 1080p 屏幕放大到 150%
        assert_eq!(open(None, 800.0, 600.0), LogicalSize::new(460.0, 500.0));
        assert_eq!(open(Some((700.0, 500.0)), 1920.0, 1080.0), LogicalSize::new(700.0, 500.0));
        assert_eq!(open(Some((1800.0, 900.0)), 1280.0, 720.0), LogicalSize::new(1280.0, 620.0));
        assert_eq!(open(Some((0.0, 0.0)), 1920.0, 1080.0), TALL_WINDOW); // 只在最大化时关闭过
    }
}
