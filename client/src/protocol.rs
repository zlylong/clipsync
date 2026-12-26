//! 加密与消息格式。Android 端的 `Protocol.kt` 必须与这里保持一致，
//! 两边的单元测试使用同一组向量（由浏览器 WebCrypto 生成）。

use std::time::{SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{anyhow, bail, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 与 Worker 的 MAX_FRAME 一致。
pub const MAX_FRAME: usize = 1_000_000;
/// 单个文件的上限，取 Cloudflare 免费和 Pro 套餐的请求体上限。
pub const MAX_FILE: u64 = 100_000_000;
/// 文件每块的明文大小。
pub const CHUNK: usize = 1024 * 1024;
/// 本机的系统，随设备信息发送。
pub const OS: &str = if cfg!(windows) { "windows" } else { "linux" };

#[derive(Debug, Serialize, Deserialize)]
pub struct Frame {
    pub t: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub n: String,
    #[serde(default)]
    pub c: String,
    #[serde(default, skip_serializing)]
    pub replay: bool,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    /// 复制发生的时间（Unix 毫秒）。
    pub ts: u64,
    /// 来源设备名。
    pub dev: String,
    pub text: String,
}

/// 随文件或图片一起加密的信息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub ts: u64,
    /// 来源设备名。
    pub dev: String,
    /// 来源设备的随机标识，用来忽略自己发出的内容。
    pub from: String,
    pub name: String,
    pub size: u64,
    /// 接收设备的标识；为空表示所有设备。旧版本不认识这一项，总是接收。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to: Vec<String>,
}

/// 随设备信息一起加密的内容。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub name: String,
    /// windows、linux 或 android。
    #[serde(default)]
    pub os: String,
}

/// 中转转发的一台设备的信息。
#[derive(Debug, Deserialize)]
pub struct DeviceFrame {
    /// 设备的随机标识，即文件信息中的 `from`。
    pub dev: String,
    pub n: String,
    pub c: String,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub seen: u64,
}

/// 连接后中转先发来的已知设备列表。
#[derive(Debug, Deserialize)]
pub struct DeviceList {
    pub t: String,
    #[serde(default)]
    pub list: Vec<DeviceFrame>,
}

/// 一台其他设备。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub os: String,
    pub online: bool,
    /// 最后在线的时间（Unix 毫秒）；在线时是这次上线的时间。
    pub seen: u64,
}

/// 设备名称在界面中最多显示这么多个字符。
pub const MAX_DEVICE_NAME: usize = 40;

pub struct Keys {
    /// 连接中转时使用的令牌；无法由它反推出加密密钥。
    pub auth: String,
    /// 房间 ID，可用于 Worker 的 ALLOWED_ROOMS。
    pub room: String,
    cipher: Aes256Gcm,
}

impl Keys {
    pub fn derive(key: &[u8; 32]) -> Self {
        let hk = Hkdf::<Sha256>::new(Some(b"clipsync/v1".as_slice()), key);
        let expand = |info: &[u8]| {
            let mut out = [0u8; 32];
            hk.expand(info, &mut out).expect("32 is a valid HKDF output length");
            out
        };
        let auth = URL_SAFE_NO_PAD.encode(expand(b"auth"));
        let room = hex(&Sha256::digest(auth.as_bytes()));
        let cipher = Aes256Gcm::new_from_slice(&expand(b"enc")).expect("32-byte AES key");
        Self { auth, room, cipher }
    }

    /// 加密一条内容，返回消息 ID 和可直接发送的 JSON 帧。
    pub fn seal(&self, clip: &Clip) -> Result<(String, String)> {
        let id = random_id()?;
        let nonce = random::<12>()?;
        let plain = serde_json::to_vec(clip)?;
        let sealed = self.encrypt(&id, &nonce, &plain)?;
        let frame = serde_json::to_string(&Frame {
            t: "clip".into(),
            id: id.clone(),
            n: URL_SAFE_NO_PAD.encode(nonce),
            c: URL_SAFE_NO_PAD.encode(sealed),
            replay: false,
        })?;
        if frame.len() > MAX_FRAME {
            bail!("内容过大（加密后 {} 字节，上限 {MAX_FRAME}）", frame.len());
        }
        Ok((id, frame))
    }

    pub fn open(&self, frame: &Frame) -> Result<Clip> {
        let mut clip: Clip = serde_json::from_slice(&self.open_frame(&frame.id, frame)?)?;
        clip.dev = clean_name(&clip.dev);
        Ok(clip)
    }

    /// 本机的信息，连接中转后发送。名称等内容加密，中转只看到随机标识。
    pub fn hello(&self, dev: &str, info: &DeviceInfo) -> Result<String> {
        let nonce = random::<12>()?;
        let sealed = self.encrypt(&device_label(dev), &nonce, &serde_json::to_vec(info)?)?;
        let frame = serde_json::json!({
            "t": "hello",
            "dev": dev,
            "n": URL_SAFE_NO_PAD.encode(nonce),
            "c": URL_SAFE_NO_PAD.encode(sealed),
        });
        Ok(frame.to_string())
    }

    pub fn open_device(&self, frame: &DeviceFrame) -> Result<Device> {
        let plain = self.open_parts(&device_label(&frame.dev), &frame.n, &frame.c)?;
        let info: DeviceInfo = serde_json::from_slice(&plain)?;
        let name = clean_name(&info.name);
        Ok(Device { id: frame.dev.clone(), name, os: info.os, online: frame.online, seen: frame.seen })
    }

    /// 加密文件信息，返回 base64url 编码的 nonce 和密文。
    pub fn seal_meta(&self, id: &str, meta: &Meta) -> Result<(String, String)> {
        let nonce = random::<12>()?;
        let sealed = self.encrypt(&meta_label(id), &nonce, &serde_json::to_vec(meta)?)?;
        Ok((URL_SAFE_NO_PAD.encode(nonce), URL_SAFE_NO_PAD.encode(sealed)))
    }

    pub fn open_meta(&self, frame: &Frame) -> Result<Meta> {
        let mut meta: Meta = serde_json::from_slice(&self.open_frame(&meta_label(&frame.id), frame)?)?;
        meta.dev = clean_name(&meta.dev);
        Ok(meta)
    }

    /// 加密一块数据，nonce 放在密文之前。`label` 说明它的用途和位置，解密时必须相同。
    pub fn seal_bytes(&self, label: &str, plain: &[u8]) -> Result<Vec<u8>> {
        let nonce = random::<12>()?;
        let mut out = nonce.to_vec();
        out.extend(self.encrypt(label, &nonce, plain)?);
        Ok(out)
    }

    pub fn open_bytes(&self, label: &str, sealed: &[u8]) -> Result<Vec<u8>> {
        let (nonce, sealed) = sealed.split_at_checked(12).ok_or_else(|| anyhow!("数据不完整"))?;
        self.decrypt(label, nonce, sealed)
    }

    fn open_frame(&self, label: &str, frame: &Frame) -> Result<Vec<u8>> {
        self.open_parts(label, &frame.n, &frame.c)
    }

    fn open_parts(&self, label: &str, n: &str, c: &str) -> Result<Vec<u8>> {
        let nonce = URL_SAFE_NO_PAD.decode(n)?;
        if nonce.len() != 12 {
            bail!("nonce 长度错误");
        }
        self.decrypt(label, &nonce, &URL_SAFE_NO_PAD.decode(c)?)
    }

    fn decrypt(&self, label: &str, nonce: &[u8], sealed: &[u8]) -> Result<Vec<u8>> {
        let payload = Payload { msg: sealed, aad: label.as_bytes() };
        self.cipher.decrypt(Nonce::from_slice(nonce), payload).map_err(|_| anyhow!("解密失败"))
    }

    fn encrypt(&self, label: &str, nonce: &[u8; 12], plain: &[u8]) -> Result<Vec<u8>> {
        let payload = Payload { msg: plain, aad: label.as_bytes() };
        self.cipher
            .encrypt(Nonce::from_slice(nonce), payload)
            .map_err(|_| anyhow!("加密失败"))
    }
}

fn meta_label(id: &str) -> String {
    format!("{id}/meta")
}

/// 把设备标识纳入校验，中转无法把一台设备的名称换给另一台。
fn device_label(dev: &str) -> String {
    format!("{dev}/device")
}

/// 其他设备提供的名称会出现在界面、通知、日志和终端中：去掉控制字符，并限制长度。
pub fn clean_name(name: &str) -> String {
    let visible: String = name.chars().filter(|c| !c.is_control() && !is_direction_mark(*c)).collect();
    visible.trim().chars().take(MAX_DEVICE_NAME).collect()
}

/// 改变文字方向的不可见字符。它能让名称显示得与实际不同，例如把“gpj.exe”显示成“exe.jpg”。
pub fn is_direction_mark(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// 在线的在前，再按名称排列。
pub fn sort_devices(devices: &mut [Device]) {
    devices.sort_by(|a, b| b.online.cmp(&a.online).then_with(|| a.name.cmp(&b.name)));
}

/// 按名称（不区分英文大小写）或标识找到设备，返回它们的标识。
pub fn resolve_devices(devices: &[Device], names: &[&str]) -> Result<Vec<String>> {
    names
        .iter()
        .map(|name| {
            let name = name.trim();
            let by_id: Vec<&Device> = devices.iter().filter(|device| device.id == name).collect();
            let found = if by_id.is_empty() {
                devices.iter().filter(|device| device.name.to_lowercase() == name.to_lowercase()).collect()
            } else {
                by_id
            };
            match found.as_slice() {
                [device] => Ok(device.id.clone()),
                [] => bail!("没有名为“{name}”的设备，可以用 clipsync devices 查看"),
                several => {
                    let ids: Vec<&str> = several.iter().map(|device| device.id.as_str()).collect();
                    bail!("有 {} 台设备名为“{name}”，请改用设备标识：{}", ids.len(), ids.join("、"))
                }
            }
        })
        .collect()
}

pub fn chunk_count(size: u64) -> u64 {
    size.div_ceil(CHUNK as u64)
}

pub fn random_id() -> Result<String> {
    Ok(hex(&random::<16>()?))
}

/// 消息和文件的 ID 是 32 位小写十六进制数。它会用在下载地址和临时文件名中，所以收到时要检查。
pub fn is_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut out = [0u8; N];
    getrandom::getrandom(&mut out).map_err(|e| anyhow!("无法获取系统随机数：{e}"))?;
    Ok(out)
}

pub fn encode_key(key: &[u8; 32]) -> String {
    URL_SAFE_NO_PAD.encode(key)
}

pub fn decode_key(text: &str) -> Result<[u8; 32]> {
    URL_SAFE_NO_PAD
        .decode(text.trim())
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| anyhow!("密钥格式错误"))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    const ID: &str = "00112233445566778899aabbccddeeff";
    const NONCE: &str = "ZGVmZ2hpamtsbW5v";
    const PLAIN: &str = r#"{"ts":1700000000000,"dev":"测试","text":"hello 剪贴板"}"#;
    const SEALED: &str = "-QLukAwTFBKgMbpW4XMSGs_IYLbi_pwjfrduF06n64SSGElAw9pdxHGk4HcX_W5x2RD9iaoQnWJ_Ou60U0Zww3jww3jsnl0Z8nrKIg";

    fn keys() -> Keys {
        Keys::derive(&decode_key(KEY).unwrap())
    }

    #[test]
    fn derivation_matches_vector() {
        assert_eq!(keys().auth, "gLFSXeenbNQeyJts9Xu6f-iixaD_QdQxa3XZCLmUPU8");
        assert_eq!(
            keys().room,
            "9fafde7b003d78daf4052e116fff22dc4c2ff7a22afbf258924fac1bb4e81ad9"
        );
    }

    #[test]
    fn encryption_matches_vector() {
        let nonce: [u8; 12] = URL_SAFE_NO_PAD.decode(NONCE).unwrap().try_into().unwrap();
        let sealed = keys().encrypt(ID, &nonce, PLAIN.as_bytes()).unwrap();
        assert_eq!(URL_SAFE_NO_PAD.encode(sealed), SEALED);
    }

    #[test]
    fn opens_vector_and_rejects_tampering() {
        let text =
            format!(r#"{{"t":"clip","id":"{ID}","n":"{NONCE}","c":"{SEALED}","replay":true}}"#);
        let mut frame: Frame = serde_json::from_str(&text).unwrap();
        assert!(frame.replay);
        let clip = keys().open(&frame).unwrap();
        assert_eq!(clip.ts, 1_700_000_000_000);
        assert_eq!(clip.text, "hello 剪贴板");
        frame.id = "f".repeat(32);
        assert!(keys().open(&frame).is_err());
    }

    #[test]
    fn seal_round_trips_and_enforces_limit() {
        let clip = Clip { ts: 1, dev: "a".into(), text: "多行\r\n文本".into() };
        let (id, frame) = keys().seal(&clip).unwrap();
        let frame: Frame = serde_json::from_str(&frame).unwrap();
        assert_eq!(frame.id, id);
        assert_eq!(keys().open(&frame).unwrap(), clip);
        assert!(keys().open_meta(&frame).is_err());
        let big = Clip { ts: 1, dev: "a".into(), text: "x".repeat(MAX_FRAME) };
        assert!(keys().seal(&big).is_err());
    }

    /// 向量与 Android 端的 ProtocolTest.kt 相同。
    #[test]
    fn opens_file_vectors() {
        let frame = Frame {
            t: "file".into(),
            id: ID.into(),
            n: NONCE.into(),
            c: "-QLukAwTFBKgMbpW4XMSGs_IYLbi_pwjfrduF06n64SSGElA0c1K3XGk4H4QoDA81dcaQi_BC77AY0ZsZijgQBSiyuRraeiH6YWxCMX1uARbtDRvTKmnE5ZnEeX6iQ".into(),
            replay: false,
        };
        let meta = keys().open_meta(&frame).unwrap();
        assert_eq!((meta.name.as_str(), meta.size, meta.from.as_str()), ("报告.pdf", 5, "ab12"));
        let chunk = URL_SAFE_NO_PAD.decode("ZGVmZ2hpamtsbW5v6kX2j0H1Jldns93UNHx3sJmsHCfV").unwrap();
        assert_eq!(keys().open_bytes(&format!("{ID}/0/1"), &chunk).unwrap(), b"hello");
        assert!(keys().open_bytes(&format!("{ID}/1/2"), &chunk).is_err());
        assert!(keys().open_bytes(ID, &chunk[..5]).is_err());
    }

    #[test]
    fn recognizes_ids() {
        assert!(is_id(ID) && is_id(&random_id().unwrap()));
        for text in ["", "00112233445566778899aabbccddeef", "00112233445566778899AABBCCDDEEFF"] {
            assert!(!is_id(text), "{text}");
        }
        for text in ["../../../../../../../../../../ab", "0011223344556677/899aabbccddeeff"] {
            assert!(text.len() == 32 && !is_id(text), "{text}");
        }
    }

    #[test]
    fn counts_chunks() {
        let chunk = CHUNK as u64;
        assert_eq!([0, 1, chunk, chunk + 1, MAX_FILE].map(chunk_count), [0, 1, 1, 2, 96]);
    }

    /// 与 ProtocolTest.kt 中的 opensDeviceVector 相同。
    const DEVICE_SEALED: &str = "-QL0gkNMBx-y5z_tOey3CNPaP-nioNs0Muk-npJIIVYXrt5n8uiiqtD7zqlB-7Po";

    #[test]
    fn opens_device_vector() {
        let keys = keys();
        let nonce: [u8; 12] = URL_SAFE_NO_PAD.decode(NONCE).unwrap().try_into().unwrap();
        let plain = r#"{"name":"测试","os":"android"}"#;
        let sealed = keys.encrypt(&device_label(ID), &nonce, plain.as_bytes()).unwrap();
        assert_eq!(URL_SAFE_NO_PAD.encode(sealed), DEVICE_SEALED);
        let frame = DeviceFrame { dev: ID.into(), n: NONCE.into(), c: DEVICE_SEALED.into(), online: false, seen: 7 };
        let expected = Device { id: ID.into(), name: "测试".into(), os: "android".into(), online: false, seen: 7 };
        assert_eq!(keys.open_device(&frame).unwrap(), expected);
    }

    fn device(id: &str, name: &str, online: bool) -> Device {
        Device { id: id.into(), name: name.into(), os: OS.into(), online, seen: 1 }
    }

    #[test]
    fn device_information_is_bound_to_the_device() {
        let keys = keys();
        let info = DeviceInfo { name: "  办公室电脑  ".into(), os: "windows".into() };
        let hello: serde_json::Value = serde_json::from_str(&keys.hello(ID, &info).unwrap()).unwrap();
        assert_eq!(hello["t"], "hello");
        assert_eq!(hello["dev"], ID);
        let frame = |dev: &str| DeviceFrame {
            dev: dev.into(),
            n: hello["n"].as_str().unwrap().into(),
            c: hello["c"].as_str().unwrap().into(),
            online: true,
            seen: 5,
        };
        let device = keys.open_device(&frame(ID)).unwrap();
        assert_eq!(device, Device { id: ID.into(), name: "办公室电脑".into(), os: "windows".into(), online: true, seen: 5 });
        // 中转把这份信息说成另一台设备的，无法通过校验。
        assert!(keys.open_device(&frame("ffeeddccbbaa99887766554433221100")).is_err());
    }

    #[test]
    fn names_from_other_devices_are_cleaned() {
        assert_eq!(clean_name("  办公室电脑  "), "办公室电脑");
        assert_eq!(clean_name("a\x1b[31mb\r\nc\u{202E}d"), "a[31mbcd");
        assert_eq!(clean_name(&"长".repeat(100)).chars().count(), MAX_DEVICE_NAME);
        let keys = keys();
        let clip = Clip { ts: 1, dev: format!("电脑\n{}", "x".repeat(100)), text: "t".into() };
        let frame: Frame = serde_json::from_str(&keys.seal(&clip).unwrap().1).unwrap();
        let opened = keys.open(&frame).unwrap();
        assert_eq!((opened.dev.chars().count(), opened.dev.starts_with("电脑x")), (MAX_DEVICE_NAME, true));
        let meta = Meta { ts: 1, dev: "手机\u{0007}".into(), from: "b".into(), name: "x".into(), size: 0, to: vec![] };
        let (n, c) = keys.seal_meta(ID, &meta).unwrap();
        let frame = Frame { t: "file".into(), id: ID.into(), n, c, replay: false };
        assert_eq!(keys.open_meta(&frame).unwrap().dev, "手机");
    }

    #[test]
    fn file_information_names_its_recipients() {
        let keys = keys();
        let mut meta = Meta { ts: 1, dev: "a".into(), from: "b".into(), name: "x".into(), size: 0, to: vec![] };
        let (n, c) = keys.seal_meta(ID, &meta).unwrap();
        let frame = Frame { t: "file".into(), id: ID.into(), n, c, replay: false };
        assert_eq!(keys.open_meta(&frame).unwrap(), meta);
        // 发给所有设备时不写这一项，与旧版本相同。
        assert!(!serde_json::to_string(&meta).unwrap().contains("\"to\""));
        meta.to = vec!["c".into()];
        let (n, c) = keys.seal_meta(ID, &meta).unwrap();
        let frame = Frame { t: "file".into(), id: ID.into(), n, c, replay: false };
        assert_eq!(keys.open_meta(&frame).unwrap().to, vec!["c".to_string()]);
    }

    #[test]
    fn finds_devices_by_name_or_id() {
        let devices = [device("1111111111111111", "Laptop", true), device("2222222222222222", "手机", false), device("3333333333333333", "手机", true)];
        assert_eq!(resolve_devices(&devices, &["laptop", " LAPTOP "]).unwrap(), ["1111111111111111", "1111111111111111"]);
        assert_eq!(resolve_devices(&devices, &["3333333333333333"]).unwrap(), ["3333333333333333"]);
        assert!(resolve_devices(&devices, &["手机"]).unwrap_err().to_string().contains("2222222222222222"));
        assert!(resolve_devices(&devices, &["平板"]).is_err());
        let mut sorted = devices.to_vec();
        sort_devices(&mut sorted);
        let order: Vec<&str> = sorted.iter().map(|device| device.id.as_str()).collect();
        assert_eq!(order, ["1111111111111111", "3333333333333333", "2222222222222222"]);
    }

}
