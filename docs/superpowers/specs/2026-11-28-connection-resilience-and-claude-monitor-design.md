# 设计：断线原因记录 · 持久会话（tmux）· 侧栏 Claude 监控

日期：2026-11-28　分支：`feature/improvements`

## 背景与动机

用户在北京的 Mac 上用 iShell 连印度 VPS，在 VPS 上跑 Claude Code。每天多次断线；iShell 自动重连后
回到的是一个**新的** bash，原来的 claude 进程已随旧 SSH 会话丢失，只能手工重新输入 `claude`。

调查结论（2026-11-28，在 VPS 上实测）：

- **claude 丢失是必然的**：进程链是 `sshd-session → -bash → claude`。iShell 的「重连」= 新 SSH 连接 + 新 shell，
  旧 shell 及其子进程要么被 SIGHUP 杀掉，要么成为服务器上的孤儿会话（实测存在 2.3h 无收发的幽灵连接）。
  再好的网络调优也救不回进程，只能让进程**不依赖连接存活**。
- **为什么老断，尚无证据**：链路 RTT ≈ 580ms（经代理 `23.228.69.194`），重传严重（单连接 2634 次 / 524KB）。
  iShell 配置 `keepalive_interval=30s`、`keepalive_max=3`（russh 默认）、`inactivity_timeout=120s`
  （`src/ssh/auth.rs:1085`），即**连续 120s 收不到服务器任何数据就主动断开**。这在高 RTT、指数退避重传下
  可能误杀；但也可能是代理重置连接或 Mac 休眠。现状无法区分：`src/ssh/mod.rs:478` 把所有断线一律报成
  「远程关闭了会话」，`connect.log` 也不记会话中途断线；`ClientHandler` 未实现 russh 的 `disconnected` 回调。

另外用户希望在左侧主机信息栏看到 Claude 的用量（5 小时会话额度、本周额度）、当前模型与 effort。

## 目标

1. **断线原因可见**：每次会话中途断线，把真实原因与连接存活时长写入 `connect.log`，标签状态显示真实原因。
2. **持久会话**：按连接可选开启；开启后断线重连回到同一个 tmux 会话，claude 等进程原样在跑。
3. **侧栏 Claude 监控**：一份账号额度（会话 / 本周，含重置时间）+ 逐行列出该主机上每个运行中的 claude 会话
   （名称、模型、effort、状态）。

## 非目标

- 本次**不调整**心跳 / 超时参数——等第 1 项的日志证明是心跳误杀再改。
- 不做 mosh / 自研 UDP 传输。
- 不让 iShell 的 MCP（AI 控制代理）在 tmux 内工作（见约束）。
- 不调用 Anthropic 的用量接口、不读取 Claude 登录凭据。

## 反目标（做了也算失败的情况）

- 持久会话开启后，重连时 iShell 往 tmux 里的 claude 输入框敲入任何字符（例如自动 `cd` 恢复目录）。
- 未经用户点击就修改服务器上的 `~/.claude/settings.json`。
- 安装监控把用户原有的 statusline 弄坏或弄没。
- 持久会话影响用户自己平时使用的 tmux（会话、配置）。
- 未开启新选项的连接行为发生任何变化。

## 约束

- iShell MCP 靠「进程祖先里有已登记的登录 shell」认主（`src/bin/ishell-mcp.rs:36-47`）。tmux 里的进程祖先是
  tmux 服务器，因此**持久会话下 iShell MCP 不可用**。用户当前未配置 iShell MCP，可接受；界面上要写明。
- 服务器不保证装有 `jq`/`python3`；远端脚本只用 POSIX `sh` + 常见工具，JSON 解析放在 iShell 本地（已依赖 `serde_json`）。
- Claude 的模型 / effort / 额度百分比**只**通过 statusline 接口输出（2.1.332 中已确认字段：`session_id`、
  `model.display_name`、`effort.level`、`rate_limits.five_hour|seven_day.{used_percentage,resets_at}`）。
  `effort`、`rate_limits` 为可选字段（模型不支持 effort / 非订阅账号时缺失），显示需容忍缺失。
- `~/.claude/sessions/<pid>.json` 记录每个运行中的 claude：`pid`、`sessionId`、`name`、`status`（busy/idle/waiting）。

## 方案选择（Approaches）

**第 2 项持久会话**
- **A（采用）**：开启后不请求普通 shell，改用带 PTY 的 exec 请求运行 tmux；服务器没装 tmux 则退回登录 shell。
  终端里看不到注入命令、不进历史、不与 shell 启动抢时机。
- B：登录后往 shell 里敲 tmux 命令。可见、进历史、有竞态。否决。
- C：服务器 `.bashrc` 自动进 tmux。零代码，但影响所有客户端、无法按连接开关。否决。

**第 3 项监控安装方式**
- **A（采用）**：侧栏 Claude 区域「启用 Claude 监控」按钮，一键安装 statusline 脚本，修改前备份 settings.json。
- B：每次连接自动安装。会静默修改每台服务器的 Claude 配置。否决（反目标）。
- C：只给一段配置让用户手贴。体验差。否决。

**数据来源**（无可选项）：statusline 是唯一同时提供额度、模型、effort 的通道；会话文件与对话记录缺字段，
用量 API 需读凭据。

**多会话显示**（用户已选）：额度只显示一份（按账号计，所有会话相同，取最近更新的那份）；下方逐行列出每个会话。

## 设计

### 1. 断线原因记录

- `ClientHandler` 新增共享槽 `disconnect_reason: Arc<Mutex<Option<String>>>`，实现 `Handler::disconnected`：
  把 `DisconnectReason` 翻译成人话写进槽，然后**保持 russh 默认返回值**（`ReceivedDisconnect → Ok(())`，
  `Error(e) → Err(e)`），不改变现有行为。
- 翻译（中英双语，走 `i18n`）：
  - `KeepaliveTimeout` → 「心跳超时：约 120 秒未收到服务器任何数据」
  - `InactivityTimeout` → 「空闲超时」
  - IO 错误按 `ErrorKind` 区分：`ConnectionReset`（连接被重置）、`ConnectionAborted`、`BrokenPipe`、
    `UnexpectedEof`（对端/中间设备关闭）、`TimedOut`，其余附原始错误文本
  - `ReceivedDisconnect(info)` → 「服务器主动断开：<reason_code> <message>」
- 跳板机连接：`JumpHandler` 同样实现，写进同一个槽（若跳板机先断，目标连接看到的只是流结束，跳板机原因更有用）。
- worker（`src/ssh/mod.rs` shell 通道返回 `Eof/Close/None` 处）：读取槽里的原因；为防回调与通道关闭的先后竞态，
  槽为空时最多等待约 500ms。有原因 → `Disconnected("连接断开：<原因>")`；无原因且是 Eof/Close → 维持
  「远程关闭了会话」。
- `connect.log` 追加一行：`session ended after <时长>: <原因>`（时长从 `connected + authenticated` 算起）。
- 主动关闭标签 / 用户 `exit` 不记为异常（沿用现有 `shell_exited` 判断）。

### 2. 持久会话（tmux）

- 配置：`SavedConnection`、`ConnectConfig` 新增 `persistent_session: bool`（`#[serde(default)]`，默认 false）；
  连接编辑表单在 agent/X11 转发旁加复选框「持久会话（tmux）」，悬停说明：断线后进程保留、重连自动接回；
  需服务器装 tmux；会话内 iShell AI 控制（MCP）不可用。本机会话不显示此项。
- tmux 会话名：`ishell-<连接名规整>-<n>`，规整只保留 `[A-Za-z0-9_-]`（中文等替换为 `_`，空则用 `user@host`）；
  `n` = 当前已打开的、指向同一 `user@host:port` 且开启持久会话的标签中本标签的序号（从 1 起）。
  名字在**标签创建时**定下并存进该标签的 cfg，重连沿用；重开 iShell 后第一个标签自然得到 `-1`，接回原会话。
- 打开通道：`open_shell` 在 `persistent_session` 时，PTY/环境变量请求不变，把 `request_shell` 换成
  `exec(command)`，command 为 POSIX sh：
  ```sh
  if command -v tmux >/dev/null 2>&1; then
    exec tmux -L ishell new-session -A -D -s '<name>' \; <选项…>
  fi
  exec "${SHELL:-/bin/sh}" -l
  ```
  - `-L ishell`：独立 tmux 服务器，不碰用户自己的 tmux 会话与配置状态。
  - `-A -D`：已存在则接入并踢掉残留的旧客户端（幽灵连接），避免窗口尺寸被旧客户端卡住。
  - 选项（让它用起来像普通终端）：`status off`；关闭备用屏幕（`terminal-overrides` 加 `smcup@:rmcup@`），
    使 iShell 原生滚动历史与鼠标选择照常可用；`escape-time` 调小（tmux 默认 500ms 会让 claude 里的 Esc 迟钝）；
    真彩色透传（`terminal-features`/`terminal-overrides` 加 RGB）。具体写法与「选项是否在客户端接入前生效」
    由实现时在本机 tmux 上实测确定。
  - 退回分支：服务器没装 tmux 时提示一次状态「服务器未安装 tmux，已使用普通 shell」（可由 exec 里先输出一行
    标记、或单独 exec 探测实现，实现者择一）。
- 重连：持久会话标签**不做** OSC 7 自动 `cd` 恢复（`reconnect_session` 里不置 `restore_cwd`）——反目标。
- 结束语义：tmux 里最后一个 shell `exit` → tmux 退出 → exec 通道 `ExitStatus` → 沿用 `shell_exited`，不自动重连。
  用户关闭标签：不杀 tmux 会话（claude 继续跑；重开同序号标签可接回）。
- MCP 登记照常执行（登记到的是 tmux 客户端进程），不报错也不刻意屏蔽。

### 3. 侧栏 Claude 监控

**服务器端（一键安装）**
- 脚本 `~/.ishell/claude-statusline.sh`（POSIX sh，0700）：从 stdin 读入 JSON；用 `grep -o` 提取 `session_id`
  （容忍空白）；原子写入 `~/.ishell/claude/<session_id>.json`（先写 `.tmp` 再 `mv`）；若存在
  `~/.ishell/claude-statusline.orig`（用户原有 statusline 命令），把同一份 JSON 交给它执行并原样输出其结果，
  否则不输出（Claude 状态行保持空白）。
- 安装流程（由 worker 通过 exec 完成，JSON 编辑在 iShell 本地做）：
  1. `cat ~/.claude/settings.json`（不存在视为 `{}`；解析失败则中止并提示，不覆盖）；
  2. 已是我们的脚本 → 只重写脚本（幂等），提示「已启用」；
  3. 否则若已有 `statusLine.command`，写入 `.orig`；把原文件备份为 `settings.json.ishell-bak`；
  4. 设置 `statusLine = {"type":"command","command":"~/.ishell/claude-statusline.sh"}`，保留其余字段与顺序，
     原子写回（`.tmp` + `mv`）；
  5. 提示：新启动的 claude 生效；已在运行的 claude 需重启或等其重新读取配置。
- 不提供卸载按钮（本次范围外）；设计上卸载 = 恢复 `.orig` 到 `statusLine.command` 并删除脚本，留作后续。

**采集（复用现有 2s 探测）**
- `PROBE_CMD` 追加 `===CLAUDE===` 段：仅当 `~/.claude/sessions` 存在时，对每个 `<pid>.json` 检查 `/proc/<pid>`
  存活，存活则输出 `S <文件内容单行>`；再输出 `~/.ishell/claude/*.json` 中最近 24h 内修改过的文件
  `L <文件内容单行>`；`~/.ishell/claude-statusline.sh` 存在则输出 `I 1`。输出量上限（如 64KB）防失控。
- `SysInfo` 新增 `claude: Option<ClaudeInfo>`：
  - `installed: bool`
  - `limits: Option<ClaudeLimits>`：取所有 L 记录里最近更新的那份的 `five_hour`/`seven_day` 的 `used_percentage`
    与 `resets_at`（纪元秒）；`resets_at` 已过的窗口显示「已重置」而非旧百分比。
  - `sessions: Vec<ClaudeSession>`：每个存活的 S 记录一行，按 `sessionId` 关联 L 记录得到模型 display_name 与
    effort；无 L 记录时模型显示「—」。字段：name、model、effort、status。
- 解析失败的单条记录跳过，不影响其余监控数据。

**侧栏显示**（主机信息与 CPU 等之后、进程列表之前；主机上没有 `~/.claude/sessions` 时整段不显示）
```
Claude
 会话额度  ████░░░░  42%   2h13m 后重置
 本周额度  █░░░░░░░  18%   周四 08:00 重置
 ● ishell-61       Opus 5.5 · high   运行中
 ○ enterprise-kb   Opus 5.5 · high   空闲
```
- 未安装 → 显示「启用 Claude 监控」按钮（点击后执行安装，结果以 toast 提示）。
- 已安装但还没有任何 L 记录 → 额度行显示「等待 Claude 刷新状态 …」。
- 状态映射：busy=运行中、idle=空闲、waiting=等待确认；颜色沿用侧栏现有调色板。
- 额度条复用 `meter_row`；重置时间 <24h 显示相对时长，否则显示星期 + 时分（本机时区）。

## 留给实现者决定

- tmux 选项的确切写法与生效时机（需实测）；无 tmux 时的提示方式。
- 等待断线原因的具体时长（≈500ms 以内即可）。
- 侧栏按钮到 worker 的命令通道细节（参照现有 sidebar 输出参数 + `UiCommand` 模式）。
- 每个新逻辑的单元测试：断线原因翻译、tmux 会话名规整与序号、`===CLAUDE===` 段解析、settings.json 改写
  （含已有 statusline、无文件、非法 JSON、已安装幂等四种情形）。

## 验证

- `cargo test`、`scripts/precheck.sh --quick` 通过。
- 本机实测：连到本机 sshd（`127.0.0.1`）开启持久会话 → 在 tmux 里启动长进程 → 杀掉 iShell 的连接
  （如 `ss -K` 或断网模拟）→ 自动重连后进程仍在、屏幕无多余输入；`connect.log` 出现对应断线原因。
- 在本 VPS 上点「启用 Claude 监控」→ 新开的 claude 会话出现在侧栏，额度与 `/usage` 一致；原 settings.json 已备份。
