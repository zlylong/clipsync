use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::protocol::{decode_key, encode_key, random};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// 中转地址，形如 https://clip.example.com
    pub server: String,
    /// base64url 编码的 32 字节密钥。
    pub key: String,
    /// 本机名称，会加密后随内容发送。
    pub device: String,
    /// 是否发送本机复制的内容。
    #[serde(default = "enabled")]
    pub send: bool,
    /// 是否接收其他设备的内容。
    #[serde(default = "enabled")]
    pub receive: bool,
    /// 在 Windows 界面中暂停了同步；重启后仍然有效。
    #[serde(default)]
    pub paused: bool,
}

fn enabled() -> bool {
    true
}

impl Config {
    fn new(server: String, key: String) -> Self {
        Self { server, key, device: device_name(), send: true, receive: true, paused: false }
    }

    pub fn generate(server: &str) -> Result<Self> {
        Ok(Self::new(normalize_server(server)?, encode_key(&random::<32>()?)))
    }

    pub fn from_link(link: &str) -> Result<Self> {
        let query = link
            .trim()
            .strip_prefix("clipsync://pair?")
            .ok_or_else(|| anyhow!("配对链接应以 clipsync://pair? 开头"))?;
        let field = |name: &str| {
            query
                .split('&')
                .filter_map(|part| part.split_once('='))
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v)
                .ok_or_else(|| anyhow!("配对链接缺少 {name}"))
        };
        let key = field("key")?;
        decode_key(key)?;
        Ok(Self::new(normalize_server(field("server")?)?, key.to_string()))
    }

    /// 服务器地址只含 scheme、主机和端口，无需转义即可放进查询串。
    pub fn link(&self) -> String {
        format!("clipsync://pair?key={}&server={}", self.key, self.server)
    }

    pub fn load() -> Result<Self> {
        let path = config_path()?;
        let text = fs::read_to_string(&path).with_context(|| {
            format!("无法读取 {}；请先运行 clipsync init 或 clipsync pair", path.display())
        })?;
        serde_json::from_str(&text).with_context(|| format!("{} 格式错误", path.display()))
    }

    pub fn save(&self) -> Result<PathBuf> {
        let path = config_path()?;
        fs::create_dir_all(config_dir()?)?;
        write_private(&path, &serde_json::to_vec_pretty(self)?)
            .with_context(|| format!("无法写入 {}", path.display()))?;
        Ok(path)
    }
}

pub fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.json"))
}

pub fn config_dir() -> Result<PathBuf> {
    if let Some(dir) = env_path("CLIPSYNC_CONFIG_DIR") {
        return Ok(dir);
    }
    Ok(user_config_base()?.join("clipsync"))
}

/// 浏览器组件的缓存目录：体积较大，不放进会漫游的 %APPDATA%。
#[cfg(windows)]
pub fn cache_dir() -> Result<PathBuf> {
    if std::env::var_os("CLIPSYNC_CONFIG_DIR").is_some() {
        return Ok(config_dir()?.join("webview"));
    }
    let base = env_path("LOCALAPPDATA").ok_or_else(|| anyhow!("找不到本地数据目录"))?;
    Ok(base.join("clipsync").join("webview"))
}

/// Windows 为 %APPDATA%，Linux 为 $XDG_CONFIG_HOME 或 ~/.config。
pub fn user_config_base() -> Result<PathBuf> {
    let base = if cfg!(windows) {
        env_path("APPDATA")
    } else {
        env_path("XDG_CONFIG_HOME").or_else(|| env_path("HOME").map(|home| home.join(".config")))
    };
    base.ok_or_else(|| anyhow!("找不到用户配置目录"))
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// 配置里有密钥，Linux 上仅允许本用户读写。Windows 的 %APPDATA% 默认已是如此。
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600);
        if path.exists() {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
    }
    options.open(path)?.write_all(data)
}

pub fn normalize_server(input: &str) -> Result<String> {
    let input = input.trim().trim_end_matches('/');
    let (scheme, host) = match input.split_once("://") {
        Some((scheme, host)) => (scheme, host),
        None => ("https", input),
    };
    let valid = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':');
    if host.is_empty() || !host.chars().all(valid) {
        bail!("服务器地址格式错误，应形如 https://clip.example.com");
    }
    let name = host.split(':').next().unwrap_or(host);
    match scheme {
        "https" => {}
        "http" if matches!(name, "localhost" | "127.0.0.1") => {}
        _ => bail!("服务器必须使用 https（仅本机调试可用 http）"),
    }
    Ok(format!("{scheme}://{host}"))
}

fn device_name() -> String {
    let name = if cfg!(windows) {
        std::env::var("COMPUTERNAME").ok()
    } else {
        fs::read_to_string("/etc/hostname").ok()
    };
    name.map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| std::env::consts::OS.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_servers() {
        assert_eq!(normalize_server("a.example.com/").unwrap(), "https://a.example.com");
        assert_eq!(normalize_server("http://127.0.0.1:8787").unwrap(), "http://127.0.0.1:8787");
        assert!(normalize_server("http://a.example.com").is_err());
        assert!(normalize_server("https://a.example.com/path").is_err());
        assert!(normalize_server("").is_err());
    }

    #[test]
    fn link_round_trips() {
        let config = Config::generate("https://a.example.com:8443").unwrap();
        assert_eq!(Config::from_link(&config.link()).unwrap(), config);
        assert!(Config::from_link("clipsync://pair?key=short&server=https://a").is_err());
        assert!(Config::from_link("https://a.example.com").is_err());
    }

    #[test]
    fn reads_configs_written_by_older_versions() {
        let config: Config =
            serde_json::from_str(r#"{"server":"https://a","key":"k","device":"d"}"#).unwrap();
        assert!(config.send && config.receive && !config.paused);
    }
}
