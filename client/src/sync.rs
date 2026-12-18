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
use crate::files::{self, Incoming, Outcome};
use crate::log::log;
use crate::protocol::{decode_key, now_ms, Clip, Frame, Keys, Meta};

const TICK: Duration = Duration::from_millis(400);
const NETWORK_TIMEOUT: Duration = Duration::from_secs(15);
const PING_EVERY: Duration = Duration::from_secs(25);
const DEAD_AFTER: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const SEEN_LIMIT: usize = 64;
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
    File(files::Event),
}

struct Pending {
    id: String,
    frame: String,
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
    uploads: Sender<Image>,
    outcomes: Receiver<Outcome>,
    seen: VecDeque<String>,
    /// 尚未得到中转确认的内容；断线重连后会重发。
    pending: Option<Pending>,
}

/// 持续运行，直到 `stop` 变为真；只在无法恢复时返回错误。
pub fn run(config: &Config, stop: &AtomicBool, notify: &dyn Fn(Event)) -> Result<()> {
    // 若已安装过则返回 Err，可以忽略。
    let _ = rustls::crypto::ring::default_provider().install_default();

    let (downloads, incoming) = mpsc::channel();
    let (uploads, images) = mpsc::channel();
    let (results, outcomes) = mpsc::channel();
    let engine = Engine::new(config, stop, notify, downloads, uploads, outcomes)?;
    std::thread::scope(|scope| {
        let image_results = results.clone();
        scope.spawn(move || files::receive_all(config, incoming, results, stop));
        scope.spawn(move || files::send_images(config, images, image_results));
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
                    if started.elapsed() > DEAD_AFTER {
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
    // 克隆的句柄指向同一个套接字，握手后用它改短读超时。
    let control = stream.try_clone()?;
    let (socket, _) =
        tungstenite::client_tls(request, stream).map_err(|e| anyhow!("握手失败：{e}"))?;
    control.set_read_timeout(Some(TICK))?;
    Ok(socket)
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
        uploads: Sender<Image>,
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
            outcomes,
            seen: VecDeque::new(),
            pending: None,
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
        let mut sent = String::new();
        let mut last_received = Instant::now();
        let mut last_ping = Instant::now();
        loop {
            if self.stopped() {
                return End::Stopped;
            }
            self.collect_outcomes();
            if let Err(error) = self.poll_clipboard() {
                return End::Fatal(error);
            }
            if let Some(pending) = self.pending.as_ref().filter(|p| p.id != sent) {
                if let Err(error) = socket.send(Message::Text(pending.frame.clone())) {
                    return End::Disconnected(error.to_string());
                }
                sent.clone_from(&pending.id);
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
                    if text != "pong" {
                        self.handle(&text);
                    }
                }
                Ok(Message::Close(frame)) => {
                    let reason = frame.map_or("对端关闭".to_string(), |f| f.to_string());
                    return End::Disconnected(reason);
                }
                Ok(_) => last_received = Instant::now(),
                // 读超时：没有新消息，继续循环。
                Err(tungstenite::Error::Io(error))
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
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
            self.poll_clipboard()?;
            std::thread::sleep(TICK);
        }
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
                    Read::Unchanged | Read::Nothing => return Ok(()),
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

        let clip = Clip { ts: now_ms(), dev: self.device.clone(), text };
        if self.send {
            match self.keys.seal(&clip) {
                Ok((id, frame)) => {
                    let bytes = clip.text.len();
                    log(format!("发送 {bytes} 字节"));
                    (self.notify)(Event::Sent { bytes, image: false });
                    self.remember(id.clone());
                    self.pending = Some(Pending { id, frame });
                }
                Err(error) => log(format!("未发送：{error:#}")),
            }
        }
        self.last_change = clip.ts;
        self.last_text = Some(clip.text);
        self.last_image = None;
        Ok(())
    }

    fn offer_image(&mut self, image: Image) {
        let fingerprint = Some(image.fingerprint());
        if self.last_image == fingerprint {
            return;
        }
        self.last_image = fingerprint;
        self.last_text = None;
        self.last_change = now_ms();
        if self.send {
            let _ = self.uploads.send(image);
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
        if self.last_image == Some(image.fingerprint()) {
            return;
        }
        match self.clipboard.write_image(&image) {
            Ok(fingerprint) => {
                log(format!("收到图片（{bytes} 字节），来自 {}", meta.dev));
                (self.notify)(Event::Received { bytes, image: true, device: meta.dev });
                self.last_change = meta.ts;
                self.last_image = Some(fingerprint);
                self.last_text = None;
                self.pending = None;
            }
            Err(error) => log(format!("无法写入剪贴板：{error:#}")),
        }
    }

    fn handle(&mut self, text: &str) {
        let Ok(frame) = serde_json::from_str::<Frame>(text) else {
            return log("忽略无法识别的消息");
        };
        match frame.t.as_str() {
            "ack" => {
                if self.pending.as_ref().is_some_and(|p| p.id == frame.id) {
                    self.pending = None;
                }
            }
            "clip" if !self.seen.contains(&frame.id) => {
                self.remember(frame.id.clone());
                match self.keys.open(&frame) {
                    Ok(clip) => self.apply(clip, frame.replay),
                    Err(error) => log(format!("忽略一条消息：{error:#}")),
                }
            }
            "file" | "image" if self.receive => match self.keys.open_meta(&frame) {
                Ok(meta) => self.queue_download(frame, meta),
                Err(error) => log(format!("忽略一个文件：{error:#}")),
            },
            _ => {}
        }
    }

    fn queue_download(&mut self, frame: Frame, meta: Meta) {
        let image = frame.t == "image";
        // 补收的图片若早于本机最后一次复制，就不覆盖。
        let outdated = image && (!self.images || (frame.replay && meta.ts <= self.last_change));
        if meta.from != self.id && !outdated {
            let clipboard = self.last_change;
            let _ = self.downloads.send(Incoming { id: frame.id, image, meta, clipboard });
        }
    }

    fn apply(&mut self, clip: Clip, replay: bool) {
        if !self.receive {
            return;
        }
        // 补收的内容若早于本机最后一次复制，就不覆盖。
        if replay && clip.ts <= self.last_change {
            return;
        }
        if self.last_text.as_deref().is_some_and(|last| same_text(last, &clip.text)) {
            return;
        }
        match self.clipboard.write(&clip.text) {
            Ok(()) => {
                let bytes = clip.text.len();
                log(format!("收到 {bytes} 字节，来自 {}", clip.dev));
                (self.notify)(Event::Received { bytes, image: false, device: clip.dev });
                self.last_change = clip.ts;
                self.last_text = Some(clip.text);
                self.last_image = None;
                // 更新的内容已到，旧的待发内容不必再发。
                self.pending = None;
            }
            Err(error) => log(format!("无法写入剪贴板：{error}")),
        }
    }

    fn remember(&mut self, id: String) {
        if self.seen.len() >= SEEN_LIMIT {
            self.seen.pop_front();
        }
        self.seen.push_back(id);
    }
}

/// 有些程序会改写换行符，只差换行符时视为同一内容，避免来回同步。
fn same_text(a: &str, b: &str) -> bool {
    a == b || a.replace("\r\n", "\n") == b.replace("\r\n", "\n")
}


#[cfg(test)]
mod tests {
    use super::same_text;

    #[test]
    fn line_endings_do_not_count_as_changes() {
        assert!(same_text("a\r\nb", "a\nb"));
        assert!(!same_text("a\nb", "a b"));
    }
}
