# ClipSync

在 Linux、Windows 和 Android 之间同步剪贴板中的文本和截图，并互相发送文件。用你自己的 Cloudflare Worker 中转，内容端到端加密，推送到 Git 即可自动部署。

```
Linux (Rust) ──┐
Windows (Rust) ─┼── WebSocket / HTTPS（密文）── Cloudflare Worker + Durable Object
Android (Kotlin)┘
```

| 目录 | 内容 |
| --- | --- |
| `worker/` | 中转服务（TypeScript） |
| `client/` | Linux 和 Windows 客户端（Rust，同一套代码） |
| `android/` | Android 应用（Kotlin，Android 8.0 以上） |
| `scripts/` | deb 打包脚本和多端联调测试，由 CI 执行 |

## 1. 部署 Worker

先把本项目推送到你的 GitHub 仓库，然后二选一。

### 方式 A：在 Cloudflare 控制台连接 Git（推荐）

1. 打开 Cloudflare 控制台的 **Workers & Pages**，选择创建，再选择导入 Git 仓库，选中本仓库。
2. Worker 名称填 `clipsync-relay`，必须与 `worker/wrangler.jsonc` 中的 `name` 一致。
3. 根目录（Root directory）填 `worker`，构建命令留空，部署命令用 `npx wrangler deploy`。

之后每次推送到 `main` 都会自动部署。

如果仓库是公开的，请改用方式 B：Cloudflare 会在每个提交上留下构建链接，其中含有你的账户 ID，任何人都能看到。

### 方式 B：用 GitHub Actions 部署

在仓库的 **Settings → Secrets and variables → Actions** 中添加：

- Variable：`DEPLOY_WITH_ACTIONS` = `true`
- Secret：`CLOUDFLARE_API_TOKEN`（用“Edit Cloudflare Workers”模板创建）
- Secret：`CLOUDFLARE_ACCOUNT_ID`

之后推送到 `main` 的 Worker 改动会自动部署；第一次可以在 Actions 页面手动运行 **Deploy Worker**。

### 检查与域名

打开 `https://clipsync-relay.<你的子域>.workers.dev/`，看到 `clipsync relay ok` 就说明部署成功。

`workers.dev` 在中国大陆的网络中经常无法访问。遇到这种情况，请在 Worker 的 **Settings → Domains & Routes** 中绑定自己的域名，并在下文使用该域名。客户端不读取代理设置。

## 2. 获取客户端

打开 [最新版本](https://github.com/zlylong/clipsync/releases/latest)，里面列出了每一端的最新安装包。各端分开发布，没有改动的不会重新发布，所以版本号可以不同，不影响互相同步。

`main` 上的最新构建也可以在 GitHub Actions 的 **CI** 运行结果里下载，只包含那次有改动的客户端：

| 产物 | 适用 |
| --- | --- |
| `clipsync-linux-x64`、`clipsync-linux-arm64` | Linux，内含 deb 安装包和免安装的 tar.gz |
| `clipsync-windows-x64` | 使用 Intel 或 AMD 处理器的 Windows |
| `clipsync-windows-arm64` | ARM 版 Windows 11 |
| `clipsync-android` | Android APK |

发布时先修改版本号（Windows 和 Linux 在 `client/Cargo.toml`，Android 在 `android/app/build.gradle.kts`），再推送标签：`windows-v1.2.3`、`linux-v1.2.3` 或 `android-v1.2.3` 只打包并发布那一端，`v1.2.3` 会发布全部三端。自上次发布以来没有改动的客户端会被拒绝发布。

也可以自行编译客户端：`cd client && cargo build --release`，需要 Rust 1.92 以上。Linux 上还需要 `libgtk-3-dev`、`libwebkit2gtk-4.1-dev` 和 `libdbus-1-dev`，编译后把 `clipsyncw` 改名为 `clipsync-gui`，与 `clipsync` 放在同一目录。

## 3. 配对

### Windows

1. 解压下载的压缩包，把 `clipsyncw.exe` 和 `clipsync.exe` 放到同一个固定目录，例如 `C:\Users\<用户名>\ClipSync`。
2. 双击 `clipsyncw.exe`。第一台设备填写 Worker 地址并点“创建”；如果已有配对好的设备，就粘贴配对链接并点“配对”。
3. 打开“登录时自动启动”。

关闭窗口后，程序继续在任务栏右侧的托盘中运行。左键点图标打开设置，右键可以暂停或退出。图标的颜色和形状表示状态：

| 图标 | 状态 |
| --- | --- |
| 蓝色剪贴板 | 已连接 |
| 灰色剪贴板 | 正在连接，或尚未配对 |
| 灰色暂停符号 | 已暂停，重启后仍保持暂停 |
| 橙色感叹号 | 连接断开或无法同步，设置窗口中会显示原因 |

Windows 11 默认把新图标收进 `^` 菜单，把它拖到任务栏上即可一直显示。设置窗口需要 Microsoft Edge WebView2 运行时，Windows 11 通常已自带。

### Linux

Debian 12、Ubuntu 22.04 及更新的版本可以安装 deb 包（在下载目录中执行，ARM 设备把 `amd64` 换成 `arm64`）：

```
sudo apt install ./clipsync_1.3.0_amd64.deb
```

然后在应用菜单中打开 ClipSync，配对方式与 Windows 相同，并打开“登录时自动启动”。关闭窗口后，程序继续在顶栏右侧运行，图标的含义与上表相同，点图标可以打开设置、暂停或退出。

其他发行版解压 `tar.gz`，把 `clipsync` 和 `clipsync-gui` 放到 `PATH` 中的同一个固定目录。图形界面需要 GTK 3、WebKitGTK（`webkit2gtk-4.1`）和 `libdbus`。配对后执行 `clipsync install`，会加入应用菜单、设置登录时自动启动并立即运行；缺少这些库时，程序在后台以没有界面的方式同步。

Ubuntu 的 GNOME 自带显示顶栏图标的扩展。其他发行版的 GNOME 需要安装 AppIndicator 扩展才会显示图标；没有图标时，从应用菜单打开 ClipSync 即可。

### 命令行

Windows 和 Linux 都可以只用命令行。在第一台电脑上生成密钥：

```
clipsync init https://clipsync-relay.<你的子域>.workers.dev
clipsync install
```

`init` 会显示配对链接和二维码，`install` 会设置登录时自动启动并立即在后台运行。

在其他电脑上（链接含有 `&`，必须加引号）：

```
clipsync pair "clipsync://pair?key=...&server=..."
clipsync install
```

### Android

安装 APK 并打开应用，点“扫码配对”，对准电脑上的二维码并确认。也可以把配对链接粘贴到应用里，点“配对”。

### 其他命令

`clipsync link` 再次显示链接，`clipsync devices` 列出其他设备，`clipsync run` 在前台运行以查看日志，`clipsync stop` 停止，`clipsync uninstall` 取消自动启动。后台日志在 `~/.config/clipsync/clipsync.log`（Windows 为 `%APPDATA%\clipsync\clipsync.log`），其中不含剪贴板内容。

## 4. 发送文件和截图

**截图和图片**：在电脑上截图到剪贴板，或复制图片，就会自动同步到其他设备的剪贴板，可以直接粘贴。不需要时可在设置窗口中关闭“同步截图和图片”。

**文件**：发送时会问你发给哪台设备，也可以选“所有设备”。收到的设备自动保存。

| 系统 | 发送方式 | 默认存放位置 | 更改位置 |
| --- | --- | --- | --- |
| Windows | 右键点文件，选“发送到我的设备（ClipSync）” | `下载\ClipSync` | 设置窗口的“文件”一栏 |
| Linux | 在 GNOME 的“文件”中右键点文件，选“脚本”→“发送到我的设备（ClipSync）”，或执行 `clipsync send [--to 设备名称] <文件>...` | `下载/ClipSync` | 设置窗口的“文件”一栏，或 `clipsync folder <路径>` |
| Android | 分享文件，选“发送到我的设备” | `下载/ClipSync`（Android 8 和 9 为应用自己的文件夹） | 应用中的“更改存放位置” |

- 单个文件不超过 100 MB，这是 Cloudflare 免费和 Pro 套餐对单次上传的上限。
- 中转只把文件保留 1 小时，离线更久的设备收不到。保留中的文件合计超过 500 MB 时，先删除最旧的。
- 设备列表列出 7 天内连接过的设备，在线的排在前面；卸载或不再使用的设备离线 7 天后自动消失。电脑上的设备名称可以在设置窗口的“本机”一栏修改；手机使用系统设置中的设备名称（“关于手机”里的名称），取不到时使用型号。
- 只有一台设备时、中转是旧版本时，以及其他设备都是 1.4.0（Android 1.3.0）之前的版本时，文件和以前一样发给所有设备。旧版本的设备不认识“指定的设备”，会收下所有文件。
- 不能发送文件夹，请先压缩。
- Windows 11 中，这个菜单项在“显示更多选项”里，按住 Shift 点右键可以直接看到。一次最多选 15 个文件。如果移动了 `clipsyncw.exe`，请在设置窗口中重新打开这一项。
- 从 Android 分享图片时，图片会进入所选设备的剪贴板；超过 30 MB 的图片作为文件发送。

## 5. 断网和离线时

- 复制的内容由中转确认收到后才算发送成功，设置窗口、日志和 Android 的“已发送”提示都以此为准。5 秒内没有确认（内容较大时会多等一些）就重新连接并重发，不会重复写入。
- 离线时复制的文本，以及在电脑上复制的图片，会在恢复连接后发送。只保留最新的一份；如果其他设备在此期间复制了更新的内容，就不再发送旧的。先后顺序按各设备的系统时间判断，所以请保持时间准确。
- 设备离线时错过的内容会在重连后补收，中转保留 1 小时。
- 中转不会告诉你某台设备是否已经收到。
- Android 上分享的图片和文件，以及各系统发送的文件，重试几次仍失败就会提示，需要重新发送。

## 6. 更新

客户端每天向 GitHub 查询一次新版本，发现后提示你，由你决定何时更新。配对和设置都会保留。

电脑端只安装带有发布者签名的更新（1.3.5 起）：版本信息用 Ed25519 签名，公钥写在客户端里，下载的文件要与签过名的 SHA-256 一致。Android 由系统检查 APK 的签名。

| 系统 | 更新方式 | 关闭自动检查 |
| --- | --- | --- |
| Windows | 在托盘右键菜单或设置窗口底部点“更新到 …”，程序会自动替换并重启 | 设置窗口的“每天检查一次新版本” |
| Linux | 在顶栏图标的菜单或设置窗口底部点“更新到 …”，或执行 `clipsync update`；用 deb 安装的会询问管理员密码 | 同上；没有图形界面时，把配置文件 `config.json` 中的 `updates` 改为 `false`，然后重启客户端 |
| Android | 点通知，或在应用顶部点“更新到 …”，再在系统的安装界面确认 | 应用中的“每天检查一次新版本” |

- 1.0.1 及更早的版本没有这项功能，需要先手动安装一次新版本。
- Linux 1.2.0 及更早的免安装版（tar.gz）自动更新后还没有图形界面，需要重新下载一次压缩包。deb 安装的不受影响。
- 查询会让 GitHub 看到你的 IP 地址和客户端版本号，不会发送其他信息。
- 如果 Fork 了本仓库，请把 `client/src/update.rs` 和 `Updater.kt` 中的地址改成你自己的仓库，并按下面的“更新的签名”换成你自己的密钥。

## Android 的限制

**接收是自动的，发送需要点一下。** 从 Android 10 起，系统禁止后台应用读取剪贴板。复制后可以任选一种方式发送：

- 通知里的“发送剪贴板”
- 快捷设置里的“发送剪贴板”磁贴（需先手动添加）
- 选中文字后，在弹出菜单里选“发送到我的设备”
- 在分享菜单里选“发送到我的设备”

收到的截图和文件会自动处理。手机上的截图需要从分享菜单发送，系统同样不允许后台读取。

另外请在应用里点“允许后台持续运行”，否则息屏后系统可能断开连接。部分厂商的系统还需要在设置中允许自启动。

### 自动发送（实验性）

用电脑上的 adb 授权后，应用可以在复制时自动发送：

```
adb shell pm grant dev.clipsync.app android.permission.READ_LOGS
adb shell appops set dev.clipsync.app SYSTEM_ALERT_WINDOW allow
adb shell am force-stop dev.clipsync.app
```

然后重新打开应用，在系统询问时允许访问设备日志，直到应用底部显示“自动发送：已生效”。

Android 13 以上，每次重启手机或应用后都要重新允许一次，这是系统的限制。未生效时，ClipSync 的常驻通知会提示“自动发送未生效”，点按通知并选择允许即可。如果没有询问，请过一分钟再试。

小米手机（HyperOS、MIUI）还需要：

- 执行第一条命令前，在开发者选项中打开“USB 调试（安全设置）”，否则授权会被拒绝。用完后建议关闭。
- 在 ClipSync 的应用设置中允许“后台弹出界面”，否则系统可能阻止自动读取剪贴板。
- 在同一处打开“自启动”，否则应用被系统结束或手机重启后不会自动恢复同步。

它的原理是：通过系统日志得知剪贴板有变化，再短暂打开一个透明界面来读取。因此复制时当前应用会瞬间失去焦点，键盘可能收起，约半秒内的按键也可能没有反应。`READ_LOGS` 权限能看到所有应用的日志，不需要这项功能就不要授予。

## Linux 的限制

- 在 GNOME 的 Wayland 会话中，程序坞里的图标固定不变，连接状态只显示在顶栏图标上。
- X11，以及支持 data-control 协议的 Wayland 桌面（如 KDE Plasma、Sway、Hyprland）可以直接使用。
- 在 Wayland 上每 2 秒检查一次剪贴板中的图片，因此截图可能稍晚才同步。
- GNOME 的 Wayland 会话不提供该协议，客户端会自动改走 XWayland，不需要安装 GNOME 插件。已在 Ubuntu 26.04（GNOME 50）的容器中测过文本、图片和截图的双向同步：文本不到 1 秒，截图约 2 秒。系统中需要有 `xwayland`，Ubuntu 桌面版默认已安装。

## 安全

- 密钥是随机生成的 256 位数据，只存在于你的设备和配对链接中。**配对链接等同于密码。**
- 文本、图片和文件（包括文件名）都用 AES-256-GCM 加密。加密密钥和连接令牌由 HKDF-SHA256 分别派生，Worker 只见到令牌和密文，无法解密。Cloudflare 仍能看到连接的 IP、时间和内容大小。
- 设备名称和文件发给哪些设备同样是密文。Worker 只知道每台设备的随机标识和它最后在线的时间，设备离线 7 天后删除。可在 `wrangler.jsonc` 中用 `DEVICE_TTL_SECONDS` 修改。
- 为了让刚上线的设备补收，Worker 会把最近一条密文保留 1 小时。可在 `wrangler.jsonc` 中修改 `CLIP_TTL_SECONDS`，设为 `"0"` 则不保存。图片和文件的密文默认也保留 1 小时，由 `FILE_TTL_SECONDS` 控制，设为 `"0"` 则禁用图片和文件传输。
- 收到的文件来自你自己的设备，但不会经过病毒扫描，打开前请自行确认。Windows 上收到的文件带有“来自其他电脑”的标记，与浏览器下载的文件一样：打开其中的程序时系统会先提醒，Office 文档会以受保护的视图打开。
- 中转无法用旧内容覆盖新内容：各设备只接受比自己已有的更新的文本和图片，7 天以前发出的文件不接收。各端都要更新到 Windows/Linux 1.4.1、Android 1.3.2 或更高的版本才完全有效；与旧版本混用时，如果两台设备的时钟相差较大，旧版本发出的内容可能被当作旧内容而不采用。
- 指定接收设备只决定由谁下载，不是访问控制：所有配对的设备都持有密钥。
- 带有“不要记录”标记的内容不会自动发送。Windows 和 Android 识别系统的标记；Linux 识别 KeePassXC 等密码管理器使用的 `x-kde-passwordManagerHint` 标记。**不带这种标记的程序复制的密码仍会被同步**，请留意你用的密码管理器是否支持。
- Android 的密钥不随云备份或换机迁移带到新手机，换手机后请重新配对。
- 如果某台设备丢失，请在一台电脑上执行 `clipsync init <地址> --force` 生成新密钥，再重新配对所有设备。

默认情况下，知道 Worker 地址的人都能用它中转自己的数据（看不到你的内容，但会占用你的额度；他们存下的内容到期后会全部清除）。要只允许自己使用，先执行 `clipsync room` 得到房间 ID，再到 `worker/` 目录执行：

```
npx wrangler secret put ALLOWED_ROOMS
```

多个房间 ID 用逗号分隔。更换密钥后需要同时更新这里。

## 其他限制

- 单条文本加密后上限约 1 MB，相当于约 700 KB 文本。
- Cloudflare 免费套餐对每天的请求数和写入次数有限额，个人日常使用一般远达不到。
- 启动时已在剪贴板里的内容不会发送，只同步之后的变化。
- 同一密钥最多同时连接 32 台设备。

## APK 签名（可选，建议）

不配置时，CI 构建的是 debug 包，每次签名不同，升级前必须先卸载旧版。要使用固定签名，请在 Linux 或 WSL 中生成一次证书：

```
openssl req -x509 -newkey rsa:3072 -sha256 -days 10000 -nodes -subj "/CN=ClipSync" -keyout key.pem -out cert.pem
openssl pkcs12 -export -name clipsync -inkey key.pem -in cert.pem -out release.p12
base64 -w0 release.p12
```

把最后一条命令的输出存为仓库的 Secret `ANDROID_KEYSTORE_BASE64`，把导出时设置的密码存为 `ANDROID_KEYSTORE_PASSWORD`。妥善备份 `release.p12`，然后删除 `key.pem`。

## 更新的签名（使用自己的仓库发布时需要）

电脑端只安装用 `client/src/update.rs` 的 `KEYS` 中列出的公钥签过名的更新。在 Linux 或 WSL 中生成一次密钥：

```
openssl genpkey -algorithm ed25519 -out update-signing-key.pem
openssl pkey -in update-signing-key.pem -pubout -outform DER | tail -c 32 | od -An -tx1 | tr -d ' \n'
```

把 `update-signing-key.pem` 的内容存为仓库的 Secret `UPDATE_SIGNING_KEY`，把第二条命令输出的公钥写进 `KEYS`。发布时 CI 会先核对两者是否一致。

请妥善备份这个文件：丢失后，已安装的客户端不会再接受任何更新，只能手动重装。要更换密钥，先用旧密钥发布一个同时列出新旧公钥的版本，等各台设备都更新后再只用新密钥。

## 开发

```
cd worker && npm install && npm run dev     # 本地中转，http://127.0.0.1:8787
cd worker && npm test                       # 另开终端，对本地中转做集成测试
cd client && cargo test
bash scripts/e2e.sh "$PWD/client/target/release/clipsync"   # 需要 Xvfb、xclip 和 ImageMagick
```

`client/src/protocol.rs` 和 `android/.../Protocol.kt` 实现同一套加密格式，修改时必须同步，两边的单元测试使用同一组向量。
