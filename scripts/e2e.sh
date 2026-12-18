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
start_display :94
start_client d :94
wait_for "late joiner receives earlier files" cmp "$tmp/报告 v1.bin" "$tmp/d/files/报告 v1.bin"
echo "all good"
