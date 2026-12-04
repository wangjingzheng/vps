> [!NOTE]
> **这是 [wqkx/ishell](https://github.com/wqkx/ishell) 的非官方修改版**，供少数朋友试用；改动已提议给原作者，待试用一段时间后再争取合并。
>
> **下载安装**：到本仓库的 [**Releases**](https://github.com/wangjingzheng/vps/releases) 下载对应系统的包（Mac 分 Apple 芯片 / Intel，以及 Windows），页面上有分步安装说明，不用自己编译。Mac 第一次打开会被系统拦下，在「系统设置 → 隐私与安全性」里点「仍要打开」即可；Windows 出现「已保护你的电脑」时点「更多信息 → 仍要运行」。下文「安装」一节的链接指向原版，原版不含这里的改动。
>
> 相对原版 v0.30.4 增加的内容：
> - **持久会话（tmux）**：可按连接开启，断线重连后回到原会话，claude 等程序不会丢；在 tmux 里也能正常复制 claude 的输出
> - **关标签时询问**是否同时结束服务器上的 tmux 会话；侧栏新增 **tmux 会话** 列表，显示闲置时长，可一键结束
> - 侧栏 **Claude 监控**：5 小时 / 本周额度与各会话的模型、effort
> - **断线原因**记录到界面与 `connect.log`
> - **自动反向隧道**：在连接设置里勾选后，连上服务器就自动建立 `ssh -R`，服务器上的 Claude Code 能连回本机读写项目；同一台服务器开多个标签时自动接力，合上电脑再打开后自动清理断掉的旧连接并恢复
> - 侧栏每个模块可**收起 / 展开**并记住选择，排版更紧凑；**文件栏的显示 / 隐藏会被记住**
>
> 使用中遇到问题请在**本仓库**反馈，不要打扰原作者。程序名称、配置目录仍沿用 iShell，以便将来合并。许可证沿用原项目的 MIT（版权归原作者 wangqi），见 [LICENSE](LICENSE)。

<div align="center">

<img src="docs/logo.png" alt="iShell" width="300">

**一个面向 AI 工作流的现代化终端，用 Rust 编写**

让 Claude Code、Codex CLI、Kimi Code、OpenCode 等 MCP 兼容的 AI 助手直接驱动一个真实、持久的终端会话——外加系统监控 · SFTP 文件管理 · 端口转发 · 跳板机，一屏搞定

[English](README.md) · **中文**

[![Release](https://img.shields.io/github/v/release/wqkx/ishell?display_name=tag)](https://github.com/wqkx/ishell/releases)
![Platforms](https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-blue)
![Rust](https://img.shields.io/badge/built%20with-Rust-orange?logo=rust)

> **最新版本：** [v0.30.4](https://github.com/wqkx/ishell/releases/tag/v0.30.4)

</div>

## 为什么是 iShell

日常 SSH 运维需要的一切都在**同一个窗口**里——而且不打扰你。

- 🤖 **让 AI 直接驱动终端（MCP）** —— Claude Code、Codex CLI、Kimi Code、OpenCode 均可操作真实持久会话（cwd/环境/历史保留），命令实时出现在标签里；默认开启（设置里可关），配套代理二进制内置在 iShell 里、一次点击即可装到服务器上。AI 只会连到「启动它的那个终端」所属的 iShell，多台电脑可以安全地共用一台 AI 服务器。详见「AI / MCP 集成」。
- ⚡ **快、占用低** —— 纯 Rust + GPU 即时模式 UI。单文件（约 8–12 MB）、秒开、**空闲 CPU ≈ 0%**、**内存约 80 MB**。无 Electron / JVM / Python，无守护进程，无运行时依赖。
- 🎯 **用心打磨的体验** —— 干净的暖色浅色主题、标签平滑拖拽排序、不堆砌工具栏、中文 / English 随时切换、默认值合理，开箱即用。
- 📁 **便捷的文件操作** —— 框选多选、批量删除/下载、远端服务器侧复制/移动、**下载断点续传**且**断线后自动续传**、文件夹 **压缩下载**（tar.gz）应对成千上万小文件。
- 🔗 **终端 ↔ 文件 联动** —— 文件列表「在终端打开此目录」，反向「在文件列表中显示终端当前目录」，断线重连还会**恢复工作目录**（OSC 7）。
- 🧰 **功能完善** —— Agent 认证与转发、跳板机、端口转发 + SOCKS5、命令广播与片段库、CPU/GPU/网络/磁盘/进程实时监控并可 `kill -9`。
- ✍️ **真正强大的编辑器** —— 独立窗口的虚拟化代码编辑器：**多光标（Ctrl+D）**、语法高亮、查找替换、编码/换行自动识别、中文输入法，超大文件依旧流畅。

## ⚙️ 资源占用

| 指标 | 数值 |
|---|---|
| 二进制 | 单文件，无运行时依赖/守护进程 —— **Linux ~12 MB · macOS ~8–9 MB · Windows ~10 MB**（体积优化：opt-level `s` + fat LTO + strip） |
| 空闲 CPU | **≈ 0%**（单会话空闲，系统信息 2s 采集一次） |
| 内存 | **约 80 MB**（空闲，实测）——原生程序，**无 Electron / JVM / Python** 运行时，远低于 Electron 类客户端动辄数百 MB 的常驻占用 |

> 实测环境：Linux，release 构建，单会话空闲；具体随 GPU 驱动/分辨率略有差异。

## 🚀 功能

**AI / MCP 集成**（默认开启，详见下文「AI / MCP 集成」一节）
- 让 Claude Code、Codex CLI、Kimi Code、OpenCode **驱动真实终端会话**（保留 cwd/环境/历史），命令与输出实时可见
- 完整工具集：跑命令、读屏幕/历史、交互输入、中断、开关会话、读写/传输远端文件
- SSH 反向转发到远端后，AI 在服务器上也能回控本机 iShell；**在哪个终端里启动的 AI 就只能连到那个终端的 iShell，多台电脑可以安全地共用一台 AI 服务器**（见下文）

**连接与会话**
- 多会话标签：状态圆点、**平滑拖拽排序动画**、溢出渐隐、关闭确认
- **认证**：密码、私钥文件、**SSH Agent**（`SSH_AUTH_SOCK` / Windows OpenSSH 命名管道），或 **键盘交互（OTP / 2FA 二次验证）**
- **Agent 转发（`-A`）**：远端进程复用本机 ssh-agent 的私钥（多跳免再次输密）
- **导入 `~/.ssh/config`**（勾选要导入的主机；Host / HostName / User / Port / IdentityFile / ProxyJump）
- 保存连接的**分组 / 标签 / 搜索**
- 保存密码的主密钥存入**系统钥匙串**（Secret Service / Keychain / 凭据管理器），不可用时回退到加密文件
- **断线自动重连**（指数退避）+ 手动重连；重连后**恢复工作目录**（OSC 7）
- **主机密钥校验**（known_hosts + 首次信任 TOFU，防中间人）

**终端**
- vt100 / 256 色、滚轮回滚、Tab 补全、焦点锁定
- **选中复制 / 右键复制粘贴 / Ctrl+Shift+C·V**、**Ctrl+滚轮调字号**
- **URL 可点击**、**ERROR/WARN 关键字高亮**、**会话日志录制**
- **内容搜索**（Ctrl+Shift+F，全回滚缓冲，命中高亮）
- **输入前缀 + 上下键**的本会话历史检索
- 深 / 浅终端配色切换；完整中文 / 输入法支持

**终端 ↔ 文件 联动**
- **文件列表 → 终端**：右键文件夹 →「在终端打开此目录」（或「在终端打开当前目录」），让该会话 `cd` 过去
- **终端 → 文件列表**：终端区右键 →「在文件列表中显示当前目录」，把 SFTP 面板跳转到 shell 的当前目录（基于 OSC 7；若 shell 未上报则一次性确认后注入）
- **断线重连恢复工作目录**，掉线回来还在原处

**穿透与批量**
- **端口转发**：本地转发 + 远端转发（-R）+ 动态 SOCKS5 代理
- **让服务器上的 AI 访问本机（反向隧道）**：在连接设置里勾选「允许服务器上的 AI 访问本机」，填一个服务器端口（1024–65535，例如 `2231`）和本机端口（默认 `22`）。以后每次连上这台服务器，iShell 自动建立 `ssh -R`：服务器 `127.0.0.1:2231` → 本机 SSH 服务，服务器上的 Claude Code 等程序用 `ssh -p 2231 本机用户名@localhost` 连回本机读写项目，不用再另开终端手工敲命令。本机需开启 SSH 服务（macOS：系统设置 → 通用 → 共享 → 远程登录）；服务器多人共用时每人用不同的端口。同一台服务器开多个标签时只由一个标签持有隧道，它关掉后其他标签自动接手；断线重连时 iShell 会认出并清掉自己之前断开的旧连接，几秒内恢复
- **跳板机 / ProxyJump**：经堡垒机连接内网目标
- **命令广播**：向所有已连接会话同时发命令
- **命令片段库**：保存常用命令，一键发送到当前会话终端（可选自动回车），持久化保存

**文件与传输**
- SFTP：树形目录 + 列表、**名称过滤**、**点击表头按名称/大小/时间排序**（大小、时间首次点击为降序）、拖拽上传、改权限 / 重命名 / 复制路径、可选默认下载目录
- **多选批量操作**：Ctrl/Shift 多选 + 框选；**批量删除**（Delete 键 / 工具栏，含文件夹递归）、**批量下载**
- **远端复制 / 移动**：右键「复制 / 剪切」+「粘贴到此目录」，在远端直接完成（含多选、目录递归）
- **下载断点续传**：分块位图续传（绑定远端大小 + mtime）+ 瞬时失败自动重试、**断线重连后自动续传**；传输可取消/重试（无手动暂停）
- **文件夹压缩下载**：远端 tar.gz 打包、单文件并发下载、纯 Rust 解包——多小文件更快
- **多文件并发传输**（同一服务器最多 6 个，不同服务器互不影响）、可中途取消
- **超轻量看图工具**（独立 OS 窗口）：双击 `png / jpg / gif / bmp`——缩放/平移/适应/1:1/另存为

**内置代码编辑器**（独立 OS 窗口、多标签）
- **统一虚拟化编辑器**——只渲染可见行，超大文件秒开、低内存、滚动流畅；所有文件共用同一套全功能编辑器
- **多光标（Ctrl+D）**——累加选中相同的词，然后**同时输入 / 删除 / 移动**（VS Code 风格）
- **语法高亮**、当前行高亮、**括号匹配**、缩进参考线、自动补全括号
- **查找替换**（正则 / 大小写 / 全词，命中高亮）、**跳转到行**（Ctrl+G）、按词 / 整文跳转
- **注释切换**、复制 / 移动 / 删除整行、撤销 / 重做
- **编码自动识别**（UTF-8 / GBK / … 经 chardetng）与**换行符（LF / CRLF）**识别——二者均可**在状态栏点击切换**，保存时安全重编码
- **外部改动检测**——保存前防止覆盖「打开后又被服务器端改过」的文件
- 完整**中文输入法**、双击选词、固定行号列、下载进度标签

**监控**
- 实时监控：CPU / 内存 / 交换、**GPU（NVIDIA / AMD / Intel）**、网络曲线、磁盘、进程 Top（点击查看详情 + 强制结束）

## 📸 截图

| SFTP 文件管理 + 并发传输 |
|---|
| ![](docs/screenshots/files.png) |

| 快速连接 | 端口转发 |
|---|---|
| ![](docs/screenshots/conn.png) | ![](docs/screenshots/fwd.png) |

| GPU 详情 | 进程详情 + 强制结束 |
|---|---|
| ![](docs/screenshots/gpu.png) | ![](docs/screenshots/proc.png) |

| 代码编辑器 —— 多光标、语法高亮、查找替换、独立窗口打开 |
|---|
| ![](docs/screenshots/edit.png) |

## 📦 安装

从 [**Releases**](https://github.com/wqkx/ishell/releases) 下载对应平台的压缩包（Release 只发布压缩包，不再附裸二进制）：

| 平台 | 文件 |
|---|---|
| Linux x86_64 | `ishell-linux-x86_64.tar.gz` |
| Linux ARM64 | `ishell-linux-aarch64.tar.gz` |
| macOS Apple Silicon | `ishell-macos-aarch64.app.zip` |
| macOS Intel | `ishell-macos-x86_64.app.zip` |
| Windows x86_64 | `ishell-windows-x86_64.zip` |

```bash
# Linux：解压即是 iShell/ 目录（含图标、.desktop 与安装脚本）
tar xzf ishell-linux-x86_64.tar.gz && cd iShell && ./ishell

# macOS：解压出 iShell.app，拖进「应用程序」或直接从访达启动
unzip ishell-macos-aarch64.app.zip

# Windows：解压出 ishell.exe 直接运行
```

- **macOS** 未签名首次运行：`xattr -dr com.apple.quarantine iShell.app`，或“系统设置 → 隐私与安全性 → 仍要打开”。
- **Windows** SmartScreen：点“更多信息 → 仍要运行”。

## ❓ 常见问题

**Linux Wayland 下输入法（fcitx/ibus）打不了中文？**
部分 Wayland 桌面（如 KDE Plasma / GNOME）对 winit 类应用的 `text-input-v3` 协议支持有坑，导致 fcitx 等输入法无法激活、组字（和 Chrome/Electron 同病）。解决：**改走 X11（XWayland）**，其 XIM 输入法正常。两种开启方式（任选其一）：

- **应用内**：终端区右键 → 勾选「**强制 X11（修复输入法·重启生效）**」→ **重启 iShell**。该设置持久化，设一次即可。
- **环境变量**：`ISHELL_X11=1 ./iShell/ishell`（或临时 `WAYLAND_DISPLAY= ./iShell/ishell`）。

> 权衡：强制 X11 会损失部分原生 Wayland 体验（如分数缩放更顺滑），换来输入法可用——与 Chrome 的 `--ozone-platform=x11` 同理。默认仍走 Wayland，仅在你开启后切换。

**用 fcitx 打字/删除时整个界面冻住（远程桌面下多见）？**
把**设置 → 启动选项 →「输入法候选框跟随光标」**取消勾选。即时生效，不用重启。

原因：把光标位置告诉输入法，在 X11 上是一次**同步的 XIM 请求**（`XSetICValues`），Xlib 发出去之后**无限期等回复、没有超时**——而这个调用就发生在画界面的那个线程上。输入法只要在这中间没了（崩溃、重启、远程桌面会话切换/重连），这个线程就永远停在那儿。实测抓到的栈：

```text
poll(timeout=-1) → _XReadEvents → XIfEvent → _XimRead → XSetICValues
                 → winit::…::ImeContext::set_spot → eframe::run_native
```

winit 只在坐标**真的变了**时才发这条请求，所以恒定上报同一个坐标 = 一条都不会发出去。中文照常能打，只是候选框停在输入区左上角。iShell 也会自己发现界面卡住：往 `~/.config/ishell/crash.log` 追加一条说明——只报告，不会背着你改设置。


**最小化窗口之后整个界面像被挂起、AI 也操作不了？**
0.24.x 起已从根上处理：Wayland 默认关垂直同步；并对 eframe 打了本地补丁（可见时仍走合成器
`request_redraw`，约 100ms 收不到 `RedrawRequested` 再直接 paint；可检测最小化的平台跳过
`swap_buffers`）。一般无需再设环境变量。

若仍复现：确认没有设 `ISHELL_VSYNC=1`；在 X11 上可试 `ISHELL_NO_VSYNC=1`。

零成本的判别方法（不用装 gdb）：**打几个字 → 最小化 → 等 15 秒 → 还原 → 看 `~/.config/ishell/crash.log`**。
- 有记录（写着「窗口最小化/被遮挡=true」）→ 只是 UI 线程被阻塞，进程本身活着。
- 没有记录、而 AI 确实操作不了 → 连看门狗线程都被冻住了，那是 iShell 之外的东西在挂起整个进程。


## 🔧 从源码构建

需要 [Rust](https://rustup.rs/)（stable）。在目标平台上：

```bash
cargo run --release
```

各平台细节、依赖与交叉构建见 [BUILD.md](BUILD.md)。

## 🏗 架构

- **前台（egui，同步即时模式）** 与 **后台（tokio SSH worker，异步）** 通过 channel 解耦。
- 每个会话 = 一个独立 worker 任务：交互式 shell 通道、SFTP 通道、每 2s 一次的系统信息探测。
- 终端用 `vt100` 维护屏幕模型，egui 逐行分段着色渲染，键盘事件编码为 ANSI 序列回写。
- 代码编辑器在虚拟化滚动区上只渲染可见行，大文件滚动流畅、延迟低；内存随文件大小线性增长（正文常驻内存）。

| 关注点 | 选型 |
|---|---|
| GUI | `eframe` / `egui` 0.34 |
| SSH / SFTP | `russh` 0.61（ring 后端） / `russh-sftp` 2.3 |
| 终端 | `vt100` 0.16 |
| 异步 | `tokio` |
| 加密存储 | `chacha20poly1305` |

## 🤖 AI / MCP 集成

让 AI（Claude Code、Codex CLI、Kimi Code 或 OpenCode）驱动**真实、持久**的终端会话——保留 cwd / 环境 / 历史，而不是每次另开一条丢光上下文的 `ssh host cmd`。这四种 MCP 客户端均已通过 iShell 实测。可接管你已打开的标签，也可按已保存连接新开只读 AI 会话（人不能往里打字）。

### 开启与接入

1. **0.19 起默认开启**（此前默认关闭）。设置菜单里的「允许 AI 通过 MCP 控制终端」用来关掉它。不监听网络端口：「本机」终端用本机 Unix socket（`~/.config/ishell/mcp-<pid>.sock`，`0600`；Windows 上没有），连到服务器的终端走 SSH 反向转发（见下文）；改这个开关需重启。
2. 在**跑 AI 的那台机器**上安装代理：
   - **AI 跑在你 SSH 上去的服务器上** —— 在那台服务器的终端里右键 →「**安装 AI 控制代理到这台服务器**」。iShell 自带配套的 `ishell-mcp`，经现有 SFTP 通道推到 `~/.ishell-mcp/bin/ishell-mcp` 并置可执行位，再把注册命令打进终端。版本一致由构造保证，不会再出现「版本不一致，请重新部署」。*发版包只有 Linux 版内嵌代理，且只嵌自己这条腿的架构*（Linux x86_64 的 iShell 可部署到 x86_64 Linux 服务器）；本次构建没嵌任何架构时这个菜单项不显示。想要一份多架构都嵌全的包见 BUILD.md。
   - **AI 跑在本机，或服务器是别的架构** —— 手工装：从 Releases 下载 `ishell-mcp-<平台>.tar.gz`（macOS 为 `.zip`），解压出 `ishell-mcp` 后：
     ```bash
     scripts/install-mcp.sh ./ishell-mcp                  # → ~/.ishell-mcp/bin/ishell-mcp
     claude mcp add ishell -s user -- ~/.ishell-mcp/bin/ishell-mcp   # Claude Code
     # Claude Code、Kimi Code、OpenCode：在各自的 MCP 设置中注册 stdio server。
     ```
     **Codex CLI：**在 `~/.codex/config.toml`（或适用的 Codex 配置文件）中添加 server：
     ```toml
     [mcp_servers.ishell]
     command = "/home/you/.ishell-mcp/bin/ishell-mcp"
     ```
     并在 iShell 终端里**用 `codex --no-daemon` 启动 Codex**（可 `alias codex='codex --no-daemon'`）。Codex 默认把 agent 放在共享后台服务（`codex app-server`，常驻、没有终端）里，由它拉起的 MCP 代理不是你终端的后代进程，iShell 无从知道它属于哪个终端，会被拒绝。现在不涉及任何环境变量——没有要转发的、也没有要写死的。Claude Code、Kimi Code、OpenCode 在各自 MCP 设置中将 stdio server 的命令指向同一个 `ishell-mcp` 即可；其它 MCP 客户端也可用相同方式配置。GUI 与 `ishell-mcp` **必须同版本**；升级后重跑安装脚本。

### 工具一览

| 工具 | 作用 |
|------|------|
| `list_sessions` / `list_saved_connections` | 列出打开中的会话 / 已保存连接 |
| `open_session` / `close_session` | 按已保存连接开/关 AI 专用只读会话 |
| `run_command` / `poll_run` / `start_command` | 执行并等待 / 继续等待 / 立即启动长任务（最长 24h） |
| `send_input` / `interrupt` | 交互输入；Ctrl+C（同时释放卡住的挂起命令） |
| `read_screen` / `read_history` | 可见屏 / 完整回滚历史 |
| `write_file` / `read_file` | 小文本经 JSON 内联读写（大文件勿用） |
| `copy_to_remote` / `copy_from_remote` | 流式单文件传输（字节不进 MCP JSON）；`local_path` 在 **跑 ishell-mcp 的机器** |
| `copy_between_sessions` | 两个已打开远端会话之间复制单文件 |

### AI 怎么找到你的 iShell（以及为什么它永远碰不到别的 iShell）

开关打开后，连上 SSH 时会在远端一个**每次连接都随机的**路径 `~/.ishell-mcp/mcp-<随机>.sock` 上注册反向转发（走现有加密通道，无额外端口）；服务器上的代理连它时，连接经这条 SSH 通道直接进到 iShell 进程里，不经过你电脑上的任何 socket。随后 iShell 在服务器上**登记这条连接的登录 shell**：写一个 `~/.ishell-mcp/sess/<主机名>/<shell pid>`（权限 `0600`），里面是那个 socket 路径、**这一次** iShell 运行启动时生成的随机密钥（只在内存里，你的电脑上从不落盘），以及 shell 的 pid 和启动时间。整个过程不往你的终端里打任何字，你连上后多快开始敲键盘都不影响。

`ishell-mcp` 沿自己的**父进程链**往上找，用第一个有合法登记文件的祖先（pid 对、启动时间吻合、属主是你、组和其它人没有权限）。然后**只连那一个端点，别的一概不碰**——不列目录、不探测邻居、不弹选择框、没有任何兜底。「你是哪个终端的后代」是内核给的事实，不是环境变量能声明的东西。规则没有例外：

1. **不是某个已登记登录 shell 的后代 → 拒绝。** 包括 IDE、systemd 服务、tmux/screen（它们的进程挂在复用器下面，不在登录 shell 的进程树里）、以及 Codex 的共享后台服务拉起的 agent。报错会说明原因和该怎么做；没有手动配置，也没有「复制配对配置」。
2. **登记不对或已过期 → 拒绝，且对方一声不吭。** 端点只应答能证明自己持有密钥的对端（HMAC 挑战-应答；密钥不过线，iShell 先自证、代理验过才自证）。iShell 对未认证的调用者**一个字节都不回**——连版本、主机名都不给。
3. **iShell 重启会让所有在跑的 agent 失效。** 密钥每次运行一份，重启前启动的 agent 再也连不上，要在终端里重新启动。SSH 重连同理（新 shell、新登记）。
4. **没有降级。** 端点连不上就是报错，绝不「试试下一个」。
5. **登记结果可查。** 登记脚本在服务器上执行失败时，会话状态栏和提示框会明说（「MCP 登记失败 …」）；服务器拒绝反向转发、探测不到远端 HOME 只在状态栏说明（不弹 toast）；本次启动时 AI 控制是关的（运行中打开要重启）则静默。这些情形下 `list_sessions` 的 `bound` 字段为 `false`，agent 侧的报错也会带诊断信息。

所以电脑 B 和 C 连到同一台 AI 服务器的同一个账号时：在 B 的终端里启动的 agent 永远只能到 B 的 iShell，C 连它的一个字节都收不到。Linux 与 macOS 服务器都支持（只需要 POSIX 的 `ps`），iShell 自己的「本机」终端在 Linux 和 macOS 上也支持。Windows 上的 iShell 连到这些服务器的终端同样支持（代理照常装在服务器上），只有 Windows 的「本机」终端没有 MCP。macOS 路径只做了编译检查、Windows 路径只做了交叉编译检查，都没有在真机上跑过。若 agent 报告找不到终端，看它报错里的诊断（会列出它看到的进程祖先链），同样内容也写进 `~/.ishell-mcp/diag.log`。

已知边界，明说：

- **同账号可见。** 登记文件是 `0600`，但共享服务器账号上的所有人是同一个 Unix 用户，以该账号登录的人都读得到它们（就像能通过 `/proc` 读环境变量一样）。它们随这次 iShell 运行 / 这条 SSH 连接一起失效。你的 shell 历史里不再会留下任何敏感内容。
- **`ls ~/.ishell-mcp/` 会列出所有转发 socket**（包括别的电脑的）。代理不看；人能看。
- **同一个 iShell 里的 agent 之间不互相隔离。**「只能碰自己开的会话」靠每个 agent 如实声明自己是谁；撒谎的 agent 能碰**同一台 iShell** 上兄弟 agent 开的会话。它到不了别的电脑。

**谁能 SSH 到那台服务器（同账号），谁就能摸到转发 socket——只对你信任的服务器开这个开关。** 但摸到不等于连得上：没有运行密钥得不到任何应答；而且 AI 只能读写它自己开的会话——你自己打开的会话对它不可见、碰不了。

### 本机 API（给本机程序用）

除了 MCP，iShell 还能在**本机回环**上暴露一个 HTTP+JSON API，让桌面上的其它程序（尤其是本地 AI agent）用同样的能力控制它——不需要从 iShell 终端里启动，也不需要 MCP 客户端。

- **开关在左侧监控栏的右键菜单**里（「本机 API」），**默认关闭**，与 MCP 开关互相独立。开启后令牌与地址写进 `~/.config/ishell/api.json`（0600），调用方读它；令牌每次开启随机生成。
- 只绑 `127.0.0.1:47621`（被占就明说失败，不换端口）；浏览器里的网页打不进来（`Host` 校验 + 拒绝带 `Origin` 的请求 + 不发 CORS 头）。
- 规则与 MCP 相同：**只能读写调用方自己开的会话**；调用方用 `X-Ishell-Actor` 自报名字，它与 MCP 代理的身份永不相等。
- 门只有一把令牌：本机上能读到 `api.json` 的同用户进程都能用——只在信任本机其它程序时开启。

完整说明、接口表与 curl / Python 例子见 **[docs/local-api.md](docs/local-api.md)**。

### 其它注意

- **AI 只能读写自己开的会话。** 你自己打开的标签、其它 AI 的标签，AI 一律不许读也不许动（执行命令、按键、中断、读屏幕/回滚、读写与拷贝文件都被直接拒绝），`list_sessions` 里也看不到它们；没有授权弹窗，也没有任何开关能放行。AI 用某条已保存连接**新开一个自己的会话**则不再逐次弹框（0.21 起为内置行为）——真正的授权边界是总开关：不开它，socket 根本不监听。
- **AI 读不到你这台电脑上的文件。** `copy_to_remote` 传的是 AI 所在那台机器上的文件；iShell 所在电脑上的文件只有本机 API 能拿去上传，经 MCP 连进来的请求一律拒绝。
- AI 命令实时出现在目标标签——它做了什么你始终看得见。
- GUI 与 `ishell-mcp` 必须同版本；升级后重跑 `install-mcp.sh`。

## 🔒 安全

- **主机密钥校验**：known_hosts 校验，未知主机首次连接弹窗确认 SHA256 指纹（TOFU）并写入；密钥改变则拒绝告警。
- **保存密码加密**：以 ChaCha20-Poly1305 加密落盘，密钥优先系统钥匙串，不可用时回退本地 `~/.config/ishell/key`（0600）。
- **MCP**：0.19 起默认开启（设置里可关）；不监听网络端口（远端经 SSH 反向转发，「本机」终端用 `0600` 的本机 socket）。身份来自**进程祖先**：iShell 连上服务器后给这个终端的登录 shell 登记一个只有本人可读的会话文件（端点 + 每次运行随机的密钥），代理沿父进程链找到它、只连那一个端点；iShell 对证明不了自己持有密钥的调用者什么都不回。之后每条请求都带这次握手签发的凭据，且 **AI 只能读写自己开的会话**，你自己打开的会话一律拒绝、没有弹窗也没有开关能放行。密钥本身从不出现在线上（双向 HMAC 挑战-应答，代理验过对端才出示自己的证明），也从不落盘，所以重启 iShell 就让所有在跑的 agent 失效。已知残留风险：同账号的攻击者能读到会话文件（`0600` 挡不住同一用户），或在你的代理与你的 iShell 之间**实时中继**，仍可冒充——这类 socket 上没有信道绑定可用（大家共用同一个 UID，`SO_PEERCRED` 也无从区分），无法根除。
- **本机 API**：默认关闭，在监控栏右键菜单里单独开关；只绑 `127.0.0.1`，令牌每次开启随机生成、只写进 `0600` 的发现文件；认证前不读请求体，`Host`/`Origin` 校验挡浏览器侧攻击；规则与 MCP 一致（只能碰自己开的会话）。门只有一把令牌——同用户的本机进程读得到它，只在信任本机其它程序时开启。

## 📄 许可证

[MIT](LICENSE) —— 宽松许可证。随意使用/修改/分发/商用，保留版权声明即可。

---

<div align="center">
用 Rust 编写 · Linux / macOS / Windows
</div>
