#!/usr/bin/env bash
# 在自己的 Mac 上更新已安装的 iShell：编译 → 换程序 → 按 Cargo.toml 改 Info.plist 的版本号 → 重新签名。
# 用法：在仓库目录里运行 scripts/install-mac.sh（已经编译过的话，编译那步几秒就结束）。
#
# 只换程序不够：Info.plist 是第一次安装时带进来的，不改的话，访达「显示简介」和菜单栏
# 「关于 iShell」会一直显示旧版本号（2026-12-11 跟进原版 0.30.5 后就是这样）。
# 前提是已经装过一次 iShell（比如把 Releases 里下载的 iShell.app 拖进「应用程序」），这个脚本只负责更新。
# 环境变量 ISHELL_APP 可以指定别的 .app 位置，默认 /Applications/iShell.app。
#
# 紧挨中文的变量一律写成 ${VAR}：macOS 自带的 bash 3.2 会把中文标点的首字节当成变量名的一部分。
set -euo pipefail

if [ "$(uname -s)" != Darwin ]; then
  echo "这个脚本只在 macOS 上用" >&2
  exit 1
fi
cd "$(dirname "$0")/.."

APP="${ISHELL_APP:-/Applications/iShell.app}"
PLIST="${APP}/Contents/Info.plist"
if [ ! -d "${APP}/Contents/MacOS" ] || [ ! -f "$PLIST" ]; then
  echo "没找到 ${APP}。先从 Releases 下载 iShell 装一次，再用这个脚本更新。" >&2
  exit 1
fi

FULL="$(grep -m1 '^version = ' Cargo.toml | sed 's/.*"\(.*\)".*/\1/')"
# macOS 只认纯数字的 X.Y.Z：fork 的 -vps.N 后缀去掉，跟 GitHub 发版时的做法一致
VER="${FULL%%-*}"
case "$VER" in
  "" | *[!0-9.]*)
    echo "读不出 Cargo.toml 里的版本号（读到的是「${FULL}」）" >&2
    exit 1
    ;;
esac

CARGO="$(command -v cargo || echo "${HOME}/.cargo/bin/cargo")"
echo "== 编译 ${FULL}"
"$CARGO" build --release --bin ishell

echo "== 安装到 ${APP}"
# 先拷成新文件再改名：直接覆盖正在运行的程序文件，macOS 可能因为签名对不上把正在运行的 iShell 杀掉
cp target/release/ishell "${APP}/Contents/MacOS/ishell.new"
mv -f "${APP}/Contents/MacOS/ishell.new" "${APP}/Contents/MacOS/ishell"

set_key() {
  /usr/libexec/PlistBuddy -c "Set :$1 $2" "$PLIST" 2>/dev/null ||
    /usr/libexec/PlistBuddy -c "Add :$1 string $2" "$PLIST"
}
set_key CFBundleShortVersionString "$VER"
set_key CFBundleVersion "$VER"

# 改过 Info.plist 必须重新签名，否则签名失效。ad-hoc 签名不需要开发者账号。
codesign --force --deep --sign - "$APP"
codesign --verify --deep "$APP"

echo "已安装 iShell ${FULL}。访达和菜单栏显示 ${VER}，软件自己的「关于」窗口显示 ${FULL}。"
if pgrep -x ishell >/dev/null; then
  echo "iShell 正在运行：退出后重新打开，才会用上新版本。"
fi
