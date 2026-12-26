//! 同步主循环：单线程，在“等待网络消息”和“检查剪贴板”之间交替。

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::clipboard::{Image, Read, SystemClipboard};
use crate::config::Config;
use crate::files::{self, ImageStatus, Incoming, Outcome};
use crate::log::log;
use crate::protocol::{
    decode_key, is_id, now_ms, sort_devices, Clip, Device, DeviceFrame, DeviceInfo, DeviceList, Frame, Keys, Meta,
    OS,
};

/// 检查剪贴板的间隔。Windows 上只需比较一个序号，可以更频繁。
const TICK: Duration = Duration::from_millis(if cfg!(windows) { 200 } else { 400 });
const NETWORK_TIMEOUT: Duration = Duration::from_secs(15);
const PING_EVERY: Duration = Duration::from_secs(25);
const DEAD_AFTER: Duration = Duration::from_secs(60);
/// 发出内容后这么久没有得到中转确认，就认为连接已失效。
const ACK_TIMEOUT: Duration = Duration::from_secs(5);
/// 内容较大时，按这个速度（字节每毫秒）再多等一些时间。
const SLOWEST_UPLOAD: u64 = 20;
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const SEEN_LIMIT: usize = 64;
/// 文件的密文在中转只保留很短的时间。声称是这么久以前发出的文件，只可能是被重新发来的。
const MAX_FILE_AGE: u64 = 7 * 24 * 3600 * 1000;
/// 连续这么多次无法访问剪贴板（约 10 秒）就认为图形会话已经结束。
const MAX_CLIPBOARD_FAILURES: u32 = 25;

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

/// 供图形界面显示的进展。
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Connecting,
    Connected,
    /// 连接失败或断开，正在等待重试。
    Waiting { reason: String },
    Sent { bytes: usize, image: bool },
    Received { bytes: usize, image: bool, device: String },
    /// 本机复制的内容无法发送，例如文本太大。
    NotSent { reason: String },
    File(files::Event),
    /// 其他设备的列表有了变化。中转不支持设备列表时不会发出。
    Devices(Vec<Device>),
}

struct Pending {
    id: String,
    frame: String,
    /// 复制的时间。
    ts: u64,
    bytes: usize,
}

impl Pending {
    fn ack_timeout(&self) -> Duration {
        ACK_TIMEOUT + Duration::from_millis(self.frame.len() as u64 / SLOWEST_UPLOAD)
    }
}

enum Content {
    Text(String),
    Image(Image),
}

/// 从其他设备收到、要写入剪贴板的内容。
struct Received {
    content: Content,
    bytes: usize,
    device: String,
    /// 已经因剪贴板被占用而推迟过。
    delayed: bool,
}

enum End {
    /// 调用方要求停止。
    Stopped,
    /// 网络断开，稍后重连。
    Disconnected(String),
    /// 无法继续运行。
    Fatal(anyhow::Error),
}

struct Engine<'a> {
    keys: Keys,
    device: String,
    id: String,
    send: bool,
    receive: bool,
    images: bool,
    stop: &'a AtomicBool,
    notify: &'a dyn Fn(Event),
    clipboard: SystemClipboard,
    clipboard_failures: u32,
    /// 最近一次已知的剪贴板文本，用来识别变化并避免把收到的内容再发回去。
    last_text: Option<String>,
    /// 同上，用于图片。
    last_image: Option<u64>,
    last_change: u64,
    /// 交给接收线程和图片发送线程的工作，以及它们交还的结果。
    downloads: Sender<Incoming>,
    uploads: Sender<(Image, u64)>,
    image_status: &'a ImageStatus,
    outcomes: Receiver<Outcome>,
    seen: VecDeque<String>,
    /// 尚未得到中转确认的内容；断线重连后会重发。
    pending: Option<Pending>,
    /// 收到时剪贴板正被其他程序占用，等它空出来再写入。
    unwritten: Option<Received>,
    /// 其他设备，不含本机。
    devices: Vec<Device>,
    /// 处理消息后要发给中转的内容。
    reply: Option<String>,
}

/// 持续运行，直到 `stop` 变为真；只在无法恢复时返回错误。
pub fn run(config: &Config, stop: &AtomicBool, notify: &dyn Fn(Event)) -> Result<()> {
    // 若已安装过则返回 Err，可以忽略。
    let _ = rustls::crypto::ring::default_provider().install_default();

    let (downloads, incoming) = mpsc::channel();
    let (uploads, images) = mpsc::channel();
    let (results, outcomes) = mpsc::channel();
    let image_status = ImageStatus::default();
    let image_status = &image_status;
    let engine = Engine::new(config, stop, notify, downloads, uploads, image_status, outcomes)?;
    std::thread::scope(|scope| {
        let image_results = results.clone();
        scope.spawn(move || files::receive_all(config, incoming, results, stop));
        scope.spawn(move || files::send_images(config, images, image_status, image_results));
        // engine 在此结束时释放，通道随之关闭，两个线程便会退出。
        engine.run(&config.server)
    })
}

impl Engine<'_> {
    fn run(mut self, server: &str) -> Result<()> {
        let mut backoff = Duration::from_secs(1);
        while !self.stopped() {
            (self.notify)(Event::Connecting);
            let reason = match connect(server, &self.keys.auth) {
                Ok(mut socket) => {
                    let started = Instant::now();
                    let end = self.session(&mut socket);
                    // 断开后不再知道其他设备是否在线。
                    if self.devices.iter().any(|device| device.online) {
                        self.devices.iter_mut().for_each(|device| device.online = false);
                        self.publish_devices();
                    }
                    let was_ready = self.image_status.online.swap(false, Ordering::Relaxed);
                    // 内容一直得不到确认时，重连的间隔仍要逐渐加长。
                    if started.elapsed() > DEAD_AFTER || (was_ready && self.pending.is_none()) {
                        backoff = Duration::from_secs(1);
                    }
                    match end {
                        End::Stopped => {
                            // 尽力通知中转；对端没收到也无妨。
                            let _ = socket.close(None);
                            break;
                        }
                        End::Fatal(error) => return Err(error),
                        End::Disconnected(reason) => format!("连接断开：{reason}"),
                    }
                }
                Err(error) => format!("连接失败：{error:#}"),
            };
            log(&reason);
            (self.notify)(Event::Waiting { reason });
            self.wait(backoff)?;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
        Ok(())
    }
}

fn connect(server: &str, auth: &str) -> Result<Socket> {
    // https -> wss，http -> ws
    let url = format!("ws{}/ws", server.strip_prefix("http").unwrap_or(server));
    let mut request = url.into_client_request()?;
    request
        .headers_mut()
        .insert("Authorization", HeaderValue::from_str(&format!("Bearer {auth}"))?);

    let uri = request.uri();
    let host = uri.host().ok_or_else(|| anyhow!("服务器地址缺少主机名"))?.to_string();
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("wss") { 443 } else { 80 });

    let stream = connect_tcp(&host, port)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(NETWORK_TIMEOUT))?;
    stream.set_write_timeout(Some(NETWORK_TIMEOUT))?;
    let (socket, _) =
        tungstenite::client_tls(request, stream).map_err(|e| anyhow!("握手失败：{e}"))?;
    set_read_timeout(&socket, TICK)?;
    Ok(socket)
}

/// 必须对正在使用的句柄设置：Windows 上，对 `try_clone` 得到的句柄设置超时不影响原来的句柄。
fn set_read_timeout(socket: &Socket, timeout: Duration) -> Result<()> {
    let stream = match socket.get_ref() {
        MaybeTlsStream::Plain(stream) => stream,
        MaybeTlsStream::Rustls(stream) => &stream.sock,
        _ => bail!("不支持的连接类型"),
    };
    Ok(stream.set_read_timeout(Some(timeout))?)
}

fn connect_tcp(host: &str, port: u16) -> Result<TcpStream> {
    let mut last_error = None;
    for address in (host, port).to_socket_addrs().with_context(|| format!("无法解析 {host}"))? {
        match TcpStream::connect_timeout(&address, NETWORK_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    match last_error {
        Some(error) => Err(error).with_context(|| format!("无法连接 {host}:{port}")),
        None => bail!("{host} 没有可用地址"),
    }
}

impl<'a> Engine<'a> {
    fn new(
        config: &Config,
        stop: &'a AtomicBool,
        notify: &'a dyn Fn(Event),
        downloads: Sender<Incoming>,
        uploads: Sender<(Image, u64)>,
        image_status: &'a ImageStatus,
        outcomes: Receiver<Outcome>,
    ) -> Result<Self> {
        let keys = Keys::derive(&decode_key(&config.key)?);
        let mut clipboard = SystemClipboard::new().context("无法访问剪贴板")?;
        // 启动时已有的内容不主动发送；剪贴板为空时允许补收任意时间的最新内容。
        let (last_text, last_image, last_change) = match clipboard.read(config.images) {
            Ok(Read::Text(text)) => (Some(text), None, now_ms()),
            Ok(Read::Image(image)) => (None, Some(image.fingerprint()), now_ms()),
            _ => (None, None, 0),
        };
        Ok(Self {
            keys,
            device: config.device.clone(),
            id: config.id.clone(),
            send: config.send,
            receive: config.receive,
            images: config.images,
            stop,
            notify,
            clipboard,
            clipboard_failures: 0,
            last_text,
            last_image,
            last_change,
            downloads,
            uploads,
            image_status,
            outcomes,
            seen: VecDeque::new(),
            pending: None,
            unwritten: None,
            devices: Vec::new(),
            reply: None,
        })
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn session(&mut self, socket: &mut Socket) -> End {
        if self.stopped() {
            return End::Stopped;
        }
        log("已连接");
        (self.notify)(Event::Connected);
        // 中转补发的内容总在第一个 pong 之前到达。等到它之后再发送积压的内容，
        // 才能知道其他设备是否已有更新的内容，避免用旧的覆盖新的。
        if let Err(error) = socket.send(Message::Text("ping".to_string())) {
            return End::Disconnected(error.to_string());
        }
        let mut ready = false;
        let mut sent = String::new();
        let mut sent_at = Instant::now();
        let mut last_received = Instant::now();
        let mut last_ping = Instant::now();
        loop {
            if self.stopped() {
                return End::Stopped;
            }
            self.collect_outcomes();
            if let Err(error) = self.check_clipboard() {
                return End::Fatal(error);
            }
            if let Some(pending) = self.pending.as_ref().filter(|p| ready && p.id != sent) {
                if let Err(error) = socket.send(Message::Text(pending.frame.clone())) {
                    return End::Disconnected(error.to_string());
                }
                sent.clone_from(&pending.id);
                sent_at = Instant::now();
            }
            if last_ping.elapsed() >= PING_EVERY {
                if let Err(error) = socket.send(Message::Text("ping".to_string())) {
                    return End::Disconnected(error.to_string());
                }
                last_ping = Instant::now();
            }
            match socket.read() {
                Ok(Message::Text(text)) => {
                    last_received = Instant::now();
                    if text == "pong" {
                        ready = true;
                        self.image_status.online.store(true, Ordering::Relaxed);
                    } else {
                        self.handle(&text);
                        if let Some(reply) = self.reply.take() {
                            if let Err(error) = socket.send(Message::Text(reply)) {
                                return End::Disconnected(error.to_string());
                            }
                        }
                    }
                }
                Ok(Message::Close(frame)) => {
                    let reason = frame.map_or("对端关闭".to_string(), |f| f.to_string());
                    return End::Disconnected(reason);
                }
                Ok(_) => last_received = Instant::now(),
                // 读超时：没有新消息。
                Err(tungstenite::Error::Io(error))
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    let unconfirmed = self.pending.as_ref().filter(|p| p.id == sent);
                    if unconfirmed.is_some_and(|p| sent_at.elapsed() > p.ack_timeout()) {
                        return End::Disconnected("中转没有确认收到".to_string());
                    }
                }
                Err(error) => return End::Disconnected(error.to_string()),
            }
            if last_received.elapsed() > DEAD_AFTER {
                return End::Disconnected("心跳超时".to_string());
            }
        }
    }

    /// 断线等待期间仍然留意剪贴板，重连后补发最新内容。
    fn wait(&mut self, duration: Duration) -> Result<()> {
        let until = Instant::now() + duration;
        while Instant::now() < until && !self.stopped() {
            self.collect_outcomes();
            self.check_clipboard()?;
            std::thread::sleep(TICK);
        }
        Ok(())
    }

    /// 先看本机有没有复制新内容，再写入之前没能写入的内容，这样不会覆盖用户刚复制的东西。
    fn check_clipboard(&mut self) -> Result<()> {
        self.poll_clipboard()?;
        self.write_received();
        Ok(())
    }

    fn poll_clipboard(&mut self) -> Result<()> {
        let text = match self.clipboard.read(self.images) {
            Ok(read) => {
                self.clipboard_failures = 0;
                match read {
                    Read::Text(text) => text,
                    Read::Image(image) => {
                        self.offer_image(image);
                        return Ok(());
                    }
                    Read::Unchanged => return Ok(()),
                    Read::Nothing => {
                        // Windows 上表示刚复制了文件、密码等不同步的内容，同样比等待写入的内容新。
                        if cfg!(windows) {
                            self.unwritten = None;
                        }
                        return Ok(());
                    }
                }
            }
            Err(error) => {
                self.clipboard_failures += 1;
                // Windows 上锁屏或被其他程序占用都会暂时失败，因此只在 Linux 上退出。
                if cfg!(unix) && self.clipboard_failures >= MAX_CLIPBOARD_FAILURES {
                    return Err(anyhow!(error).context("剪贴板持续不可用，图形会话可能已结束"));
                }
                return Ok(());
            }
        };
        if self.last_text.as_deref().is_some_and(|last| same_text(last, &text)) {
            return Ok(());
        }

        let clip = Clip { ts: self.next_ts(), dev: self.device.clone(), text };
        if self.send {
            match self.keys.seal(&clip) {
                Ok((id, frame)) => {
                    self.remember(id.clone());
                    self.pending = Some(Pending { id, frame, ts: clip.ts, bytes: clip.text.len() });
                }
                Err(error) => {
                    let reason = format!("{error:#}");
                    log(format!("未发送：{reason}"));
                    (self.notify)(Event::NotSent { reason });
                }
            }
        }
        self.unwritten = None;
        self.last_change = clip.ts;
        self.last_text = Some(clip.text);
        self.last_image = None;
        self.image_status.wanted.store(0, Ordering::Relaxed);
        Ok(())
    }

    fn offer_image(&mut self, image: Image) {
        let fingerprint = Some(image.fingerprint());
        if self.last_image == fingerprint {
            return;
        }
        self.unwritten = None;
        self.last_image = fingerprint;
        self.last_text = None;
        self.last_change = self.next_ts();
        if self.send {
            self.pending = None;
            self.image_status.wanted.store(self.last_change, Ordering::Relaxed);
            let _ = self.uploads.send((image, self.last_change));
        }
    }

    /// 本机新复制的内容的时间，总是晚于已知的所有内容。这样即使各设备的时钟略有出入，
    /// 接收方也分得清先后，并且可以一律拒绝更早的内容，包括中转重新发来的旧内容。
    fn next_ts(&self) -> u64 {
        now_ms().max(self.last_change + 1)
    }

    /// 其他设备在 `ts` 时复制了新内容：本机更早复制的内容不必再发。
    fn supersede(&mut self, ts: u64) {
        if self.pending.as_ref().is_some_and(|p| p.ts < ts) {
            self.pending = None;
        }
        let wanted = &self.image_status.wanted;
        if wanted.load(Ordering::Relaxed) < ts {
            wanted.store(0, Ordering::Relaxed);
        }
    }

    /// 处理后台线程已完成的传输。
    fn collect_outcomes(&mut self) {
        while let Ok(outcome) = self.outcomes.try_recv() {
            match outcome {
                Outcome::File(event) => (self.notify)(Event::File(event)),
                Outcome::ImageSent { bytes } => (self.notify)(Event::Sent { bytes, image: true }),
                Outcome::ImageReceived { image, bytes, meta, clipboard } => {
                    if clipboard == self.last_change {
                        self.apply_image(image, bytes, meta);
                    }
                }
            }
        }
    }

    fn apply_image(&mut self, image: Image, bytes: usize, meta: Meta) {
        self.unwritten = None;
        if self.last_image == Some(image.fingerprint()) {
            return;
        }
        self.accept(Content::Image(image), bytes, meta.dev, meta.ts);
    }

    /// 采用其他设备在 `ts` 时复制的内容。
    fn accept(&mut self, content: Content, bytes: usize, device: String, ts: u64) {
        self.last_change = ts;
        // 更新的内容已到，旧的待发内容不必再发。
        self.pending = None;
        self.image_status.wanted.store(0, Ordering::Relaxed);
        self.unwritten = Some(Received { content, bytes, device, delayed: false });
        self.write_received();
    }

    /// 剪贴板仍被占用时保留内容，下次再试。
    fn write_received(&mut self) {
        let Some(mut received) = self.unwritten.take() else { return };
        let written: Result<Option<u64>> = match &received.content {
            Content::Text(text) => self.clipboard.write(text).map(|()| None).map_err(Into::into),
            Content::Image(image) => self.clipboard.write_image(image).map(Some),
        };
        let fingerprint = match written {
            Ok(fingerprint) => fingerprint,
            Err(error) if is_occupied(&error) => {
                if !received.delayed {
                    log("剪贴板正被其他程序占用，稍后写入");
                }
                received.delayed = true;
                self.unwritten = Some(received);
                return;
            }
            Err(error) => return log(format!("无法写入剪贴板：{error:#}")),
        };
        let Received { content, bytes, device, .. } = received;
        self.last_image = fingerprint;
        self.last_text = match content {
            Content::Text(text) => Some(text),
            Content::Image(_) => None,
        };
        let image = self.last_text.is_none();
        if image {
            log(format!("收到图片（{bytes} 字节），来自 {device}"));
        } else {
            log(format!("收到 {bytes} 字节，来自 {device}"));
        }
        (self.notify)(Event::Received { bytes, image, device });
    }

    fn handle(&mut self, text: &str) {
        let Ok(frame) = serde_json::from_str::<Frame>(text) else {
            return log("忽略无法识别的消息");
        };
        // ID 会用在下载地址和临时文件名中，不能相信中转一定检查过。
        if matches!(frame.t.as_str(), "clip" | "file" | "image") && !is_id(&frame.id) {
            return log("忽略无法识别的消息");
        }
        match frame.t.as_str() {
            "ack" => {
                if let Some(Pending { bytes, .. }) = self.pending.take_if(|p| p.id == frame.id) {
                    log(format!("发送 {bytes} 字节"));
                    (self.notify)(Event::Sent { bytes, image: false });
                }
            }
            "clip" if !self.seen.contains(&frame.id) => {
                self.remember(frame.id.clone());
                match self.keys.open(&frame) {
                    Ok(clip) => {
                        self.supersede(clip.ts);
                        self.apply(clip);
                    }
                    Err(error) => log(format!("忽略一条消息：{error:#}")),
                }
            }
            "file" | "image" => match self.keys.open_meta(&frame) {
                Ok(meta) => {
                    if frame.t == "image" {
                        self.supersede(meta.ts);
                    }
                    if self.receive {
                        self.queue_download(frame, meta);
                    }
                }
                Err(error) => log(format!("忽略一个文件：{error:#}")),
            },
            "devices" => match serde_json::from_str::<DeviceList>(text) {
                Ok(list) => {
                    self.devices = list.list.iter().filter_map(|frame| self.open_device(frame)).collect();
                    self.publish_devices();
                    // 中转支持设备列表，告诉其他设备本机已上线。
                    let info = DeviceInfo { name: self.device.clone(), os: OS.into() };
                    match self.keys.hello(&self.id, &info) {
                        Ok(frame) => self.reply = Some(frame),
                        Err(error) => log(format!("无法发送本机信息：{error:#}")),
                    }
                }
                Err(_) => log("忽略无法识别的消息"),
            },
            "device" => match serde_json::from_str::<DeviceFrame>(text) {
                Ok(frame) => {
                    if let Some(device) = self.open_device(&frame) {
                        self.devices.retain(|known| known.id != device.id);
                        self.devices.push(device);
                        self.publish_devices();
                    }
                }
                Err(_) => log("忽略无法识别的消息"),
            },
            _ => {}
        }
    }

    /// 本机的信息和解不开的信息都不列出。
    fn open_device(&self, frame: &DeviceFrame) -> Option<Device> {
        if frame.dev == self.id {
            return None;
        }
        self.keys.open_device(frame).map_err(|error| log(format!("忽略一台设备：{error:#}"))).ok()
    }

    fn publish_devices(&mut self) {
        sort_devices(&mut self.devices);
        (self.notify)(Event::Devices(self.devices.clone()));
    }

    fn queue_download(&mut self, frame: Frame, meta: Meta) {
        let image = frame.t == "image";
        // 图片若不晚于本机最后一次复制，就不覆盖：它可能是补收的，也可能是中转重新发来的。
        let outdated = image && (!self.images || meta.ts <= self.last_change);
        // 很久以前的文件同样只可能是重新发来的；接收记录中已经没有它，会再保存一份。
        let stale = !image && meta.ts.saturating_add(MAX_FILE_AGE) < now_ms();
        if stale {
            return log("忽略一个很久以前的文件");
        }
        // 指定了接收设备的文件，只由它们下载。
        let addressed = meta.to.is_empty() || meta.to.contains(&self.id);
        if meta.from != self.id && !outdated && addressed {
            let clipboard = self.last_change;
            let _ = self.downloads.send(Incoming { id: frame.id, image, meta, clipboard });
        }
    }

    fn apply(&mut self, clip: Clip) {
        if !self.receive {
            return;
        }
        // 不晚于本机最后一次复制的内容不覆盖：它可能是补收的，也可能是中转重新发来的旧内容。
        if clip.ts <= self.last_change {
            return;
        }
        self.unwritten = None;
        if self.last_text.as_deref().is_some_and(|last| same_text(last, &clip.text)) {
            return;
        }
        let bytes = clip.text.len();
        self.accept(Content::Text(clip.text), bytes, clip.dev, clip.ts);
    }

    fn remember(&mut self, id: String) {
        if self.seen.len() >= SEEN_LIMIT {
            self.seen.pop_front();
        }
        self.seen.push_back(id);
    }
}

/// 向中转查询其他设备，供命令行使用。不发送本机信息，所以本机不会因此显示为在线。
pub fn devices(config: &Config) -> Result<Vec<Device>> {
    // 若已安装过则返回 Err，可以忽略。
    let _ = rustls::crypto::ring::default_provider().install_default();
    let keys = Keys::derive(&decode_key(&config.key)?);
    let mut socket = connect(&config.server, &keys.auth)?;
    set_read_timeout(&socket, NETWORK_TIMEOUT)?;
    // 设备列表在补发的内容之前到达，补发的内容又在第一个 pong 之前。
    socket.send(Message::Text("ping".to_string()))?;
    let mut list = None;
    loop {
        match socket.read().context("没有收到中转的应答")? {
            Message::Text(text) if text == "pong" => break,
            Message::Text(text) => {
                if let Ok(found) = serde_json::from_str::<DeviceList>(&text) {
                    if found.t == "devices" && list.is_none() {
                        list = Some(found.list);
                    }
                }
            }
            Message::Close(frame) => bail!("中转关闭了连接：{}", frame.map_or(String::new(), |f| f.to_string())),
            _ => {}
        }
    }
    let _ = socket.close(None);
    let list = list.context("中转不支持设备列表，请先重新部署 Worker")?;
    let mut devices: Vec<Device> = list
        .iter()
        .filter(|frame| frame.dev != config.id)
        .filter_map(|frame| keys.open_device(frame).ok())
        .collect();
    sort_devices(&mut devices);
    Ok(devices)
}

fn is_occupied(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref(), Some(arboard::Error::ClipboardOccupied))
}

/// 有些程序会改写换行符，只差换行符时视为同一内容，避免来回同步。
fn same_text(a: &str, b: &str) -> bool {
    a == b || a.replace("\r\n", "\n") == b.replace("\r\n", "\n")
}

#[cfg(test)]
mod tests {
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use tungstenite::protocol::Role;
    use tungstenite::stream::MaybeTlsStream;

    use super::{connect, same_text, set_read_timeout, Socket, NETWORK_TIMEOUT, TICK};

    /// 没有新消息时，读取须在一个 TICK 左右返回，否则剪贴板的变化会迟迟不被发现。
    fn assert_returns_quickly(socket: &mut Socket) {
        let started = Instant::now();
        assert!(matches!(socket.read(), Err(tungstenite::Error::Io(_))));
        let elapsed = started.elapsed();
        assert!(elapsed >= TICK / 2 && elapsed < TICK + Duration::from_secs(2), "{elapsed:?}");
    }

    #[test]
    fn waiting_for_messages_does_not_hold_up_the_clipboard() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let relay = std::thread::spawn(move || tungstenite::accept(listener.accept().unwrap().0).unwrap());
        let mut socket = connect(&server, "token").unwrap();
        let _relay = relay.join().unwrap();
        assert_returns_quickly(&mut socket);
        assert_returns_quickly(&mut socket);
    }

    #[test]
    fn the_same_applies_to_tls() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        stream.set_read_timeout(Some(NETWORK_TIMEOUT)).unwrap();
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let tls = rustls::ClientConnection::new(Arc::new(config), "localhost".try_into().unwrap()).unwrap();
        let stream = MaybeTlsStream::Rustls(rustls::StreamOwned::new(tls, stream));
        let mut socket = Socket::from_raw_socket(stream, Role::Client, None);
        set_read_timeout(&socket, TICK).unwrap();
        assert_returns_quickly(&mut socket);
    }

    #[test]
    fn line_endings_do_not_count_as_changes() {
        assert!(same_text("a\r\nb", "a\nb"));
        assert!(!same_text("a\nb", "a b"));
    }

    /// 另一个程序占用剪贴板时收到内容。会改写系统剪贴板，所以只在 CI 中执行。
    #[cfg(windows)]
    mod occupied {
        use std::cell::Cell;
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc;

        use super::super::{Engine, Event};
        use crate::clipboard::{tests::Holder, tests::LOCK, Read, SystemClipboard};
        use crate::config::Config;
        use crate::files::ImageStatus;
        use crate::protocol::{now_ms, random_id, Clip};

        /// 占用期间收到 `收到的内容`；占用者可以放入自己的文本。返回最终的剪贴板文本、待发内容的字节数和收到的通知数。
        fn receive_while_occupied(copied: Option<&str>) -> (String, Option<usize>, usize) {
            let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
            SystemClipboard::new().unwrap().write("原来的内容").unwrap();
            let config: Config = serde_json::from_value(serde_json::json!({
                "server": "http://127.0.0.1:9",
                "key": "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
                "device": "test",
                "id": random_id().unwrap(),
            }))
            .unwrap();
            let (stop, status) = (AtomicBool::new(false), ImageStatus::default());
            let received = Cell::new(0);
            let notify = |event: Event| {
                if matches!(event, Event::Received { .. }) {
                    received.set(received.get() + 1);
                }
            };
            let (downloads, _downloads) = mpsc::channel();
            let (uploads, _uploads) = mpsc::channel();
            let (_results, outcomes) = mpsc::channel();
            let mut engine =
                Engine::new(&config, &stop, &notify, downloads, uploads, &status, outcomes).unwrap();

            let holder = Holder::new(copied);
            let clip = Clip { ts: now_ms(), dev: "other".into(), text: "收到的内容".into() };
            let (_, frame) = engine.keys.seal(&clip).unwrap();
            engine.handle(&frame);
            engine.check_clipboard().unwrap();
            assert!(engine.unwritten.is_some());
            assert_eq!(received.get(), 0);

            drop(holder);
            for _ in 0..3 {
                engine.check_clipboard().unwrap();
            }
            assert!(engine.unwritten.is_none());
            let Ok(Read::Text(text)) = SystemClipboard::new().unwrap().read(false) else { panic!("没有文本") };
            (text, engine.pending.as_ref().map(|pending| pending.bytes), received.get())
        }

        #[test]
        #[ignore]
        fn received_text_is_written_later() {
            assert_eq!(receive_while_occupied(None), ("收到的内容".into(), None, 1));
        }

        #[test]
        #[ignore]
        fn a_newer_local_copy_wins() {
            assert_eq!(receive_while_occupied(Some("local")), ("local".into(), Some(5), 0));
        }
    }
}
