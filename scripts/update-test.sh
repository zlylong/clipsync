#!/usr/bin/env bash
# 测试更新：在本地模拟发布页面，让客户端把自己更新到“99.0.0”。Linux 和 Windows（Git Bash）通用。
# 更新信息用临时生成的密钥签名，需要 openssl。
# Linux 需要 Xvfb，并且要在 D-Bus 会话中运行；测试 deb 时还需要免密码的 sudo。
# 用法：scripts/update-test.sh <clipsync 可执行文件>
set -euo pipefail

bin=$(realpath "$1")
root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
python=$(command -v python3 || command -v python)
[ "${OS:-}" = Windows_NT ] && client=windows || client=linux
release=$tmp/www/download/$client-v99.0.0
manifest=$tmp/www/download/updates/$client.signed.json
app=$tmp/app
pids=()
export CLIPSYNC_CONFIG_DIR=$tmp/config CLIPSYNC_RELEASES_URL=http://127.0.0.1:8790
UPDATE_SIGNING_KEY=$(openssl genpkey -algorithm ed25519)
export UPDATE_SIGNING_KEY
CLIPSYNC_UPDATE_KEY=$("$python" "$root/scripts/clients.py" key)
export CLIPSYNC_UPDATE_KEY
log=$CLIPSYNC_CONFIG_DIR/clipsync.log

cleanup() {
  status=$?
  if [ "$status" -ne 0 ]; then
    for file in "$log" "$tmp"/*.log; do echo "--- $file"; cat "$file" || true; done
    ls -la "$app" "$CLIPSYNC_CONFIG_DIR" || true
  fi
  "$bin" stop > /dev/null 2>&1 || true
  kill "${pids[@]}" 2> /dev/null || true
  rm -rf "$tmp" || true
  exit "$status"
}
trap cleanup EXIT

check() { # <说明> <命令...>
  local what=$1
  shift
  if "$@" > /dev/null 2>&1; then echo "ok: $what"; else echo "FAILED: $what" >&2; exit 1; fi
}
wait_for() { # <说明> <命令...>：最多等 60 秒
  local what=$1
  shift
  for _ in $(seq 300); do
    if "$@" > /dev/null 2>&1; then echo "ok: $what"; return; fi
    sleep 0.2
  done
  echo "FAILED: $what" >&2
  exit 1
}
publish() { # <版本号>
  mkdir -p "$(dirname "$manifest")"
  "$python" "$root/scripts/clients.py" signed "$client-v$1" "$client" "$release" > "$manifest"
}
says() { # <预期输出> <命令...>
  local expected=$1
  shift
  "$@" > "$tmp/output.log" 2>&1 || true
  grep -qF "$expected" "$tmp/output.log"
}
pid() { cat "$CLIPSYNC_CONFIG_DIR/clipsync.pid"; }
restarted() { [ "$(pid)" != "$old" ]; }

# “新版本”就是在末尾多了几个字节的当前版本，这不影响运行。
mkdir -p "$tmp/new" "$app" "$release" "$CLIPSYNC_CONFIG_DIR"
if [ "${OS:-}" = Windows_NT ]; then
  programs="clipsync.exe clipsyncw.exe"
else
  programs="clipsync clipsync-gui"
fi
name=${programs%% *}
for program in $programs; do
  cp "$(dirname "$bin")/$program" "$app/"
  { cat "$app/$program"; printf 'newer'; } > "$tmp/new/$program"
  chmod +x "$tmp/new/$program"
done
# 有这个文件，程序才理会上面两个测试用的环境变量。
touch "$app/clipsync-test-updates"
updated() { for program in $programs; do cmp "$app/$program" "$tmp/new/$program" || return 1; done; }
untouched() { for program in $programs; do cmp "$app/$program" "$(dirname "$bin")/$program" || return 1; done; }

if [ "${OS:-}" = Windows_NT ]; then
  (cd "$tmp/new" && 7z a "$(cygpath -w "$release/clipsync-windows-x64.zip")" $programs > /dev/null)
else
  tar -czf "$release/clipsync-linux-x64.tar.gz" -C "$tmp/new" $programs
  Xvfb :97 -screen 0 320x240x8 > "$tmp/xvfb.log" 2>&1 &
  pids+=($!)
  export DISPLAY=:97
  wait_for "display" test -S /tmp/.X11-unix/X97
  # 代替桌面通知程序，记录收到的内容。
  mkdir "$tmp/tools"
  printf '#!/bin/sh\necho "$@" >> "%s/notices.log"\n' "$tmp" > "$tmp/tools/notify-send"
  chmod +x "$tmp/tools/notify-send"
  export PATH=$tmp/tools:$PATH
  "$app/clipsync" init http://127.0.0.1:9 > /dev/null # 没有中转，只测试更新
fi

"$python" -m http.server 8790 --bind 127.0.0.1 --directory "$tmp/www" > "$tmp/http.log" 2>&1 &
pids+=($!)
wait_for "release page is up" curl -sf "$CLIPSYNC_RELEASES_URL/"

check "no release yet" says "无法查询新版本" "$app/$name" update --check
current=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/client/Cargo.toml" | head -1)
publish "$current"
check "already the latest version" says "已是最新版本 $current" "$app/$name" update
publish 99.0.0
check "a new version is found" says "有新版本 99.0.0，当前是 $current" "$app/$name" update --check

sed -i 's/99\.0\.0/99.0.1/g' "$manifest"
check "changed update data is rejected" says "签名无效" "$app/$name" update --check
check "it is not installed either" says "签名无效" "$app/$name" update
(UPDATE_SIGNING_KEY=$(openssl genpkey -algorithm ed25519) publish 99.0.0)
check "update data signed by someone else is rejected" says "签名无效" "$app/$name" update
publish 99.0.0
check "only the built-in key counts outside tests" says "签名无效" env -u CLIPSYNC_UPDATE_KEY "$app/$name" update
check "nothing was replaced" untouched

# 更新信息是在此之前签名的，所以其中的校验和对不上。
for archive in "$release"/*; do printf 'x' >> "$archive"; done
check "a damaged download is rejected" says "校验失败，没有安装" "$app/$name" update
check "nothing was replaced" untouched
for archive in "$release"/*; do truncate -s -1 "$archive"; done

publish 99.0.0
if [ "${OS:-}" = Windows_NT ]; then
  "$app/clipsyncw.exe" --tray &
else
  "$app/clipsync" run --background &
fi
pids+=($!)
wait_for "client is running" test -s "$CLIPSYNC_CONFIG_DIR/clipsync.pid"
wait_for "the running client finds the new version" grep -q "发现新版本 99.0.0" "$log"
if [ "${OS:-}" != Windows_NT ]; then
  check "the graphical interface is used" cmp "/proc/$(pid)/exe" "$app/clipsync-gui"
  wait_for "a notification is shown" grep -q "有新版本 99.0.0" "$tmp/notices.log"
fi

old=$(pid)
check "update" says "已重新启动后台程序" "$app/$name" update
check "the programs were replaced" updated
wait_for "the new version reports the update" grep -q "已更新到" "$log"
if [ "${OS:-}" = Windows_NT ]; then
  wait_for "the old programs are deleted" test ! -e "$app/clipsync.exe.old" -a ! -e "$app/clipsyncw.exe.old"
fi
wait_for "the client was restarted" restarted
check "only the new one is running" says "已停止" "$app/$name" stop
check "no temporary files are left" test -z "$(ls -A "$app" | grep -vE '^clipsync(w?\.exe|-gui|-test-updates)?$')"

if [ "${OS:-}" != Windows_NT ] && dpkg -S "$bin" > /dev/null 2>&1; then
  mkdir -p "$tmp/source/client" "$tmp/source/scripts"
  sed 's/^version = ".*"/version = "99.0.0"/' "$root/client/Cargo.toml" > "$tmp/source/client/Cargo.toml"
  cp "$root/README.md" "$tmp/source/"
  cp "$root/scripts/build-deb.sh" "$tmp/source/scripts/"
  bash "$tmp/source/scripts/build-deb.sh" "$tmp/new" amd64 "$release" > /dev/null
  publish 99.0.0
  sudo touch "$(dirname "$bin")/clipsync-test-updates"
  check "update the deb package" says "已更新到 99.0.0" "$bin" update
  sudo rm "$(dirname "$bin")/clipsync-test-updates"
  check "the package manager knows the new version" test "$(dpkg-query -W -f '${Version}' clipsync)" = 99.0.0
  for program in $programs; do
    check "the installed $program was replaced" cmp "$(dirname "$bin")/$program" "$tmp/new/$program"
  done
fi
echo "all good"
