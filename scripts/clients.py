#!/usr/bin/env python3
"""决定构建和发布哪些客户端。各端分开发布，没有改动的不打包。由 CI 执行。

clients.py plan                               输出本次需要构建的部分
clients.py manifest <标签> <客户端> <文件夹>    输出该客户端的更新信息
clients.py publish <标签> <文件夹>              创建 GitHub Release，并更新“最新版本”页面

标签的写法：windows-v1.2.3、linux-v1.2.3 或 android-v1.2.3；v1.2.3 表示三端一起发布。
"""
import hashlib
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
NAMES = {"windows": "Windows", "linux": "Linux", "android": "Android"}
FILES = {
    "windows": ["clipsync-windows-*.zip"],
    "linux": ["clipsync_*.deb", "clipsync-linux-*.tar.gz"],
    "android": ["clipsync-android*.apk"],
}
# 用较旧的 Ubuntu 构建，以兼容更多发行版的 glibc。
BUILDS = [
    {"name": "linux-x64", "os": "ubuntu-22.04", "target": "x86_64-unknown-linux-gnu", "native": True, "deb": "amd64"},
    {"name": "linux-arm64", "os": "ubuntu-22.04-arm", "target": "aarch64-unknown-linux-gnu", "native": True, "deb": "arm64"},
    {"name": "windows-x64", "os": "windows-latest", "target": "x86_64-pc-windows-msvc", "native": True},
    {"name": "windows-arm64", "os": "windows-latest", "target": "aarch64-pc-windows-msvc", "native": False},
]
# 改动的文件影响哪些部分，取第一个匹配的。联调测试用 Linux 客户端，所以改动 Worker 时也要构建它。
PATHS = [
    (r"\.github/workflows/ci\.yml|scripts/clients\.py", {"worker", "linux", "windows", "android"}),
    (r"worker/", {"worker", "linux"}),
    (r"android/", {"android"}),
    (r"client/(build|src/(balloon|explorer|signal))\.rs", {"windows"}),
    (r"client/src/(desktop|nautilus|signal_linux)\.rs", {"linux"}),
    (r"client/", {"linux", "windows"}),
    (r"scripts/(build-deb|e2e)\.sh", {"linux"}),
    (r"scripts/update-test\.sh", {"linux", "windows"}),
]
# 只改了版本号不算改动。
VERSIONS = {
    "client/Cargo.toml": r"version = ",
    "android/app/build.gradle.kts": r"\s*version(Code|Name) = ",
}
# 固定不变的发布页，存放各端的最新版本信息，客户端从这里检查更新。
LATEST = "updates"


def run(*command):
    return subprocess.run(command, cwd=ROOT, check=True, stdout=subprocess.PIPE, encoding="utf-8").stdout


def parse_tag(tag):
    match = re.fullmatch(r"(?:(windows|linux|android)-)?v(\d+\.\d+\.\d+)", tag)
    if not match:
        sys.exit(f"无法识别的标签 {tag}")
    return [match[1]] if match[1] else list(NAMES), match[2]


def changed(old, new):
    """两个提交之间有改动的部分。"""
    parts = set()
    for path in run("git", "-c", "core.quotePath=false", "diff", "--name-only", old, new).splitlines():
        if path in VERSIONS:
            lines = run("git", "diff", "-U0", old, new, "--", path).splitlines()
            lines = [line[1:] for line in lines if re.match(r"\+(?!\+\+ )|-(?!-- )", line)]
            if all(re.match(VERSIONS[path], line) for line in lines):
                continue
        parts |= next((found for pattern, found in PATHS if re.match(pattern, path)), set())
    return parts


def check_release(tag):
    """标签要与代码中的版本号一致，并且所含的每一端都有改动。"""
    clients, version = parse_tag(tag)
    for client in clients:
        path = "android/app/build.gradle.kts" if client == "android" else "client/Cargo.toml"
        field = "versionName" if client == "android" else "version"
        if not re.search(rf'^\s*{field} = "{re.escape(version)}"$', (ROOT / path).read_text("utf-8"), re.M):
            sys.exit(f"{path} 中的版本号不是 {version}")
        previous = subprocess.run(
            ["git", "describe", "--tags", "--abbrev=0", "--match", f"{client}-v*", "--match", "v*", f"{tag}^"],
            cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, encoding="utf-8",
        ).stdout.strip()
        if previous and client not in changed(previous, tag):
            sys.exit(f"{NAMES[client]} 客户端自 {previous} 以来没有改动，不需要发布")
    return clients


def plan():
    everything = {"worker", *NAMES}
    ref, before = os.environ["GITHUB_REF"], os.environ.get("BEFORE", "")
    if ref.startswith("refs/tags/"):
        parts = set(check_release(ref.removeprefix("refs/tags/")))
    elif before.strip("0") and subprocess.run(["git", "cat-file", "-e", before], cwd=ROOT).returncode == 0:
        parts = changed(before, "HEAD")
    else:
        parts = everything  # 手动运行，或者没有可以比较的提交。
    for part in sorted(everything):
        print(f"{part}={str(part in parts).lower()}")
    print("builds=" + json.dumps([build for build in BUILDS if build["name"].split("-")[0] in parts]))


def packages(client, folder):
    return sorted(file for pattern in FILES[client] for file in pathlib.Path(folder).glob(pattern))


def manifest(tag, files):
    sums = {file.name: hashlib.sha256(file.read_bytes()).hexdigest() for file in files}
    return json.dumps({"version": parse_tag(tag)[1], "tag": tag, "files": sums}, indent=2) + "\n"


def latest_notes(folder, address):
    rows = ["各端分开发布，这里总是列出每一端的最新版本。", "", "| 系统 | 版本 | 下载 |", "| --- | --- | --- |"]
    for client, name in NAMES.items():
        file = folder / f"{client}.json"
        if file.exists():
            info = json.loads(file.read_text("utf-8"))
            links = "<br>".join(f"[{f}]({address}/releases/download/{info['tag']}/{f})" for f in info["files"])
            rows.append(f"| {name} | [{info['version']}]({address}/releases/tag/{info['tag']}) | {links} |")
    return "\n".join([*rows, "", "下面的 json 文件供客户端检查更新，不需要下载。", ""])


def publish(tag, folder):
    clients, version = parse_tag(tag)
    files = {client: packages(client, folder) for client in clients}
    for client in clients:
        if not files[client]:
            sys.exit(f"缺少 {NAMES[client]} 的安装包")
    title = f"ClipSync {version}" + (f"（{NAMES[clients[0]]}）" if len(clients) == 1 else "")
    every = [str(file) for client in clients for file in files[client]]
    run("gh", "release", "create", tag, *every, "--title", title, "--generate-notes", "--latest=false")

    with tempfile.TemporaryDirectory() as temporary:
        folder = pathlib.Path(temporary)
        for client in clients:
            (folder / f"{client}.json").write_text(manifest(tag, files[client]), "utf-8")
        if len(clients) == len(NAMES):
            # 1.1.0 的客户端只认识这个文件，并且要求三端在同一个版本中。
            (folder / "update.json").write_text(manifest(tag, sum(files.values(), [])), "utf-8")
        if subprocess.run(["gh", "release", "view", LATEST], cwd=ROOT, capture_output=True).returncode:
            run("gh", "release", "create", LATEST, "--title", "ClipSync 最新版本", "--notes", "", "--latest")
        run("gh", "release", "upload", LATEST, "--clobber", *map(str, sorted(folder.iterdir())))
        # 上传之后再取回全部信息，这样几端同时发布时，最后完成的总能看到其他端的新版本。
        run("gh", "release", "download", LATEST, "--clobber", "--pattern", "*.json", "--dir", temporary)
        address = f"https://github.com/{os.environ['GH_REPO']}"
        (folder / "notes.md").write_text(latest_notes(folder, address), "utf-8")
        run("gh", "release", "edit", LATEST, "--notes-file", str(folder / "notes.md"), "--latest")


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")
    match sys.argv[1:]:
        case ["plan"]:
            plan()
        case ["manifest", tag, client, folder]:
            sys.stdout.write(manifest(tag, packages(client, folder)))
        case ["publish", tag, folder]:
            publish(tag, folder)
        case _:
            sys.exit(__doc__)
