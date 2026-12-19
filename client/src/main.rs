use std::path::Path;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clipsync_core::config::{config_path, Config};
use clipsync_core::protocol::{decode_key, Keys};
use clipsync_core::{autostart, files, instance, update};
use qrcode::render::unicode::Dense1x2;
use qrcode::QrCode;

const USAGE: &str = "\
clipsync - 端到端加密的剪贴板同步

用法：
  clipsync init <服务器地址> [--force]   在第一台设备上生成密钥
  clipsync pair <配对链接> [--force]     在其他设备上加入
  clipsync send <文件>...                发送文件到其他设备（每个不超过 100 MB）
  clipsync folder [路径]                 查看或更改收到的文件存放在哪里
  clipsync link                          再次显示配对链接和二维码
  clipsync room                          显示房间 ID（用于 Worker 的 ALLOWED_ROOMS）
  clipsync run                           在前台运行
  clipsync install                       登录时自动启动，并立即在后台运行
  clipsync stop                          停止正在运行的实例
  clipsync uninstall                     取消自动启动并停止
  clipsync update [--check]              更新到最新版本；加 --check 时只检查";

fn main() -> ExitCode {
    match execute() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("错误：{error:#}");
            ExitCode::FAILURE
        }
    }
}

fn execute() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["init", server] => init(server, false),
        ["init", server, "--force"] => init(server, true),
        ["pair", link] => pair(link, false),
        ["pair", link, "--force"] => pair(link, true),
        ["send", files @ ..] if !files.is_empty() => send(files),
        ["folder"] => {
            println!("{}", Config::load()?.folder()?.display());
            Ok(())
        }
        ["folder", path] => set_folder(path),
        ["link"] => show_link(&Config::load()?),
        ["room"] => {
            println!("{}", Keys::derive(&decode_key(&Config::load()?.key)?).room);
            Ok(())
        }
        ["run"] => {
            let config = Config::load()?;
            let _guard = instance::acquire(false)?;
            clipsync_core::run(&config)
        }
        ["run", "--background"] => clipsync_core::run_background(),
        ["install"] => {
            Config::load()?;
            println!("已设置自动启动，并在后台运行：{}", autostart::install()?.display());
            #[cfg(not(windows))]
            match autostart::gui_program() {
                Some(program) => clipsync_core::desktop::install(&program)?,
                None => println!("图形界面不可用：缺少 clipsync-gui 或它需要的系统库（见 README）"),
            }
            Ok(())
        }
        ["stop"] => {
            println!("{}", if instance::stop()? { "已停止" } else { "没有正在运行的实例" });
            Ok(())
        }
        ["uninstall"] => {
            autostart::uninstall()?;
            #[cfg(not(windows))]
            clipsync_core::desktop::uninstall()?;
            instance::stop()?;
            println!("已取消自动启动。配置仍保留在 {}", config_path()?.display());
            Ok(())
        }
        ["update"] => update(true),
        ["update", "--check"] => update(false),
        [] | ["help" | "-h" | "--help"] => {
            println!("{USAGE}");
            Ok(())
        }
        ["-V" | "--version"] => {
            println!("clipsync {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => bail!("无法识别的参数\n\n{USAGE}"),
    }
}

fn init(server: &str, force: bool) -> Result<()> {
    let config = Config::generate(server)?;
    save(&config, force)?;
    show_link(&config)
}

fn pair(link: &str, force: bool) -> Result<()> {
    let config = Config::from_link(link)?;
    save(&config, force)?;
    println!("已配对：{}。运行 clipsync install 开始同步。", config.server);
    Ok(())
}

fn send(paths: &[&str]) -> Result<()> {
    let relay = files::Relay::new(&Config::load()?)?;
    let mut failed = 0;
    for path in paths {
        let path = Path::new(path);
        let name = files::file_name(path);
        match relay.send_file(path, &|percent| eprint!("\r{name}：{percent}%")) {
            Ok(bytes) => eprintln!("\r{name}：已发送 {bytes} 字节"),
            Err(error) => {
                eprintln!("\r{name}：未发送，{error:#}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        bail!("{failed} 个文件未发送");
    }
    Ok(())
}

fn update(install: bool) -> Result<()> {
    let current = update::current_version();
    let Some(release) = update::check()? else {
        println!("已是最新版本 {current}");
        return Ok(());
    };
    println!("有新版本 {}，当前是 {current}", release.version);
    if !install {
        return Ok(());
    }
    let running = instance::is_running().unwrap_or(false);
    let program = update::install(&release)?;
    println!("已更新到 {}", release.version);
    if running {
        autostart::start(&program)?;
        println!("已重新启动后台程序");
    }
    Ok(())
}

fn set_folder(path: &str) -> Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("无法创建文件夹 {path}"))?;
    let mut config = Config::load()?;
    let folder = std::path::absolute(path)?;
    println!("收到的文件将存放在 {}。若正在运行，重启后生效。", folder.display());
    config.folder = Some(folder);
    config.save()?;
    Ok(())
}

fn save(config: &Config, force: bool) -> Result<()> {
    let path = config_path()?;
    if path.exists() && !force {
        bail!("{} 已存在；如要覆盖（旧密钥将丢失），请加 --force", path.display());
    }
    config.save()?;
    Ok(())
}

fn show_link(config: &Config) -> Result<()> {
    let link = config.link();
    // 终端通常是深色背景，反色后二维码才是“白底黑码”。
    let image = QrCode::new(link.as_bytes())?
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .build();
    println!("{image}\n\n{link}\n");
    println!("链接包含密钥，等同于密码：不要发到公开场合。");
    Ok(())
}
