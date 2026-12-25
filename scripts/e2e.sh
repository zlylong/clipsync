#!/usr/bin/env bash
# 多端联调：本地运行 Worker，用三个独立的虚拟 X 显示器模拟三台设备。
# 依赖：Xvfb、xclip、ImageMagick、curl、Node，且已在 worker/ 中执行过 npm install。
# 用法：scripts/e2e.sh <clipsync 可执行文件的绝对路径>
set -euo pipefail

bin=$1
root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
pids=()
unset WAYLAND_DISPLAY

cleanup() {
  status=$?
  if [ "$status" -ne 0 ]; then
    for log in "$tmp"/*.log; do echo "--- $log"; cat "$log"; done
  fi
  kill "${pids[@]}" 2> /dev/null || true
  rm -rf "$tmp"
  exit "$status"
}
trap cleanup EXIT

# wait_for <说明> <命令...>：最多等 30 秒
wait_for() {
  local what=$1
  shift
  for _ in $(seq 150); do
    if "$@" > /dev/null 2>&1; then
      echo "ok: $what"
      return 0
    fi
    sleep 0.2
  done
  echo "FAILED: $what" >&2
  return 1
}

copy() { printf '%s' "$2" | DISPLAY=$1 xclip -selection clipboard > /dev/null 2>&1; }
has() { [ "$(DISPLAY=$1 timeout 2 xclip -selection clipboard -o 2> /dev/null)" = "$2" ]; }

start_display() {
  Xvfb "$1" -screen 0 320x240x8 > "$tmp/xvfb$1.log" 2>&1 &
  pids+=($!)
  wait_for "display $1" test -S "/tmp/.X11-unix/X${1#:}"
}

start_client() { # <名称> <显示器>
  DISPLAY=$2 CLIPSYNC_CONFIG_DIR="$tmp/$1" "$bin" run > "$tmp/$1.log" 2>&1 &
  pids+=($!)
  wait_for "client $1 connected" grep -q 已连接 "$tmp/$1.log"
}

cd "$root/worker"
node_modules/.bin/wrangler dev --port 8787 > "$tmp/wrangler.log" 2>&1 &
pids+=($!)
cd "$root"
wait_for "relay is up" curl -sf http://127.0.0.1:8787/

for display in :91 :92 :93; do start_display "$display"; done

link=$(CLIPSYNC_CONFIG_DIR="$tmp/a" "$bin" init http://127.0.0.1:8787 | grep '^clipsync://')
CLIPSYNC_CONFIG_DIR="$tmp/b" "$bin" pair "$link"
CLIPSYNC_CONFIG_DIR="$tmp/c" "$bin" pair "$link"
for name in a b c; do CLIPSYNC_CONFIG_DIR="$tmp/$name" "$bin" folder "$tmp/$name/files" > /dev/null; done
# 设备名称默认是主机名，几台模拟设备会重名。
name_device() { sed -i -E "s/(\"device\": *)\"[^\"]*\"/\1\"设备$1\"/" "$tmp/$1/config.json"; }
for name in a b c; do name_device "$name"; done
start_client a :91
start_client b :92

first=$'你好，剪贴板\n第二行 & "quotes"'
copy :91 "$first"
wait_for "a -> b" has :92 "$first"

second="reply from b"
copy :92 "$second"
wait_for "b -> a" has :91 "$second"

start_client c :93
wait_for "late joiner receives the latest clip" has :93 "$second"

large=$(head -c 300000 /dev/zero | tr '\0' 'x')
copy :93 "$large"
wait_for "300 KB: c -> a" has :91 "$large"
wait_for "300 KB: c -> b" has :92 "$large"

# 每台设备只应发送过自己复制的那一条，否则说明内容在来回传递。
for name in a b c; do
  count=$(grep -c '发送 ' "$tmp/$name.log")
  [ "$count" = 1 ] || { echo "FAILED: $name sent $count clips, expected 1" >&2; exit 1; }
done

# ---- 图片 ----
pixels() { convert "png:$1" -depth 8 rgb:-; }
same_image() { # <显示器> <文件>
  DISPLAY=$1 timeout 2 xclip -selection clipboard -t image/png -o > "$tmp/got.png" \
    && cmp <(pixels "$tmp/got.png") <(pixels "$2")
}
# 与截图一样每通道 8 位；ImageMagick 默认会生成 16 位的图片。
convert -size 640x400 plasma:fractal -depth 8 "$tmp/shot.png"
DISPLAY=:91 xclip -selection clipboard -t image/png -i "$tmp/shot.png" > /dev/null 2>&1
wait_for "image: a -> b" same_image :92 "$tmp/shot.png"
wait_for "image: a -> c" same_image :93 "$tmp/shot.png"
copy :92 "text after image"
wait_for "text replaces the image" has :91 "text after image"
sleep 3
for name in b c; do
  if grep -q 发送图片 "$tmp/$name.log"; then echo "FAILED: $name sent the image back" >&2; exit 1; fi
done

# ---- 文件 ----
send_from() { CLIPSYNC_CONFIG_DIR="$tmp/$1" "$bin" send "${@:2}"; }
head -c 5000000 /dev/urandom > "$tmp/报告 v1.bin"
: > "$tmp/empty.txt"
send_from a "$tmp/报告 v1.bin" "$tmp/empty.txt"
for name in b c; do
  wait_for "5 MB file: a -> $name" cmp "$tmp/报告 v1.bin" "$tmp/$name/files/报告 v1.bin"
  wait_for "empty file: a -> $name" test -f "$tmp/$name/files/empty.txt"
done
send_from b "$tmp/报告 v1.bin"
wait_for "file: b -> a" cmp "$tmp/报告 v1.bin" "$tmp/a/files/报告 v1.bin"
wait_for "same name is kept apart" cmp "$tmp/报告 v1.bin" "$tmp/c/files/报告 v1 (1).bin"
[ "$(ls "$tmp/a/files")" = "报告 v1.bin" ] || { echo "FAILED: a received its own files" >&2; exit 1; }
[ -z "$(find "$tmp" -name '*.clipsync-part')" ] || { echo "FAILED: partial files left" >&2; exit 1; }

head -c 100000000 /dev/zero > "$tmp/limit.bin"
send_from a "$tmp/limit.bin"
wait_for "100 MB file: a -> b" cmp "$tmp/limit.bin" "$tmp/b/files/limit.bin"
echo >> "$tmp/limit.bin"
if send_from a "$tmp/limit.bin"; then echo "FAILED: a file over the limit was accepted" >&2; exit 1; fi
echo "ok: a file over the limit is rejected"

CLIPSYNC_CONFIG_DIR="$tmp/d" "$bin" pair "$link"
CLIPSYNC_CONFIG_DIR="$tmp/d" "$bin" folder "$tmp/d/files" > /dev/null
name_device d
start_display :94
start_client d :94
wait_for "late joiner receives earlier files" cmp "$tmp/报告 v1.bin" "$tmp/d/files/报告 v1.bin"

# ---- 指定接收的设备 ----
devices=$(CLIPSYNC_CONFIG_DIR="$tmp/a" "$bin" devices)
echo "$devices"
for name in b c d; do
  grep -q "^设备$name  Linux  在线  " <<< "$devices" || { echo "FAILED: a does not list $name as online" >&2; exit 1; }
done
if grep -q "^设备a " <<< "$devices"; then echo "FAILED: a lists itself" >&2; exit 1; fi
echo "ok: a lists the other devices"
head -c 300000 /dev/urandom > "$tmp/only-for-b.bin"
send_from a --to 设备b "$tmp/only-for-b.bin"
head -c 1000 /dev/urandom > "$tmp/for-c-and-d.bin"
send_from a --to 设备c --to 设备D "$tmp/for-c-and-d.bin"
wait_for "file for b: a -> b" cmp "$tmp/only-for-b.bin" "$tmp/b/files/only-for-b.bin"
for name in c d; do wait_for "file for c and d: a -> $name" cmp "$tmp/for-c-and-d.bin" "$tmp/$name/files/for-c-and-d.bin"; done
sleep 3
for name in c d; do
  [ ! -e "$tmp/$name/files/only-for-b.bin" ] || { echo "FAILED: $name received the file for b" >&2; exit 1; }
done
[ ! -e "$tmp/b/files/for-c-and-d.bin" ] || { echo "FAILED: b received the file for c and d" >&2; exit 1; }
echo "ok: other devices do not receive it"
if send_from a --to 设备z "$tmp/only-for-b.bin" 2> "$tmp/unknown.txt"; then
  echo "FAILED: an unknown device was accepted" >&2; exit 1
fi
grep -q "没有名为“设备z”的设备" "$tmp/unknown.txt" && echo "ok: an unknown device is rejected"
kill "${pids[-1]}"
wait_for "d is listed as offline" bash -c "CLIPSYNC_CONFIG_DIR='$tmp/a' '$bin' devices | grep -q '^设备d  Linux  刚刚在线  '"

# ---- 离线与断网 ----
# e 经由一个可以断开的本地代理连接中转，f 直接连接。以下各项互不影响，全部执行完再报告。
failed=0
expect() { wait_for "$@" || failed=1; }
refute() { # <说明> <命令...>
  local what=$1
  shift
  if "$@" > /dev/null 2>&1; then echo "FAILED: $what" >&2; failed=1; else echo "ok: $what"; fi
}
proxy_up() {
  node -e '
    const net = require("net"), live = new Set();
    net.createServer((client) => {
      const relay = net.connect(8787, "127.0.0.1"), pair = [client, relay];
      client.pipe(relay); relay.pipe(client); live.add(pair);
      const end = () => { client.destroy(); relay.destroy(); live.delete(pair); };
      for (const side of pair) side.on("error", end).on("close", end);
    }).listen(8788, "127.0.0.1");
    // 已有的连接不断开，但不再传递任何数据；新连接正常。
    process.on("SIGUSR2", () => {
      for (const [client, relay] of live) {
        client.unpipe(relay); relay.unpipe(client); client.resume(); relay.resume();
      }
    });' &
  proxy=$!
  pids+=($proxy)
  wait_for "proxy is up" curl -sf http://127.0.0.1:8788/
}
go_offline() {
  kill "$proxy"
  wait_for "e is offline" grep -q 连接断开 "$tmp/e.log"
}
restart_e() { # 重新启动，重试间隔随之复原
  if [ -n "${e:-}" ]; then kill "$e"; wait "$e" 2> /dev/null || true; fi
  start_client e :95
  e=${pids[-1]}
}
sent_by_e() { [ "$(grep -c '发送 ' "$tmp/e.log")" = "$1" ]; }

link=$(CLIPSYNC_CONFIG_DIR="$tmp/f" "$bin" init http://127.0.0.1:8787 | grep '^clipsync://')
CLIPSYNC_CONFIG_DIR="$tmp/e" "$bin" pair "${link/8787/8788}"
start_display :95
start_display :96
proxy_up
start_client f :96
restart_e
copy :95 "before going offline"
expect "through the proxy: e -> f" has :96 "before going offline"

echo "== an older offline copy must not replace a newer one"
go_offline
copy :95 "older, copied offline"
sleep 2
copy :96 "newer, copied online"
sleep 2
proxy_up
expect "e receives the newer clip" has :95 "newer, copied online"
sleep 3
expect "f keeps the newer clip" has :96 "newer, copied online"

echo "== an offline copy is sent later, and only then reported as sent"
restart_e
go_offline
copy :95 "only copied offline"
sleep 2
expect "nothing is reported as sent while offline" sent_by_e 0
proxy_up
expect "offline copy arrives" has :96 "only copied offline"
expect "then it is reported as sent" sent_by_e 1

echo "== the connection is dead, but nobody noticed"
restart_e
kill -USR2 "$proxy"
copy :95 "into a dead connection"
expect "arrives after a quick reconnect" has :96 "into a dead connection"
expect "reported as sent once" sent_by_e 1

echo "== an image copied offline"
restart_e
go_offline
DISPLAY=:95 xclip -selection clipboard -t image/png -i "$tmp/shot.png" > /dev/null 2>&1
sleep 18
proxy_up
expect "offline image arrives" same_image :96 "$tmp/shot.png"

echo "== text copied after an offline image replaces it"
restart_e
go_offline
convert -size 300x200 plasma:fractal -depth 8 "$tmp/old.png"
DISPLAY=:95 xclip -selection clipboard -t image/png -i "$tmp/old.png" > /dev/null 2>&1
sleep 3
copy :95 "text after offline image"
sleep 1
proxy_up
expect "the text arrives" has :96 "text after offline image"
sleep 16
expect "the text stays" has :96 "text after offline image"
refute "the image is not sent any more" grep -q 发送图片 "$tmp/e.log"
[ "$failed" = 0 ]
echo "all good"
