//! 文件和图片传输：分块加密后经 HTTP 上传到中转，再由中转通知其他设备下载。

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::json;
use ureq::Agent;

use crate::clipboard::Image;
use crate::config::{config_dir, Config};
use crate::log::log;
use crate::protocol::{
    chunk_count, decode_key, is_direction_mark, now_ms, random_id, Keys, Meta, CHUNK, MAX_FILE,
};

const TIMEOUT: Duration = Duration::from_secs(120);
const ATTEMPTS: u32 = 4;
/// 图片因网络问题没有发出时，隔这么久再试；每次加倍，直到上限。
const IMAGE_RETRY: Duration = Duration::from_secs(5);
const MAX_IMAGE_RETRY: Duration = Duration::from_secs(60);
/// 记住最近收到的这么多个文件，重连时不会重复下载。
const HISTORY: usize = 200;
const PART_SUFFIX: &str = ".clipsync-part";

/// 供界面显示的文件传输进展。
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Progress { name: String, sending: bool, percent: u8 },
    Sent { name: String, bytes: u64 },
    Received { path: PathBuf, bytes: u64, device: String },
    Failed { name: String, sending: bool, reason: String },
}

/// 中转通知的一个待下载项目。
pub struct Incoming {
    pub id: String,
    pub image: bool,
    pub meta: Meta,
    /// 收到通知时本机剪贴板的版本；下载期间若有变化，就不再覆盖它。
    pub clipboard: u64,
}

/// 后台传输线程交还给同步主循环的结果。
pub enum Outcome {
    File(Event),
    ImageSent { bytes: usize },
    ImageReceived { image: Image, bytes: usize, meta: Meta, clipboard: u64 },
}

/// 同步主循环告诉图片发送线程的情况。
#[derive(Default)]
pub struct ImageStatus {
    /// 已连接，并且已处理完中转补发的内容。
    pub online: AtomicBool,
    /// 等待发送的图片的复制时间；剪贴板有了更新的内容后为 0。
    pub wanted: AtomicU64,
}

/// 重试也不会成功的错误。
#[derive(Debug)]
struct Rejected(String);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Rejected {}

pub struct Relay {
    agent: Agent,
    server: String,
    device: String,
    id: String,
    keys: Keys,
}

impl Relay {
    pub fn new(config: &Config) -> Result<Self> {
        // 若已安装过则返回 Err，可以忽略。
        let _ = rustls::crypto::ring::default_provider().install_default();
        let agent = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(TIMEOUT))
            .timeout_connect(Some(Duration::from_secs(15)))
            .user_agent(concat!("clipsync/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Ok(Self {
            agent,
            server: config.server.clone(),
            device: config.device.clone(),
            id: config.id.clone(),
            keys: Keys::derive(&decode_key(&config.key)?),
        })
    }

    /// 网络错误和服务器暂时不可用时重试；其他状态码原样返回。
    fn request(&self, method: &str, path: &str, body: &[u8]) -> Result<(u16, Vec<u8>)> {
        let mut attempt = 1;
        loop {
            let error = match self.request_once(method, path, body) {
                Ok((status, _)) if status >= 500 || status == 429 => anyhow!("服务器返回 {status}"),
                Ok(result) => return Ok(result),
                Err(error) => error,
            };
            if attempt == ATTEMPTS {
                return Err(error);
            }
            std::thread::sleep(Duration::from_secs(1 << attempt));
            attempt += 1;
        }
    }

    fn request_once(&self, method: &str, path: &str, body: &[u8]) -> Result<(u16, Vec<u8>)> {
        let url = format!("{}/files/{path}", self.server);
        let auth = format!("Bearer {}", self.keys.auth);
        let mut response = match method {
            "GET" => self.agent.get(&url).header("Authorization", &auth).call()?,
            "PUT" => self.agent.put(&url).header("Authorization", &auth).send(body)?,
            _ => self.agent.post(&url).header("Authorization", &auth).send(body)?,
        };
        let status = response.status().as_u16();
        let data = response.body_mut().with_config().limit(2 * CHUNK as u64).read_to_vec()?;
        Ok((status, data))
    }

    fn upload(&self, method: &str, path: &str, body: &[u8]) -> Result<()> {
        let reason = match self.request(method, path, body)?.0 {
            200..=299 => return Ok(()),
            404 => "中转不支持文件传输，请先重新部署 Worker".to_string(),
            403 => "中转不允许传输文件".to_string(),
            status => format!("中转拒绝了上传（{status}）"),
        };
        bail!(Rejected(reason))
    }

    /// 上传一个文件，`to` 是接收设备的标识，为空表示所有设备。`progress` 的参数是百分比。返回文件大小。
    pub fn send_file(&self, path: &Path, to: &[String], progress: &dyn Fn(u8)) -> Result<u64> {
        let mut file = File::open(path).context("无法打开文件")?;
        let info = file.metadata()?;
        if !info.is_file() {
            bail!("只能发送文件，不能发送文件夹");
        }
        if info.len() > MAX_FILE {
            bail!("文件超过 {} MB 的上限", MAX_FILE / 1_000_000);
        }
        self.send("file", file_name(path), info.len(), now_ms(), to, &mut file, progress, &|| true)?;
        Ok(info.len())
    }

    /// `ts` 是复制图片的时间。上传期间 `wanted` 变为假时放弃。
    fn send_image(&self, png: &[u8], ts: u64, wanted: &dyn Fn() -> bool) -> Result<()> {
        if png.len() as u64 > MAX_FILE {
            bail!(Rejected(format!("图片超过 {} MB 的上限", MAX_FILE / 1_000_000)));
        }
        let size = png.len() as u64;
        self.send("image", "image.png".into(), size, ts, &[], &mut &png[..], &|_| {}, wanted)
    }

    #[allow(clippy::too_many_arguments)]
    fn send(
        &self,
        kind: &str,
        name: String,
        size: u64,
        ts: u64,
        to: &[String],
        data: &mut dyn Read,
        progress: &dyn Fn(u8),
        wanted: &dyn Fn() -> bool,
    ) -> Result<()> {
        let id = random_id()?;
        let count = chunk_count(size);
        let mut buffer = vec![0; CHUNK];
        for index in 0..count {
            progress(percent(index, count));
            let length = (size - index * CHUNK as u64).min(CHUNK as u64) as usize;
            data.read_exact(&mut buffer[..length]).context("读取文件时出错，它可能刚被修改")?;
            let sealed = self.keys.seal_bytes(&chunk_label(&id, index, count), &buffer[..length])?;
            self.upload("PUT", &format!("{id}/{index}"), &sealed)?;
            if !wanted() {
                bail!(Rejected("剪贴板已有更新的内容".into()));
            }
        }
        let meta = Meta { ts, dev: self.device.clone(), from: self.id.clone(), name, size, to: to.to_vec() };
        let (n, c) = self.keys.seal_meta(&id, &meta)?;
        let info = json!({ "t": kind, "n": n, "c": c, "chunks": count });
        self.upload("POST", &id, info.to_string().as_bytes())
    }

    /// 把内容逐块写入 `output`。`stop` 变为真时中止并返回 false。
    fn download(
        &self,
        item: &Incoming,
        output: &mut dyn Write,
        stop: &AtomicBool,
        progress: &dyn Fn(u8),
    ) -> Result<bool> {
        if item.meta.size > MAX_FILE {
            bail!("超过 {} MB 的上限", MAX_FILE / 1_000_000);
        }
        let count = chunk_count(item.meta.size);
        let mut received = 0;
        for index in 0..count {
            if stop.load(Ordering::Relaxed) {
                return Ok(false);
            }
            progress(percent(index, count));
            let (status, sealed) = self.request("GET", &format!("{}/{index}", item.id), &[])?;
            match status {
                200 => {}
                404 => bail!("已过期或被更新的内容取代"),
                _ => bail!("中转拒绝了下载（{status}）"),
            }
            let plain = self.keys.open_bytes(&chunk_label(&item.id, index, count), &sealed)?;
            received += plain.len() as u64;
            output.write_all(&plain).context("无法写入")?;
        }
        if received != item.meta.size {
            bail!("内容不完整");
        }
        Ok(true)
    }
}

/// 把序号和总块数纳入校验，中转无法调换、删减或拼接各块。
fn chunk_label(id: &str, index: u64, count: u64) -> String {
    format!("{id}/{index}/{count}")
}

fn percent(done: u64, total: u64) -> u8 {
    (done * 100 / total.max(1)) as u8
}

pub fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| "file".into(), |name| name.to_string_lossy().into_owned())
}

/// 接收线程：依次下载中转通知的项目，直到通道关闭或 `stop` 变为真。
pub fn receive_all(
    config: &Config,
    items: Receiver<Incoming>,
    outcomes: Sender<Outcome>,
    stop: &AtomicBool,
) {
    let relay = match Relay::new(config) {
        Ok(relay) => relay,
        Err(error) => return log(format!("无法接收文件：{error:#}")),
    };
    let mut history = History::load();
    for item in items {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if history.contains(&item.id) {
            continue;
        }
        let id = item.id.clone();
        let outcome = if item.image {
            receive_image(&relay, item, stop)
        } else {
            receive_file(config, &relay, &item, stop, &outcomes)
        };
        // 失败的项目不记录，重连后中转会再次通知，届时重试。
        let finished = matches!(
            outcome,
            Some(Outcome::ImageReceived { .. } | Outcome::File(Event::Received { .. }))
        );
        if finished {
            history.add(id);
        }
        if let Some(outcome) = outcome {
            let _ = outcomes.send(outcome);
        }
    }
}

fn receive_image(relay: &Relay, item: Incoming, stop: &AtomicBool) -> Option<Outcome> {
    let mut data = Vec::new();
    let result = relay.download(&item, &mut data, stop, &|_| {}).and_then(|complete| {
        complete.then(|| Image::decode(&data)).transpose()
    });
    match result {
        Ok(image) => Some(Outcome::ImageReceived {
            image: image?,
            bytes: data.len(),
            meta: item.meta,
            clipboard: item.clipboard,
        }),
        Err(error) => {
            log(format!("未能接收图片：{error:#}"));
            None
        }
    }
}

fn receive_file(
    config: &Config,
    relay: &Relay,
    item: &Incoming,
    stop: &AtomicBool,
    outcomes: &Sender<Outcome>,
) -> Option<Outcome> {
    let name = safe_name(&item.meta.name);
    let progress = |percent| {
        let event = Event::Progress { name: name.clone(), sending: false, percent };
        let _ = outcomes.send(Outcome::File(event));
    };
    let result = (|| -> Result<Option<PathBuf>> {
        let folder = config.folder()?;
        fs::create_dir_all(&folder)
            .with_context(|| format!("无法创建文件夹 {}", folder.display()))?;
        let part = folder.join(format!(".{}{PART_SUFFIX}", item.id));
        let saved = (|| -> Result<Option<PathBuf>> {
            let mut file = File::create(&part).context("无法写入")?;
            if !relay.download(item, &mut file, stop, &progress)? {
                return Ok(None);
            }
            drop(file);
            let path = reserve(&folder, &name)?;
            if let Err(error) = fs::rename(&part, &path) {
                let _ = fs::remove_file(&path);
                return Err(error).context("无法保存");
            }
            mark_downloaded(&path);
            Ok(Some(path))
        })();
        if !matches!(saved, Ok(Some(_))) {
            let _ = fs::remove_file(&part);
        }
        saved
    })();
    match result {
        Ok(path) => {
            let path = path?;
            log(format!("收到文件（{} 字节），来自 {}", item.meta.size, item.meta.dev));
            let device = item.meta.dev.clone();
            Some(Outcome::File(Event::Received { path, bytes: item.meta.size, device }))
        }
        Err(error) => {
            let reason = format!("{error:#}");
            log(format!("未能接收文件：{reason}"));
            Some(Outcome::File(Event::Failed { name, sending: false, reason }))
        }
    }
}

/// 图片发送线程：只发送最新的一张。离线或网络出错时保留，恢复后再发，除非剪贴板又有了更新的内容。
pub fn send_images(
    config: &Config,
    images: Receiver<(Image, u64)>,
    status: &ImageStatus,
    outcomes: Sender<Outcome>,
) {
    let relay = match Relay::new(config) {
        Ok(relay) => relay,
        Err(error) => return log(format!("无法发送图片：{error:#}")),
    };
    let mut waiting: Option<(Vec<u8>, u64)> = None;
    let mut retry_at = Instant::now();
    let mut pause = IMAGE_RETRY;
    loop {
        let next = match waiting {
            Some(_) => images.recv_timeout(Duration::from_millis(200)),
            None => images.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match next {
            Ok(image) => {
                let (image, ts) = images.try_iter().last().unwrap_or(image);
                waiting = match image.encode() {
                    Ok(png) => Some((png, ts)),
                    Err(error) => {
                        log(format!("未发送图片：{error:#}"));
                        None
                    }
                };
                retry_at = Instant::now();
                pause = IMAGE_RETRY;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }

        let Some((png, ts)) = &waiting else { continue };
        let wanted = || status.wanted.load(Ordering::Relaxed) == *ts;
        if !wanted() {
            waiting = None;
            continue;
        }
        if !status.online.load(Ordering::Relaxed) || Instant::now() < retry_at {
            continue;
        }
        match relay.send_image(png, *ts, &wanted) {
            Ok(()) => {
                log(format!("发送图片（{} 字节）", png.len()));
                let _ = outcomes.send(Outcome::ImageSent { bytes: png.len() });
                waiting = None;
            }
            Err(error) if error.is::<Rejected>() => {
                log(format!("未发送图片：{error}"));
                waiting = None;
            }
            Err(error) => {
                log(format!("图片暂时没有发出，稍后重试：{error:#}"));
                retry_at = Instant::now() + pause;
                pause = (pause * 2).min(MAX_IMAGE_RETRY);
            }
        }
    }
}

/// 在文件夹中占用一个不重名的位置，重名时依次加 (1)、(2)……
fn reserve(folder: &Path, name: &str) -> Result<PathBuf> {
    let (stem, extension) = split_extension(name);
    for number in 0..10_000 {
        let candidate = match number {
            0 => folder.join(name),
            _ => folder.join(format!("{stem} ({number}){extension}")),
        };
        match File::create_new(&candidate) {
            Ok(_) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("无法保存"),
        }
    }
    bail!("重名的文件太多")
}

/// 标记为来自其他电脑，与浏览器下载的文件一样：打开其中的程序或文档之前，Windows 会先提醒。
/// 文件系统不支持这种标记时（例如 exFAT 的 U 盘）就没有。
#[cfg(windows)]
fn mark_downloaded(path: &Path) {
    let mut stream = path.as_os_str().to_os_string();
    stream.push(":Zone.Identifier");
    let _ = fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n");
}

#[cfg(not(windows))]
fn mark_downloaded(_path: &Path) {}

/// 拆成主名和扩展名，后者包含点号。
fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    }
}

/// 对方提供的文件名不可信：去掉路径，并替换各系统不允许的字符和保留名。
fn safe_name(name: &str) -> String {
    const MAX_BYTES: usize = 180;
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = base
        .chars()
        .map(|c| if c.is_control() || is_direction_mark(c) || r#"<>:"|?*"#.contains(c) { '_' } else { c })
        .collect();
    // Windows 会忽略结尾的点和空格。
    let clean = clean.trim_start().trim_end_matches(['.', ' ']);
    if clean.is_empty() {
        return "file".into();
    }

    let (stem, extension) = split_extension(clean);
    let extension = if extension.len() > 20 { "" } else { extension };
    let stem = if extension.is_empty() { clean } else { stem };
    let mut end = stem.len().min(MAX_BYTES - extension.len());
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    let stem = &stem[..end];

    let device = clean.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let reserved = matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (device.len() == 4
            && (device.starts_with("COM") || device.starts_with("LPT"))
            && device.ends_with(|c: char| c.is_ascii_digit()));
    format!("{}{stem}{extension}", if reserved { "_" } else { "" })
}

/// 最近收到的项目 ID，保存在配置目录中。
struct History {
    path: Option<PathBuf>,
    ids: VecDeque<String>,
}

impl History {
    fn load() -> Self {
        let path = config_dir().ok().map(|dir| dir.join("received.txt"));
        let text = path.as_ref().and_then(|path| fs::read_to_string(path).ok()).unwrap_or_default();
        Self { path, ids: text.lines().map(str::to_string).collect() }
    }

    fn contains(&self, id: &str) -> bool {
        self.ids.iter().any(|known| known == id)
    }

    fn add(&mut self, id: String) {
        self.ids.push_back(id);
        while self.ids.len() > HISTORY {
            self.ids.pop_front();
        }
        if let Some(path) = &self.path {
            let text: String = self.ids.iter().flat_map(|id| [id, "\n"]).collect();
            if let Err(error) = fs::write(path, text) {
                log(format!("无法保存接收记录：{error}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_names_safe() {
        assert_eq!(safe_name("报告 v1.2.pdf"), "报告 v1.2.pdf");
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name(r"C:\Windows\a.exe"), "a.exe");
        assert_eq!(safe_name("a<b>:\"|?*\n.txt"), "a_b_______.txt");
        assert_eq!(safe_name("name. . "), "name");
        assert_eq!(safe_name(".."), "file");
        assert_eq!(safe_name(""), "file");
        assert_eq!(safe_name("con.txt"), "_con.txt");
        assert_eq!(safe_name("COM1"), "_COM1");
        assert_eq!(safe_name("console.txt"), "console.txt");
        // 不让文件名显示成别的样子。
        assert_eq!(safe_name("photo\u{202E}gpj.exe"), "photo_gpj.exe");
        let long = safe_name(&format!("{}.txt", "长".repeat(200)));
        assert!(long.len() <= 180 && long.ends_with("长.txt"));
    }

    #[cfg(windows)]
    #[test]
    fn received_files_are_marked_as_downloaded() {
        let path = std::env::temp_dir().join(format!("clipsync-mark-{}.txt", random_id().unwrap()));
        fs::write(&path, "x").unwrap();
        mark_downloaded(&path);
        let mark = fs::read_to_string(format!("{}:Zone.Identifier", path.display()));
        fs::remove_file(&path).unwrap();
        assert!(mark.unwrap().contains("ZoneId=3"));
    }

    #[test]
    fn avoids_overwriting() {
        let folder = std::env::temp_dir().join(format!("clipsync-test-{}", random_id().unwrap()));
        fs::create_dir_all(&folder).unwrap();
        let names: Vec<String> =
            (0..3).map(|_| file_name(&reserve(&folder, "a.tar.gz").unwrap())).collect();
        fs::remove_dir_all(&folder).unwrap();
        assert_eq!(names, ["a.tar.gz", "a.tar (1).gz", "a.tar (2).gz"]);
    }
}
