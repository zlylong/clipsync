#!/usr/bin/env bash
# 把已编译的 clipsync 打包为 deb。
# 用法：scripts/build-deb.sh <可执行文件> <amd64|arm64> <输出目录>
set -euo pipefail

binary=$1
arch=$2
out=$3
root=$(cd "$(dirname "$0")/.." && pwd)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/client/Cargo.toml" | head -1)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# 程序实际用到的最高 glibc 版本，就是它能运行的最低要求。
glibc=$(readelf -W --version-info "$binary" | grep -oE 'GLIBC_[0-9.]+' | sed 's/GLIBC_//' | sort -V | tail -1)

install -Dm755 "$binary" "$tmp/usr/bin/clipsync"
install -Dm644 "$root/README.md" "$tmp/usr/share/doc/clipsync/README.md"
mkdir "$tmp/DEBIAN"
cat > "$tmp/DEBIAN/control" << EOF
Package: clipsync
Version: $version
Architecture: $arch
Maintainer: zlylong <16534456+zlylong@users.noreply.github.com>
Installed-Size: $(du -sk "$tmp/usr" | cut -f1)
Depends: libc6 (>= $glibc), libgcc-s1
Recommends: libnotify-bin
Section: utils
Priority: optional
Homepage: https://github.com/zlylong/clipsync
Description: End-to-end encrypted clipboard and file sync
 Syncs clipboard text, screenshots and files between your own devices
 through a relay that you deploy to Cloudflare Workers.
EOF

mkdir -p "$out"
# 较旧的 Debian 不支持 Ubuntu 默认使用的 zstd 压缩。
dpkg-deb --root-owner-group -Zxz --build "$tmp" "$out/clipsync_${version}_$arch.deb"
