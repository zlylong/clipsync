//! 加密与消息格式。Android 端的 `Protocol.kt` 必须与这里保持一致，
//! 两边的单元测试使用同一组向量（由浏览器 WebCrypto 生成）。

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
        let id = hex(&random::<16>()?);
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
        let nonce = URL_SAFE_NO_PAD.decode(&frame.n)?;
        if nonce.len() != 12 {
            bail!("nonce 长度错误");
        }
        let sealed = URL_SAFE_NO_PAD.decode(&frame.c)?;
        let payload = Payload { msg: &sealed, aad: frame.id.as_bytes() };
        let plain = self
            .cipher
            .decrypt(Nonce::from_slice(&nonce), payload)
            .map_err(|_| anyhow!("解密失败"))?;
        Ok(serde_json::from_slice(&plain)?)
    }

    fn encrypt(&self, id: &str, nonce: &[u8; 12], plain: &[u8]) -> Result<Vec<u8>> {
        let payload = Payload { msg: plain, aad: id.as_bytes() };
        self.cipher
            .encrypt(Nonce::from_slice(nonce), payload)
            .map_err(|_| anyhow!("加密失败"))
    }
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
        let big = Clip { ts: 1, dev: "a".into(), text: "x".repeat(MAX_FRAME) };
        assert!(keys().seal(&big).is_err());
    }
}
