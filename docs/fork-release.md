# fork 发版说明（wangjingzheng/vps）

这份说明是给维护者看的。朋友下载安装的说明在每个 Release 页面上，内容来自 `.github/release-notes-fork.md`。

## 一次性准备

1. 打开 <https://github.com/wangjingzheng/vps/actions>，点「I understand my workflows, go ahead and enable them」。fork 默认关闭 Actions，要手动启用一次。
2. 公开仓库使用 GitHub 的编译机器不收费。

## 先试跑一次

第一次发版之前，以及之后每次大改，建议先试跑一遍：

1. 在 Actions 页面，左侧选「Release」，右侧点「Run workflow」，分支选 `feature/improvements`，然后运行。
2. 大约 20–30 分钟后，在这次运行页面底部的「Artifacts」里下载 Mac 和 Windows 的包，自己先装一遍。
3. 手动运行只编译、不发布，不会出现在 Releases 页面上。

## 在自己的 Mac 上装刚编译的版本

代码更新后，在 Mac 的仓库目录里运行：

```bash
scripts/install-mac.sh
```

它会编译（已是最新就几秒结束），把程序换进 `/Applications/iShell.app`，按 Cargo.toml 改 App 的版本号，再重新签名。之后退出 iShell 重新打开即可。

只把 `target/release/ishell` 复制进去是不够的：App 包里的 `Info.plist` 还是第一次安装时的版本号，访达「显示简介」和菜单栏「关于 iShell」会一直显示旧版本。前提是已经装过一次 iShell，脚本只负责更新。

## 发版

在 Mac 的仓库目录里运行（代码以 Mac 上的这一份为准，推送 GitHub 的密钥也在 Mac 上）：

```bash
scripts/fork-release.sh 0.30.5-vps.1
git push -f github feature/improvements
git push github v0.30.5-vps.1
```

脚本会改版本号、提交，把「非官方修改版」说明的提交挪回最上面，再打标签。推送标签后，GitHub 自动跑测试、编译 5 个平台的包，然后发布到 Releases。进度在 Actions 页面可以看到。

**不要用 `git push --tags`**：本地有原版的一百多个 `v*` 标签，全部推上去会触发一百多次发布。

## 版本号

- **格式**：`X.Y.Z-vps.N`。X.Y.Z 跟原版保持一致；N 从 1 开始，在同一个原版版本的基础上，每发一次加 1。
- **原版升级时**：比如原版升到 0.30.5，同步过来之后，从 `0.30.5-vps.1` 重新数。
- **显示位置**：「关于」窗口显示完整版本号；macOS 的「显示简介」只显示 X.Y.Z，因为 macOS 只认纯数字。

## 发版失败怎么办

- **某个平台编译失败**：在 Actions 页面看日志。修好后有两个办法：
  - 直接用下一个 N 发版，最简单。
  - 或者删掉原来的标签和 Release 再重发：
    ```bash
    git tag -d vX && git push github :refs/tags/vX
    ```
    然后在 GitHub 网页上删除那个 Release。
- **Mac 任务排队 15 分钟后被取消**，提示「The job was not acquired by Runner of type hosted even after multiple attempts」：这是 GitHub 的 Mac 编译机器不够用，任务一步都没执行，不是代码的问题（见 actions/runner-images#15291）。在这次运行的页面右上角点「Re-run jobs → Re-run failed jobs」，只重跑失败的任务；已经编好的平台不用重编，正式发版时最后的发布步骤会跟着自动重跑。发布流程目前把两个 Mac 包都放在 Intel 机器上编，就是为了避开这个问题。
- **标签和 Cargo.toml 的版本对不上**：用脚本发版不会出现这种情况。手动改过版本号的话，按上面的方法删掉标签，再用脚本重发。

## 只属于 fork 的提交

以下提交只在 fork 里有，将来给原版提 PR 时要排除：

- README 顶部的「非官方修改版」说明，一直放在最上面；
- 标题带 `(fork)` 的提交：发版配置、版本号、「关于」窗口里的链接。
