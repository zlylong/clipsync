#!/usr/bin/env bash
# 为一个文件夹中的安装包生成 update.json，客户端据此检查和校验新版本。
# 用法：scripts/update-manifest.sh <文件夹> <版本号>
set -euo pipefail

cd "$1"
rm -f update.json
manifest=$(sha256sum -b -- * | jq -Rn --arg version "$2" \
  '{version: $version, files: [inputs | capture("^(?<value>[0-9a-f]{64}) .(?<key>[^\r]+)")] | from_entries}')
printf '%s\n' "$manifest" > update.json
