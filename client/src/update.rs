//! 检查并安装新版本。新版本来自 GitHub Releases：版本信息要有发布者的签名，
//! 下载的文件再按其中登记的 SHA-256 校验。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[cfg(not(windows))]
use crate::autostart;
use crate::autostart::command;
#[cfg(not(windows))]
use crate::config::config_dir;
use crate::log::log;
use crate::protocol::{hex, random_id};

const RELEASES: &str = "https://github.com/zlylong/clipsync/releases";
/// 测试时用来代替上面的地址，见 [`test_setting`]。
const RELEASES_VARIABLE: &str = "CLIPSYNC_RELEASES_URL";
/// 程序旁边有这个文件时，测试用的两个环境变量才有效。
const TEST_MARKER: &str = "clipsync-test-updates";
/// 登录后先让同步连接上，再检查更新。
/// 版本信息要有其中一个公钥的签名（Ed25519，十六进制）。私钥不在仓库里，发布时由 scripts/clients.py 签名。
/// 更换密钥时，先用旧密钥发布一个同时列出新旧公钥的版本。
const KEYS: [&str; 1] = ["7712d670584e53ab02115db8b81b2ec7c184f0e2bc6ebe1072de084d39034745"];
/// 测试时用来代替上面的公钥，只在地址也被代替时有效。
const KEY_VARIABLE: &str = "CLIPSYNC_UPDATE_KEY";
const FIRST_CHECK: Duration = Duration::from_secs(30);
const CHECK_EVERY: Duration = Duration::from_secs(24 * 3600);
const RETRY_AFTER: Duration = Duration::from_secs(6 * 3600);
const MAX_MANIFEST: u64 = 100_000;
const MAX_DOWNLOAD: u64 = 100_000_000;

/// 各端分开发布，只检查本端的版本。
const CLIENT: &str = if cfg!(windows) { "windows" } else { "linux" };

/// 版本信息和它的签名。两者放在同一个文件里，这样总是一起更换。
#[derive(Deserialize)]
struct Signed {
    /// 签名针对的就是这段文字，所以原样保存，不重新排版。
    manifest: String,
    /// Base64。
    signature: String,
}

/// 一个新版本，内容来自发布时由 scripts/clients.py 生成的文件。
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Release {
    pub version: String,
    /// 所在的发布页，单独发布时带有客户端的名称。
    tag: String,
    /// 文件名和它的 SHA-256。
    files: HashMap<String, String>,
}

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// 测试用的环境变量的值。只有程序旁边有标记文件时才理会它们：能放这个文件的人本来就能替换程序，
/// 而只能改环境变量的人不能借此让本程序安装别处来的更新。
fn test_setting(variable: &str) -> Option<String> {
    let marker = std::env::current_exe().ok()?.with_file_name(TEST_MARKER);
    marker.exists().then(|| std::env::var(variable).ok()).flatten()
}

fn releases_url() -> String {
    test_setting(RELEASES_VARIABLE).unwrap_or_else(|| RELEASES.to_string())
}

/// 查询最新版本；已是最新时返回 None。
pub fn check() -> Result<Option<Release>> {
    let url = format!("{}/download/updates/{CLIENT}.signed.json", releases_url());
    let signed = fetch(&url, MAX_MANIFEST).context("无法查询新版本")?;
    let manifest = verified(&signed, &keys())?;
    newer(manifest.as_bytes(), current_version())
}

fn keys() -> Vec<String> {
    match (test_setting(RELEASES_VARIABLE), test_setting(KEY_VARIABLE)) {
        (Some(_), Some(key)) => vec![key],
        _ => KEYS.iter().map(|key| key.to_string()).collect(),
    }
}

/// 检查签名，返回签过名的版本信息。
fn verified(signed: &[u8], keys: &[String]) -> Result<String> {
    let invalid = "新版本的签名无效，没有安装";
    let signed: Signed = serde_json::from_slice(signed).context(invalid)?;
    let signature = STANDARD.decode(&signed.signature).context(invalid)?;
    let matches = |key: &String| {
        unhex(key).is_some_and(|key| {
            UnparsedPublicKey::new(&ED25519, key).verify(signed.manifest.as_bytes(), &signature).is_ok()
        })
    };
    if !keys.iter().any(matches) {
        bail!(invalid);
    }
    Ok(signed.manifest)
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 || !text.is_ascii() {
        return None;
    }
    (0..text.len()).step_by(2).map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok()).collect()
}

fn newer(manifest: &[u8], current: &str) -> Result<Option<Release>> {
    let release: Release = serde_json::from_slice(manifest).context("无法识别的版本信息")?;
    let newer = parse_version(&release.version)? > parse_version(current)?;
    // 标签会用在下载地址中，所以只接受固定的写法。
    let tag = format!("v{}", release.version);
    if release.tag != tag && release.tag != format!("{CLIENT}-{tag}") {
        bail!("无法识别的标签 {}", release.tag);
    }
    Ok(newer.then_some(release))
}

/// 只接受“数字.数字.数字”。
fn parse_version(text: &str) -> Result<[u32; 3]> {
    let parts: Option<Vec<u32>> = text
        .split('.')
        .map(|part| part.bytes().all(|b| b.is_ascii_digit()).then(|| part.parse().ok()).flatten())
        .collect();
    parts
        .and_then(|parts| parts.try_into().ok())
        .ok_or_else(|| anyhow!("无法识别的版本号 {text}"))
}

/// 在后台线程中定期检查，每发现一个新版本通知一次。`enabled` 为假时跳过。
pub fn watch(
    enabled: impl Fn() -> bool + Send + 'static,
    notify: impl Fn(Release) + Send + 'static,
) {
    std::thread::spawn(move || {
        let mut known = String::new();
        std::thread::sleep(FIRST_CHECK);
        loop {
            let pause = match enabled().then(check) {
                None => RETRY_AFTER,
                Some(Ok(release)) => {
                    if let Some(release) = release.filter(|release| release.version != known) {
                        log(format!("发现新版本 {}", release.version));
                        known.clone_from(&release.version);
                        notify(release);
                    }
                    CHECK_EVERY
                }
                Some(Err(error)) => {
                    log(format!("{error:#}"));
                    RETRY_AFTER
                }
            };
            std::thread::sleep(pause);
        }
    });
}

/// 下载并替换当前的程序，返回更新后应启动的程序。正在运行的实例不受影响，需要另行重启。
pub fn install(release: &Release) -> Result<PathBuf> {
    // 替换之后 current_exe 可能指向已删除的旧文件，所以要先取得路径。
    let program = std::env::current_exe()?;
    let temporary = TemporaryFolder::new()?;
    #[cfg(not(windows))]
    if is_from_deb(&program) {
        let name = format!("clipsync_{}_{}.deb", release.version, architecture("amd64")?);
        // 先取得路径，理由同上。
        let background = autostart::background_program()?;
        install_deb(&release.download(&name, &temporary.0)?, autostart::is_gui(&program))?;
        mark_updated();
        return Ok(background);
    }
    let name = if cfg!(windows) {
        format!("clipsync-windows-{}.zip", architecture("x64")?)
    } else {
        format!("clipsync-linux-{}.tar.gz", architecture("x64")?)
    };
    extract(&release.download(&name, &temporary.0)?, &temporary.0)?;
    let folder = program.parent().context("无法确定程序所在的文件夹")?;
    replace(&temporary.0, folder, &program)
}

/// 本机处理器在文件名中的写法；64 位 Intel 和 AMD 的写法由参数给出。
fn architecture(x86_64: &'static str) -> Result<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Ok(x86_64),
        "aarch64" => Ok("arm64"),
        other => bail!("没有适用于 {other} 的安装包"),
    }
}

impl Release {
    fn download(&self, name: &str, folder: &Path) -> Result<PathBuf> {
        let expected = self.files.get(name).with_context(|| format!("新版本中没有 {name}"))?;
        let url = format!("{}/download/{}/{name}", releases_url(), self.tag);
        let data = fetch(&url, MAX_DOWNLOAD).with_context(|| format!("无法下载 {name}"))?;
        if hex(&Sha256::digest(&data)) != *expected {
            bail!("{name} 校验失败，没有安装");
        }
        let path = folder.join(name);
        fs::write(&path, data).with_context(|| format!("无法写入 {}", path.display()))?;
        Ok(path)
    }
}

fn fetch(url: &str, limit: u64) -> Result<Vec<u8>> {
    // 若已安装过则返回 Err，可以忽略。
    let _ = rustls::crypto::ring::default_provider().install_default();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(600)))
        .timeout_connect(Some(Duration::from_secs(15)))
        .user_agent(concat!("clipsync/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let mut response = agent.get(url).call()?;
    Ok(response.body_mut().with_config().limit(limit).read_to_vec()?)
}

/// Windows 10 起自带的 tar 也能解开 zip。
fn extract(archive: &Path, folder: &Path) -> Result<()> {
    let tar = if cfg!(windows) {
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        Path::new(&system).join("System32").join("tar.exe")
    } else {
        "tar".into()
    };
    let output = command(tar)
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(folder)
        .output()
        .context("无法运行 tar")?;
    if !output.status.success() {
        bail!("无法解压：{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

// ---- Linux ----

#[cfg(not(windows))]
fn is_from_deb(program: &Path) -> bool {
    command("dpkg").arg("-S").arg(program).output().is_ok_and(|output| output.status.success())
}

/// 安装系统软件包需要管理员权限：在终端中由 sudo 询问密码，图形界面则由系统弹出对话框。
#[cfg(not(windows))]
fn install_deb(package: &Path, gui: bool) -> Result<()> {
    let root = command("id").arg("-u").output().is_ok_and(|output| output.stdout == b"0\n");
    let mut install = if root {
        command("apt-get")
    } else {
        let mut elevated = command(if gui { "pkexec" } else { "sudo" });
        elevated.arg("apt-get");
        elevated
    };
    let status = install.args(["install", "-y"]).arg(package).status();
    let status = status.context("无法运行 apt-get，请在终端中运行 clipsync update")?;
    if !status.success() {
        bail!("没有安装成功");
    }
    Ok(())
}

/// 先写到同一个文件夹，再改名，中途出错也不会留下不完整的程序。
#[cfg(not(windows))]
fn replace(source: &Path, folder: &Path, _program: &Path) -> Result<PathBuf> {
    let background = autostart::background_program()?;
    let programs = [("clipsync", background.clone()), (autostart::GUI_PROGRAM, folder.join(autostart::GUI_PROGRAM))];
    let staged = |name: &str| folder.join(format!(".{name}-new"));
    let result = programs
        .iter()
        .try_for_each(|(name, _)| fs::copy(source.join(name), staged(name)).map(drop))
        .and_then(|()| programs.iter().try_for_each(|(name, path)| fs::rename(staged(name), path)))
        .with_context(|| format!("无法替换 {} 中的程序", folder.display()));
    for (name, _) in &programs {
        let _ = fs::remove_file(staged(name));
    }
    result?;
    mark_updated();
    Ok(background)
}

/// 留下记号，供图形界面在启动后提示已更新。
#[cfg(not(windows))]
fn mark_updated() {
    if let Ok(folder) = config_dir() {
        let _ = fs::write(folder.join("updated"), "");
    }
}

/// 返回是否刚刚更新过。
#[cfg(not(windows))]
pub fn clean_up() -> bool {
    config_dir().is_ok_and(|folder| fs::remove_file(folder.join("updated")).is_ok())
}

// ---- Windows ----

#[cfg(windows)]
const PROGRAMS: [&str; 2] = ["clipsync.exe", "clipsyncw.exe"];

/// 正在运行的程序不能覆盖或删除，但可以改名。旧文件由新程序在启动后删除。
#[cfg(windows)]
fn replace(source: &Path, folder: &Path, _program: &Path) -> Result<PathBuf> {
    let explain = || format!("无法替换 {} 中的程序", folder.display());
    for name in PROGRAMS {
        fs::copy(source.join(name), folder.join(format!("{name}.new"))).with_context(explain)?;
    }
    for (index, name) in PROGRAMS.iter().enumerate() {
        if let Err(error) = swap(folder, name) {
            for done in &PROGRAMS[..index] {
                let _ = fs::remove_file(folder.join(done));
                let _ = fs::rename(folder.join(format!("{done}.old")), folder.join(done));
            }
            for name in PROGRAMS {
                let _ = fs::remove_file(folder.join(format!("{name}.new")));
            }
            return Err(error).with_context(explain);
        }
    }
    Ok(folder.join("clipsyncw.exe"))
}

#[cfg(windows)]
fn swap(folder: &Path, name: &str) -> std::io::Result<()> {
    let current = folder.join(name);
    let old = folder.join(format!("{name}.old"));
    if old.exists() {
        fs::remove_file(&old)?;
    }
    let existed = current.exists();
    if existed {
        fs::rename(&current, &old)?;
    }
    fs::rename(folder.join(format!("{name}.new")), &current).inspect_err(|_| {
        if existed {
            let _ = fs::rename(&old, &current);
        }
    })
}

/// 删除上次更新留下的旧程序，返回是否刚刚更新过。旧程序可能还在退出，所以要等一会儿。
#[cfg(windows)]
pub fn clean_up() -> bool {
    let Ok(program) = std::env::current_exe() else { return false };
    let mut updated = false;
    for name in PROGRAMS {
        let old = program.with_file_name(format!("{name}.old"));
        for _ in 0..20 {
            if !old.exists() {
                break;
            }
            if fs::remove_file(&old).is_ok() {
                updated = true;
            } else {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
    updated
}

/// 用完后自动删除的临时文件夹。
struct TemporaryFolder(PathBuf);

impl TemporaryFolder {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("clipsync-update-{}", random_id()?));
        fs::create_dir(&path).context("无法创建临时文件夹")?;
        Ok(Self(path))
    }
}

impl Drop for TemporaryFolder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(version: &str, tag: &str) -> String {
        format!(r#"{{"version":"{version}","tag":"{tag}","files":{{"a":"b"}}}}"#)
    }

    #[test]
    fn accepts_only_signed_manifests() {
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let pair = || {
            let document = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
            Ed25519KeyPair::from_pkcs8(document.as_ref()).unwrap()
        };
        let (ours, theirs) = (pair(), pair());
        let public = |pair: &Ed25519KeyPair| vec![hex(pair.public_key().as_ref())];
        let text = manifest("2.0.0", "v2.0.0");
        let file = |manifest: &str, signature: &[u8]| {
            serde_json::json!({ "manifest": manifest, "signature": STANDARD.encode(signature) }).to_string()
        };
        let signature = ours.sign(text.as_bytes());
        let signed = file(&text, signature.as_ref());

        assert_eq!(verified(signed.as_bytes(), &public(&ours)).unwrap(), text);
        // 列出的公钥中有一个对得上就可以。
        let both = [public(&theirs), public(&ours)].concat();
        assert!(verified(signed.as_bytes(), &both).is_ok());

        assert!(verified(signed.as_bytes(), &public(&theirs)).is_err());
        assert!(verified(signed.as_bytes(), &[]).is_err());
        assert!(verified(signed.as_bytes(), &["zz".to_string(), "7".to_string(), "é".to_string()]).is_err());
        let changed = file(&text.replace("2.0.0", "2.0.1"), signature.as_ref());
        assert!(verified(changed.as_bytes(), &public(&ours)).is_err());
        let other = file(&text, theirs.sign(text.as_bytes()).as_ref());
        assert!(verified(other.as_bytes(), &public(&ours)).is_err());
        assert!(verified(file(&text, &[]).as_bytes(), &public(&ours)).is_err());
        // 没有签名的旧格式。
        assert!(verified(text.as_bytes(), &public(&ours)).is_err());
        assert!(verified(b"", &public(&ours)).is_err());
    }

    /// 测试程序旁边没有标记文件。
    #[test]
    fn test_settings_need_the_marker() {
        std::env::set_var(RELEASES_VARIABLE, "http://127.0.0.1:1");
        std::env::set_var(KEY_VARIABLE, "00");
        assert_eq!(releases_url(), RELEASES);
        assert_eq!(keys(), KEYS);
    }

    #[test]
    fn the_built_in_keys_are_usable() {
        for key in KEYS {
            assert_eq!(unhex(key).map(|key| key.len()), Some(32), "{key}");
        }
    }

    #[test]
    fn compares_versions_as_numbers() {
        let found = |version: &str| {
            let manifest = manifest(version, &format!("v{version}"));
            newer(manifest.as_bytes(), "1.9.3").unwrap().is_some()
        };
        assert!(found("1.10.0") && found("2.0.0") && found("1.9.4"));
        assert!(!found("1.9.3") && !found("1.9.2") && !found("0.99.99"));
        for version in ["1.10", "1.10.0.1", "v1.10.0", "1.+1.0", "1..0", "1.10.0/../x", ""] {
            let manifest = manifest(version, &format!("v{version}"));
            assert!(newer(manifest.as_bytes(), "1.9.3").is_err(), "{version}");
        }
    }

    #[test]
    fn accepts_only_its_own_tags() {
        let check = |tag: &str| newer(manifest("2.0.0", tag).as_bytes(), "1.9.3");
        assert!(check("v2.0.0").is_ok() && check(&format!("{CLIENT}-v2.0.0")).is_ok());
        for tag in ["android-v2.0.0", "v2.0.1", "../v2.0.0", "v2.0.0/../x", ""] {
            assert!(check(tag).is_err(), "{tag}");
        }
    }
}
