#!/usr/bin/env bash
# fork（wangjingzheng/vps）发版：改版本号 → 提交 → 把 README 顶部的 fork 说明挪回最上面 → 打标签。
# 用法：scripts/fork-release.sh 0.30.5-vps.1
# 之后推送分支和标签，GitHub 会自动编译各平台的包并发布到 Releases（见 docs/fork-release.md）。
# 原版的 scripts/bump-version.sh 会改 README 里指向 wqkx 的版本链接，fork 不要用它。
set -euo pipefail

NEW="${1:?用法: $0 X.Y.Z-vps.N（例如 0.30.5-vps.1）}"
if ! [[ "$NEW" =~ ^[0-9]+\.[0-9]+\.[0-9]+-vps\.[0-9]+$ ]]; then
  echo "版本号格式应为 X.Y.Z-vps.N：X.Y.Z 跟原版一致，N 是基于它的第几次发版，例如 0.30.5-vps.1" >&2
  exit 1
fi
cd "$(dirname "$0")/.."
if [ -n "$(git status --porcelain)" ]; then
  echo "工作区有未提交的改动，先提交或丢弃" >&2
  exit 1
fi
if git rev-parse -q --verify "refs/tags/v$NEW" >/dev/null; then
  echo "标签 v$NEW 已经存在" >&2
  exit 1
fi

OLD="$(grep -m1 '^version = ' Cargo.toml | sed 's/.*"\(.*\)".*/\1/')"
# 只改第一处 `version = `（[package] 的版本），以及 Cargo.lock 里 ishell 包的版本。
# 用 awk 而不是 sed -i：macOS 和 Linux 的 sed -i 写法不一样。
awk -v new="$NEW" '!done && /^version = / {print "version = \"" new "\""; done=1; next} {print}' \
  Cargo.toml > Cargo.toml.tmp && mv Cargo.toml.tmp Cargo.toml
awk -v new="$NEW" 'prev == "name = \"ishell\"" && /^version = / {print "version = \"" new "\""; prev=$0; next} {print; prev=$0}' \
  Cargo.lock > Cargo.lock.tmp && mv Cargo.lock.tmp Cargo.lock
if [ "$(grep -A1 '^name = "ishell"$' Cargo.lock | tail -1)" != "version = \"$NEW\"" ]; then
  echo "Cargo.lock 里没改到 ishell 的版本，停下来检查" >&2
  git checkout -- Cargo.toml Cargo.lock
  exit 1
fi
git commit -q -m "chore(fork): release $NEW" -- Cargo.toml Cargo.lock

# 「非官方修改版」说明的提交要一直在最上面（给原版提 PR 时好排除）
NOTICE="$(git log --format=%H --grep='unofficial modified build' -1)"
if [ -n "$NOTICE" ]; then
  git rebase -q --onto "$NOTICE~1" "$NOTICE"
  git cherry-pick "$NOTICE" >/dev/null
fi
# 紧挨中文的变量一律写成 ${NEW}：macOS 自带的 bash 3.2 会把「（」「，」的首字节当成变量名的一部分，
# 报 `NEW?: unbound variable`（2026-12-11 第一次发版就卡在这里，标签没打上）。
git tag -a "v${NEW}" -m "iShell ${NEW}（wangjingzheng/vps）"

echo "已发版 ${OLD} → ${NEW}，标签 v${NEW} 指向 $(git rev-parse --short HEAD)"
echo "推送后 GitHub 自动编译并发布（约 20–30 分钟）："
echo "  git push -f github feature/improvements && git push github v$NEW"
