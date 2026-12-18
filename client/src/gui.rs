//! Windows 图形界面：托盘图标常驻，设置窗口按需创建，关闭后即释放。
//!
//! 同步在后台线程运行，所有界面操作都在主线程，通过 `UserEvent` 汇总到事件循环。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use qrcode::{Color, QrCode};
use serde::{Deserialize, Serialize};
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::platform::windows::WindowExtWindows;
use tao::window::{Window, WindowBuilder};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use wry::http::Request;
use wry::{WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows};

use crate::clipboard::SystemClipboard;
use crate::config::{cache_dir, config_dir, config_path, Config};
use crate::icon::{self, Style};
use crate::log::log;
use crate::{autostart, instance, signal, sync};

const PAGE: &str = include_str!("../ui/settings.html");
const WINDOW_SIZE: LogicalSize<f64> = LogicalSize::new(460.0, 680.0);
const TRAY_ICON_SIZE: u32 = 32;
const WINDOW_ICON_SIZE: u32 = 64;
const MAX_DEVICE_NAME: usize = 40;

enum UserEvent {
    Show,
    Quit,
    Menu(MenuEvent),
    /// 设置页面发来的命令（JSON）。
    Page(String),
    Sync { generation: u64, event: sync::Event },
    /// 同步线程结束；有错误说明它无法继续。
    Stopped { generation: u64, error: Option<String> },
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
    bytes: usize,
    device: Option<String>,
    at: u64,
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
    autostart: bool,
    last: Option<&'a Activity>,
    version: &'a str,
}

struct Tray {
    icon: TrayIcon,
    status: MenuItem,
    open: MenuItem,
    pause: CheckMenuItem,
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
    status: Status,
    last: Option<Activity>,
    /// 当前同步线程的停止标志。
    stop: Option<Arc<AtomicBool>>,
    /// 每次重启同步都会递增，用来忽略旧线程迟到的事件。
    generation: u64,
    tray: Option<Tray>,
    settings: Option<SettingsWindow>,
    context: WebContext,
}

/// 启动图形界面。`tray_only` 为真时只显示托盘图标，用于登录时自动启动。
pub fn run(tray_only: bool) -> Result<()> {
    if !tray_only && signal::raise(signal::SHOW) {
        return Ok(()); // 已在运行，由它显示窗口。
    }
    let guard = instance::acquire(true)?;
    crate::log::to_file(&config_dir()?.join("clipsync.log"))?;

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    forward_signal(signal::SHOW, &proxy, || UserEvent::Show);
    forward_signal(signal::QUIT, &proxy, || UserEvent::Quit);
    forward_tray_events(&proxy);

    let mut app = App {
        config: load_config(),
        autostart: autostart::is_enabled(),
        status: Status::Unpaired,
        last: None,
        stop: None,
        generation: 0,
        tray: None,
        settings: None,
        context: WebContext::new(Some(cache_dir()?)),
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
                // 没有托盘图标就没有其他入口，此时也要显示窗口。
                if !tray_only || app.tray.is_none() {
                    app.show(target);
                }
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => app.settings = None,
            Event::UserEvent(UserEvent::Quit) => app.quit(control_flow),
            Event::UserEvent(UserEvent::Show) => app.show(target),
            Event::UserEvent(UserEvent::Menu(event)) => app.menu(&event, target, control_flow),
            Event::UserEvent(UserEvent::Page(message)) => app.page(&message),
            Event::UserEvent(UserEvent::Sync { generation, event }) => {
                if generation == app.generation {
                    app.sync_event(event);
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
        let quit = MenuItem::new("退出", true, None);
        let menu = Menu::new();
        menu.append_items(&[
            &status,
            &PredefinedMenuItem::separator(),
            &open,
            &pause,
            &PredefinedMenuItem::separator(),
            &quit,
        ])?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_icon(tray_icon_image(icon::CONNECTING)?)
            .with_tooltip("ClipSync")
            .build()?;
        Ok(Self { icon, status, open, pause, quit })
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
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }

    fn sync_event(&mut self, event: sync::Event) {
        match event {
            // 重试期间保留断线原因，避免图标来回闪烁。
            sync::Event::Connecting if matches!(self.status, Status::Waiting(_)) => return,
            sync::Event::Connecting => self.status = Status::Connecting,
            sync::Event::Connected => self.status = Status::Connected,
            sync::Event::Waiting { reason } => self.status = Status::Waiting(reason),
            sync::Event::Sent { bytes } => self.last = Some(Activity::now(bytes, None)),
            sync::Event::Received { bytes, device } => {
                let device = device.chars().take(MAX_DEVICE_NAME).collect();
                self.last = Some(Activity::now(bytes, Some(device)));
            }
        }
        self.refresh();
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
            let _ = tray.icon.set_tooltip(Some(format!("ClipSync：{title}")));
            tray.status.set_text(title);
            tray.pause.set_enabled(self.config.is_some());
            tray.pause.set_checked(self.config.as_ref().is_some_and(|config| config.paused));
        }
        if let Some(settings) = &self.settings {
            settings.window.set_window_icon(window_icon_image(style));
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
                    autostart: self.autostart,
                    last: self.last.as_ref(),
                    version: env!("CARGO_PKG_VERSION"),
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
                message_box(&format!(
                    "无法打开设置窗口：{error:#}\n\n请确认已安装 Microsoft Edge WebView2 运行时。同步不受影响，也可以用 clipsync.exe 在命令行中设置。"
                ));
            }
        }
    }

    fn open_settings(&mut self, target: &EventLoopWindowTarget<UserEvent>) -> Result<SettingsWindow> {
        let window = WindowBuilder::new()
            .with_title("ClipSync")
            .with_inner_size(WINDOW_SIZE)
            .with_resizable(false)
            .with_maximizable(false)
            .with_visible(false)
            .build(target)?;
        let proxy = self.proxy.clone();
        let webview = WebViewBuilder::new_with_web_context(&mut self.context)
            .with_html(PAGE)
            .with_ipc_handler(move |request: Request<String>| {
                let _ = proxy.send_event(UserEvent::Page(request.into_body()));
            })
            // 只显示内置页面，不允许跳转到其他地址。
            .with_navigation_handler(|url| url.starts_with("data:") || url.starts_with("about:"))
            .with_devtools(false)
            .with_hotkeys_zoom(false)
            .with_browser_accelerator_keys(false)
            .build(&window)?;
        Ok(SettingsWindow { webview, window, ready: false })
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
        } else if event.id == *tray.quit.id() {
            self.quit(control_flow);
        }
    }

    fn quit(&mut self, control_flow: &mut ControlFlow) {
        self.stop_sync();
        self.settings = None;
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
                self.adopt(Config::generate(&server)?)?;
                self.share()?;
            }
            Command::Pair { link } => self.adopt(Config::from_link(&link)?)?,
            Command::Unpair => {
                self.stop_sync();
                std::fs::remove_file(config_path()?).context("无法删除配置")?;
                self.config = None;
                self.last = None;
                self.restart_sync();
            }
            Command::Set { name, value } => match name.as_str() {
                "send" => self.change(|config| config.send = value)?,
                "receive" => self.change(|config| config.receive = value)?,
                "paused" => self.change(|config| config.paused = value)?,
                "autostart" => {
                    if value {
                        autostart::enable()?;
                    } else {
                        autostart::uninstall()?;
                    }
                    self.autostart = autostart::is_enabled();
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
            Command::Retry => self.restart_sync(),
            Command::Share => self.share()?,
            Command::CopyLink => {
                SystemClipboard::new()?.write_private(&self.paired()?.link())?;
                self.notice("已复制配对链接");
            }
            Command::OpenLog => {
                autostart::command("explorer").arg(config_dir()?.join("clipsync.log")).spawn()?;
            }
        }
        Ok(())
    }

    fn paired(&self) -> Result<&Config> {
        self.config.as_ref().ok_or_else(|| anyhow!("尚未配对"))
    }

    /// 启用新的配对。
    fn adopt(&mut self, config: Config) -> Result<()> {
        config.save()?;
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

impl SettingsWindow {
    fn reveal(&self) {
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
    fn now(bytes: usize, device: Option<String>) -> Self {
        let at = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        Self { bytes, device, at }
    }
}

/// 显示错误对话框；用于设置窗口本身无法使用的情况。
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
