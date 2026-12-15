#!/bin/bash
# 把 GitHub Actions（ci.yml）的构件装到本机：下载 → 校验哈希 → 用本机证书重签 → 替换
# /Applications/FireVibe.app 和 ~/.local/bin/firectl → 重新打开 app。
#
#   scripts/install-ci.sh            # main 上最近一次成功的 CI
#   scripts/install-ci.sh <run-id>   # 指定某次运行（Actions 页面 URL 末尾那串数字）
#
# 为什么要重签：runner 上没有证书，CI 产物是 ad-hoc 签名，designated requirement 是写死的
# cdhash —— 装上去「输入监控」授权立刻失配（系统设置里开关看着还开着）。用本机 Apple
# Development 证书重签后 DR 变回 identifier + 证书，和上一版一致，授权原样保住。
# 签不成就中止，绝不悄悄装 ad-hoc 版。预编译的 FireVibeMic.driver 自带有效签名，
# `codesign --deep` 不会动 Resources 里的 bundle，正合适。
#
# 需要：gh 已登录（`gh auth status`）、钥匙串里有签名证书。
set -euo pipefail
REPO=tankxu/firevibe
RUN=${1:-}
if [ -z "$RUN" ]; then
  RUN=$(gh run list -R "$REPO" --workflow ci.yml --branch main --status success --limit 1 \
        --json databaseId --jq '.[0].databaseId')
  [ -n "$RUN" ] && [ "$RUN" != "null" ] || { echo "✗ main 上还没有成功的 CI 运行"; exit 1; }
fi

D=$(mktemp -d "${TMPDIR:-/tmp}/firevibe-ci.XXXXXX")
echo "▸ 下载 run $RUN 的构件到 $D"
gh run download "$RUN" -R "$REPO" -D "$D"
cd "$D"/firevibe-*-macos-arm64
echo "▸ 校验哈希"
shasum -a 256 -c SHA256SUMS
ditto -x -k FireVibe-*.zip app
ditto -x -k firectl-*.zip cli
APP="$PWD/app/FireVibe.app"
CLI="$PWD/cli/firectl"
[ -d "$APP" ] && [ -x "$CLI" ] || { echo "✗ 解包后找不到 FireVibe.app 或 firectl"; exit 1; }

echo "▸ 重签（CI 产物是 ad-hoc，直接装会丢「输入监控」授权）"
HASH=$(security find-identity -v -p codesigning 2>/dev/null \
  | sed -n 's/^ *[0-9]*) \([0-9A-F]\{40\}\) .*/\1/p' | head -1)
[ -n "$HASH" ] || { echo "✗ 本机没有签名证书，中止（不装 ad-hoc 版，避免毁掉授权）"; exit 1; }
codesign --force --deep --sign "$HASH" "$APP"
codesign --force --sign "$HASH" --identifier com.tankxu.firectl "$CLI"
codesign --verify --deep --strict "$APP"
for t in "$APP" "$CLI"; do
  if codesign -d --requirements - "$t" 2>&1 | grep -q 'designated => cdhash'; then
    echo "✗ $t 的 DR 仍是 cdhash（ad-hoc），中止"; exit 1
  fi
  if codesign -dv "$t" 2>&1 | grep -q 'TeamIdentifier=not set'; then
    echo "✗ $t 签出来还是 ad-hoc，中止"; exit 1
  fi
done
echo "  app:     $(codesign -dv --verbose=2 "$APP" 2>&1 | grep '^Authority' | head -1)"
echo "  firectl: $(codesign -dv --verbose=2 "$CLI" 2>&1 | grep '^Authority' | head -1)"

echo "▸ 退出正在跑的 FireVibe"
osascript -e 'tell application "FireVibe" to quit' >/dev/null 2>&1 || true
for _ in $(seq 1 50); do pgrep -f 'MacOS/firevibe' >/dev/null || break; sleep 0.2; done
if pgrep -f 'MacOS/firevibe' >/dev/null; then pkill -f 'MacOS/firevibe'; sleep 1; fi

echo "▸ 安装"
rm -rf /Applications/FireVibe.app
ditto "$APP" /Applications/FireVibe.app
mkdir -p "$HOME/.local/bin"
install -m 755 "$CLI" "$HOME/.local/bin/firectl"
echo "  /Applications/FireVibe.app  版本 $(defaults read /Applications/FireVibe.app/Contents/Info.plist CFBundleShortVersionString)"
echo "  $HOME/.local/bin/firectl"

open -a FireVibe
echo "好了：$(basename "$PWD")。临时目录 $D 可删。"
