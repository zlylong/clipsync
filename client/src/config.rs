use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::protocol::{decode_key, encode_key, random, random_id};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// 中转地址，形如 https://clip.example.com
    pub server: String,
    /// base64url 编码的 32 字节密钥。
    pub key: String,
    /// 本机名称，会加密后随内容发送。
    pub device: String,
    /// 本机的随机标识，用来忽略自己发出的文件。
    #[serde(default)]
    pub id: String,
    /// 是否发送本机复制的内容。
    #[serde(default = "enabled")]
    pub send: bool,
    /// 是否接收其他设备的内容。
    #[serde(default = "enabled")]
    pub receive: bool,
    /// 是否同步截图等图片。
    #[serde(default = "enabled")]
    pub images: bool,
    /// 是否每天检查一次新版本。
    #[serde(default = "enabled")]
    pub updates: bool,
    /// 收到的文件存放在哪里；为空时使用下载目录中的 ClipSync 文件夹。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<PathBuf>,
    /// 在 Windows 界面中暂停了同步；重启后仍然有效。
    #[serde(default)]
    pub paused: bool,
}

fn enabled() -> bool {
    true
}

impl Config {
    fn new(server: String, key: String) -> Result<Self> {
        Ok(Self {
            server,
            key,
            device: device_name(),
            id: random_id()?,
            send: true,
            receive: true,
            images: true,
            updates: true,
            folder: None,
            paused: false,
        })
    }

    /// 收到的文件存放的文件夹，不一定已经存在。
    pub fn folder(&self) -> Result<PathBuf> {
        match &self.folder {
            Some(folder) => Ok(folder.clone()),
            None => Ok(downloads_dir()?.join("ClipSync")),
        }
    }

    pub fn generate(server: &str) -> Result<Self> {
        Self::new(normalize_server(server)?, encode_key(&random::<32>()?))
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
        Self::new(normalize_server(field("server")?)?, key.to_string())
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
        let mut config: Self = serde_json::from_str(&text)
            .with_context(|| format!("{} 格式错误", path.display()))?;
        if config.id.is_empty() {
            // 旧版本的配置没有标识。
            config.id = random_id()?;
            config.save()?;
        }
        Ok(config)
    }

    pub fn save(&self) -> Result<PathBuf> {
        let path = config_path()?;
        create_config_dir()?;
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

/// 创建配置目录。其中除了密钥还有日志、接收记录和待发送文件的路径，Linux 上不让其他用户查看。
/// 用 CLIPSYNC_CONFIG_DIR 另外指定的目录由用户自己管理，不改它的权限。
pub fn create_config_dir() -> Result<PathBuf> {
    let dir = config_dir()?;
    fs::create_dir_all(&dir)?;
    if std::env::var_os("CLIPSYNC_CONFIG_DIR").is_none() {
        make_private(&dir);
    }
    Ok(dir)
}

/// Windows 的 %APPDATA% 默认只有本用户能访问。
fn make_private(_dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(_dir, fs::Permissions::from_mode(0o700));
    }
}

/// 浏览器组件的缓存目录：体积较大，不放进会漫游的 %APPDATA%。
pub fn cache_dir() -> Result<PathBuf> {
    if std::env::var_os("CLIPSYNC_CONFIG_DIR").is_some() {
        return Ok(config_dir()?.join("webview"));
    }
    let base = if cfg!(windows) {
        env_path("LOCALAPPDATA")
    } else {
        xdg_path("XDG_CACHE_HOME", ".cache")
    };
    let base = base.ok_or_else(|| anyhow!("找不到本地数据目录"))?;
    Ok(base.join("clipsync").join("webview"))
}

/// Windows 为 %APPDATA%，Linux 为 $XDG_CONFIG_HOME 或 ~/.config。
pub fn user_config_base() -> Result<PathBuf> {
    let base = if cfg!(windows) {
        env_path("APPDATA")
    } else {
        xdg_path("XDG_CONFIG_HOME", ".config")
    };
    base.ok_or_else(|| anyhow!("找不到用户配置目录"))
}

/// 应用菜单、图标等用户数据所在的位置。
#[cfg(not(windows))]
pub fn user_data_base() -> Result<PathBuf> {
    xdg_path("XDG_DATA_HOME", ".local/share").ok_or_else(|| anyhow!("找不到用户数据目录"))
}

fn xdg_path(variable: &str, default: &str) -> Option<PathBuf> {
    env_path(variable).or_else(|| env_path("HOME").map(|home| home.join(default)))
}

#[cfg(windows)]
fn downloads_dir() -> Result<PathBuf> {
    use std::ffi::{c_void, OsString};
    use std::os::windows::ffi::OsStringExt;

    #[repr(C)]
    struct Guid(u32, u16, u16, [u8; 8]);
    const DOWNLOADS: Guid =
        Guid(0x374D_E290, 0x123F, 0x4565, [0x91, 0x64, 0x39, 0xC4, 0x92, 0x5E, 0x46, 0x7B]);
    #[link(name = "shell32")]
    extern "system" {
        fn SHGetKnownFolderPath(
            id: *const Guid,
            flags: u32,
            token: *mut c_void,
            path: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(memory: *mut c_void);
    }

    let mut path = std::ptr::null_mut();
    // SAFETY: 成功时 path 指向以 NUL 结尾的字符串；无论成败都由我们释放。
    let folder = unsafe {
        let result = SHGetKnownFolderPath(&DOWNLOADS, 0, std::ptr::null_mut(), &mut path);
        let folder = (result == 0).then(|| {
            let length = (0..).take_while(|&i| *path.add(i) != 0).count();
            PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(path, length)))
        });
        CoTaskMemFree(path.cast());
        folder
    };
    folder.ok_or_else(|| anyhow!("找不到下载目录"))
}

/// 桌面环境把下载目录（可能是本地化的名称）记录在 user-dirs.dirs 中。
#[cfg(not(windows))]
fn downloads_dir() -> Result<PathBuf> {
    let home = env_path("HOME").ok_or_else(|| anyhow!("找不到用户目录"))?;
    let text = fs::read_to_string(user_config_base()?.join("user-dirs.dirs")).unwrap_or_default();
    Ok(parse_user_dirs(&text, &home).unwrap_or_else(|| home.join("Downloads")))
}

#[cfg(not(windows))]
fn parse_user_dirs(text: &str, home: &Path) -> Option<PathBuf> {
    let value = text.lines().find_map(|line| line.trim().strip_prefix("XDG_DOWNLOAD_DIR="))?;
    let value = value.trim_matches('"');
    match value.strip_prefix("$HOME") {
        // 指向用户目录本身表示没有设置。
        Some(rest) => Some(rest.trim_matches('/')).filter(|r| !r.is_empty()).map(|r| home.join(r)),
        None => Some(PathBuf::from(value)).filter(|path| path.is_absolute()),
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// 配置里有密钥，Linux 上仅允许本用户读写。Windows 的 %APPDATA% 默认已是如此。
/// 先写到旁边的文件再改名：中途断电或崩溃时，原来的配置（和密钥）还在。
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let draft = path.with_extension("tmp");
    // 上次没写完留下的；重新创建才能保证权限正确。
    let _ = fs::remove_file(&draft);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // 文件在改名之前关闭。
    let written = options.open(&draft).and_then(|mut file| {
        file.write_all(data)?;
        file.sync_all()
    });
    let result = written.and_then(|()| fs::rename(&draft, path));
    if result.is_err() {
        let _ = fs::remove_file(&draft);
    }
    result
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
        let joined = Config::from_link(&config.link()).unwrap();
        assert_eq!(joined.link(), config.link());
        assert_ne!(joined.id, config.id);
        assert!(Config::from_link("clipsync://pair?key=short&server=https://a").is_err());
        assert!(Config::from_link("https://a.example.com").is_err());
    }

    #[test]
    fn saving_replaces_the_whole_file() {
        let folder = std::env::temp_dir().join(format!("clipsync-config-{}", random_id().unwrap()));
        fs::create_dir(&folder).unwrap();
        let path = folder.join("config.json");
        // 上次没写完留下的文件不影响保存。
        fs::write(folder.join("config.tmp"), "x").unwrap();
        write_private(&path, b"first, and longer").unwrap();
        write_private(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        let names: Vec<_> = fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["config.json"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        fs::remove_dir_all(&folder).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_config_folder_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let folder = std::env::temp_dir().join(format!("clipsync-private-{}", random_id().unwrap()));
        fs::create_dir(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        make_private(&folder);
        let mode = fs::metadata(&folder).unwrap().permissions().mode() & 0o777;
        fs::remove_dir(&folder).unwrap();
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn reads_configs_written_by_older_versions() {
        let config: Config =
            serde_json::from_str(r#"{"server":"https://a","key":"k","device":"d"}"#).unwrap();
        assert!(config.send && config.receive && config.images && !config.paused);
    }

    #[cfg(not(windows))]
    #[test]
    fn finds_the_download_folder() {
        let home = Path::new("/home/a");
        let find = |text| parse_user_dirs(text, home);
        assert_eq!(find("#x\nXDG_DOWNLOAD_DIR=\"$HOME/下载\"\n"), Some("/home/a/下载".into()));
        assert_eq!(find("XDG_DOWNLOAD_DIR=\"/data/dl\""), Some("/data/dl".into()));
        assert_eq!(find("XDG_DOWNLOAD_DIR=\"$HOME/\""), None);
        assert_eq!(find(""), None);
    }
}
