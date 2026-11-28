# 断线原因 · 持久会话 · Claude 监控 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让断线原因可见、让断线后 claude 等进程留在 tmux 里可接回、在侧栏显示 Claude 额度与各会话模型/effort。

**Architecture:** 断线原因走 russh `Handler::disconnected` → 共享槽 → worker 上报 + `connect.log`。持久会话在 `open_shell`
里把 `request_shell` 换成运行 `tmux -L ishell new-session -A -D` 的 PTY exec。Claude 监控由一键安装的 statusline 脚本
把 Claude 的 statusline JSON 落盘，现有 2s `PROBE_CMD` 追加 `===CLAUDE===` 段读回，本地用 serde_json 解析，侧栏渲染。

**Tech Stack:** Rust 2021, russh 0.61, tokio, egui/eframe 0.34, serde_json；远端 POSIX sh + tmux。

**Spec:** `docs/superpowers/specs/2026-11-28-connection-resilience-and-claude-monitor-design.md`

## Global Constraints

- 所有用户可见文案用 `crate::i18n::tr("中文", "English")` 或 `match crate::i18n::current()` 双语。
- 新增持久化字段一律 `#[serde(default)]`，未开启新选项的连接行为零变化。
- 远端脚本只用 POSIX `sh` 与常见工具（不依赖 jq/python3）。JSON 解析/改写在 iShell 本地做（`serde_json`，需 `preserve_order` 以保留字段顺序——若未启用则在 Task 5 启用）。
- 不调整 `keepalive_interval`/`keepalive_max`/`inactivity_timeout`。
- tmux 一律走独立 socket：`tmux -L ishell`。
- 测试与代码同文件 `#[cfg(test)] mod tests`（沿用项目风格）。clippy 门禁：`scripts/precheck.sh --quick`。
- 不自行 `git commit`；全部完成后由用户决定提交。

## Review Focus

1. **持久会话重连时往 tmux 里敲字**（自动 `cd`、AI 注入片段）——必须一个字节都不发。Task 3 测 `reconnect_session` 对持久会话不置 `restore_cwd`。
2. **settings.json 是非法 JSON / 含注释 / 非对象**——必须中止且不覆盖文件。Task 5 测 `rewrite_settings` 返回 Err。
3. **用户原有 statusLine**——必须保存为 `.orig` 并继续生效；重复安装幂等，不能把我们的脚本当成「原有命令」存进 `.orig`。Task 5 测。
4. **`resets_at` 已过 / `rate_limits`、`effort` 字段缺失**——显示「已重置」/「—」，不崩、不显示旧百分比。Task 4 测。
5. **连接名含中文/空格/引号**——tmux 会话名与 shell 引用必须安全。Task 2/3 测 `tmux_session_name` 与 `tmux_command` 的引用。

---

### Task 1: 断线原因记录

**Files:**
- Modify: `src/ssh/auth.rs`（`ClientHandler`/`JumpHandler` 结构体与 `impl Handler`，`connect()` 构造处）
- Modify: `src/ssh/mod.rs`（`run()` 解构 `connect` 返回值；`:478` 附近 Eof/Close/None 分支）
- Modify: `src/connlog.rs`（新增 `fmt_duration` 若无现成）

**Interfaces:**
- Produces: `pub(super) type DisconnectSlot = Arc<Mutex<Option<String>>>;`（std Mutex）
- Produces: `pub(super) fn describe_disconnect(reason: &russh::client::DisconnectReason<russh::Error>) -> String`
- `connect()` 的返回元组追加 `DisconnectSlot`。

- [ ] **Step 1: 写失败测试**（`src/ssh/auth.rs` tests）
  - `describe_keepalive_timeout`：`DisconnectReason::Error(russh::Error::KeepaliveTimeout)` 的中文结果包含 `"心跳超时"` 与 `"120"`。
  - `describe_io_reset`：`russh::Error::IO(io::Error::from(ErrorKind::ConnectionReset))` 结果包含 `"重置"`。
  - `describe_io_eof`：`ErrorKind::UnexpectedEof` 结果包含 `"关闭"`。
  - `describe_unknown_keeps_text`：`russh::Error::Disconnect` 结果非空且包含其 `Display` 文本。
  （测试前 `crate::i18n` 置中文；查看现有测试如何设语言，沿用。）
- [ ] **Step 2:** `cargo test describe_` → 编译失败（函数不存在）。
- [ ] **Step 3: 实现** `describe_disconnect`；`ClientHandler`、`JumpHandler` 加字段 `disconnect_reason: DisconnectSlot`，各自实现
  `async fn disconnected(&mut self, reason) -> Result<(), Self::Error>`：槽为空时写入（跳板机写前缀「跳板机：」），然后返回
  russh 默认语义（`ReceivedDisconnect → Ok(())`，`Error(e) → Err(e)`）。`connect()` 创建一个槽，两个 handler 共享，并返回。
  `ReceivedDisconnect(info)` 文案：「服务器主动断开：{reason_code:?} {message}」。
- [ ] **Step 4:** `run()` 在 shell 通道 `Eof|Close|None` 分支：若槽为空，每 50ms 查一次、最多 500ms；有原因 →
  `Disconnected(tr("连接断开：", "Disconnected: ") + 原因)`，否则保持原文案「远程关闭了会话」。
  同时 `connlog::note(&format!("session ended after {}: {}", 时长, 原因或 "remote closed"))`，时长自 `connected + authenticated` 起算。
  `ExitStatus`（用户 exit）路径不写 "ended" 异常记录以外的东西——沿用现状，仅 note `session ended after …: shell exited`。
- [ ] **Step 5:** `cargo test describe_` 通过；`cargo build` 无新警告。

### Task 2: 持久会话配置与会话名

**Files:**
- Modify: `src/proto.rs`（`ConnectConfig` + `local()`）
- Modify: `src/store/connections.rs`（`SavedConnection`，以及 `:442` 处构造）
- Modify: `src/ui/connect/mod.rs`、`form.rs`、`form_view.rs`（字段、load/save/to_config、复选框）
- Modify: 其余 `ConnectConfig {` 构造点：`src/app/demo_init.rs`、`src/app/mcp_bridge.rs:450`、`src/ssh/mcp_deploy.rs:260`、`src/ssh/auth.rs:1752`
- Modify: `src/app/session.rs`（`spawn_session` 赋会话名）

**Interfaces:**
- Produces: `ConnectConfig.persistent_session: bool`，`ConnectConfig.tmux_session: Option<String>`（仅 spawn 时填）
- Produces: `SavedConnection.persistent_session: bool`（`#[serde(default)]`）
- Produces: `pub fn tmux_session_name(label: &str, username: &str, host: &str, ordinal: usize) -> String`（`src/proto.rs`）

- [ ] **Step 1: 写失败测试**（`src/proto.rs` tests）
  - 规则：非 `[A-Za-z0-9_-]` 的**连续**字符折成一个 `_`，首尾 `_` 去掉；结果为空则用 `"{username}_{host}"` 再规整。
  - `tmux_name_ascii`：`("印度 VPS", "wjz", "1.2.3.4", 1)` → `"ishell-VPS-1"`。
  - `tmux_name_empty_label`：`("", "wjz", "1.2.3.4", 2)` → `"ishell-wjz_1_2_3_4-2"`。
  - `tmux_name_quotes`：`("a'b\"c;d", "u", "h", 1)` → `"ishell-a_b_c_d-1"`。
  - `saved_connection_default_off`：反序列化不含该字段的旧 JSON → `persistent_session == false`。
- [ ] **Step 2:** `cargo test tmux_name` 失败。
- [ ] **Step 3: 实现** 函数与字段；表单在 X11 复选框后加「持久会话（tmux）」复选框（本机连接不显示），悬停文案：
  「断线后服务器上的进程（如 claude）继续运行，重连自动接回。需服务器安装 tmux；会话内 iShell AI 控制（MCP）不可用。」
  `spawn_session`：`cfg.persistent_session && !cfg.is_local()` 时，`ordinal` = 现有 `self.sessions` 里
  `persistent_session` 且 `(username, host, port)` 相同的会话数 + 1，但要跳过已被占用的名字（取最小未占用序号），写入 `cfg.tmux_session`。
  `reconnect_session` 用 `s.cfg.clone()`，名字随之沿用。
- [ ] **Step 4:** `cargo test tmux_name saved_connection_default_off` 通过；`cargo build` 通过（所有构造点补字段，默认 false/None）。

### Task 3: 用 tmux 打开持久会话

**Files:**
- Modify: `src/ssh/auth.rs`（`open_shell` 增参 `tmux_session: Option<&str>`；新增 `tmux_command`）
- Modify: `src/ssh/mod.rs`（调用处传 `cfg.tmux_session.as_deref()`）
- Modify: `src/app/session.rs`（`reconnect_session`：持久会话不置 `restore_cwd`）

**Interfaces:**
- Produces: `pub(super) fn tmux_command(name: &str) -> String`

- [ ] **Step 1: 本机实测 tmux 选项**（tmux 已装在本机）：确认 `tmux -L ishell-test -f /dev/null new-session -A -D -s t \; set -g status off \; set -sg escape-time 10 \; set -ga terminal-overrides ',*:smcup@:rmcup@,*:RGB'` 能一次性生效于首次接入的客户端（`tmux -L ishell-test show -g status` 等核对），并确认第二次 `-A -D` 接入时会把旧客户端踢掉。结论写进 `tmux_command` 的注释。测完 `tmux -L ishell-test kill-server`。
- [ ] **Step 2: 写失败测试**
  - `tmux_command_quotes_name`：`tmux_command("ishell-a-1")` 包含 `-L ishell`、`new-session -A -D -s 'ishell-a-1'`、以 `exec "${SHELL:-/bin/sh}" -l` 结尾的退回分支，且无 tmux 时先 `printf` 一行可识别的提示（`[iShell] tmux not found`）。
  - `reconnect_persistent_skips_cwd_restore`：若 `reconnect_session` 难以在测试中构造 App，则把判定抽成 `fn wants_cwd_restore(cfg: &ConnectConfig) -> bool`，测 `persistent_session=true → false`、`false → true`。
- [ ] **Step 3:** 测试失败。
- [ ] **Step 4: 实现** `tmux_command`（名字已在 Task 2 规整为安全字符集，仍用单引号包裹）；`open_shell` 在 `Some(name)` 时
  `channel.exec(false, tmux_command(name))` 替代 `request_shell`，其余 PTY/env/agent/X11 请求不变。
  `reconnect_session`：`s.restore_cwd = wants_cwd_restore(&s.cfg);`。
- [ ] **Step 5:** 测试通过，`cargo build` 通过。

### Task 4: `===CLAUDE===` 采集与解析

**Files:**
- Create: `src/ssh/claude_probe.rs`（段脚本常量 + 解析）
- Modify: `src/ssh/sysinfo.rs`（`PROBE_CMD` 在 `===END===` 前拼入段；`parse` 调用解析）
- Modify: `src/ssh/mod.rs`（`mod claude_probe;`）
- Modify: `src/proto.rs`（类型 + `SysInfo.claude`）

**Interfaces:**
- Produces（`src/proto.rs`）：
  ```rust
  pub struct ClaudeInfo { pub installed: bool, pub limits: Option<ClaudeLimits>, pub sessions: Vec<ClaudeSession> }
  pub struct ClaudeLimits { pub five_hour: Option<ClaudeWindow>, pub seven_day: Option<ClaudeWindow> }
  pub struct ClaudeWindow { pub used_percent: f32, pub resets_at: Option<u64> /* 纪元秒 */ }
  pub struct ClaudeSession { pub name: String, pub status: String, pub model: Option<String>, pub effort: Option<String> }
  ```
  `SysInfo.claude: Option<ClaudeInfo>`（None = 远端没有 `~/.claude/sessions`）。均 `#[derive(Clone, Debug, Default)]`。
- Produces: `pub(super) fn parse_claude_section(raw: &str) -> Option<ClaudeInfo>`

- [ ] **Step 1: 写失败测试**（`claude_probe.rs` tests），输入为段原文：
  - `no_section_is_none`：空串 → `None`。
  - L 行格式为 `L <mtime纪元秒> <json>`（见 Step 3）。
  - `sessions_joined_with_statusline`：一条 `S {"pid":1,"sessionId":"a","name":"x","status":"busy"}` + 一条 `L 1795830000 {"session_id":"a","model":{"display_name":"Opus 5.5"},"effort":{"level":"high"},"rate_limits":{"five_hour":{"used_percentage":42,"resets_at":1795840000},"seven_day":{"used_percentage":18.5,"resets_at":1796000000}}}` + `I 1` → installed、session x 的 model/effort 正确、limits 两窗百分比 42/18.5。
  - `latest_limits_win`：两条 L 的 mtime 不同，取 mtime 较大者的额度。
  - `missing_optional_fields`：L 无 `effort`、无 `rate_limits` → effort None、limits None，不 panic。
  - `bad_line_skipped`：一行非法 JSON 与一条合法 S 并存 → 仍得到 1 个会话。
  - `resets_at_iso_string_accepted`：`resets_at` 为 ISO 8601 字符串时也能解析为纪元秒（用 `"2026-11-28T08:00:00Z"`，期望 `1795852800`）；为数字时按秒（> 1e12 视作毫秒）。
- [ ] **Step 2:** `cargo test claude_probe` 失败。
- [ ] **Step 3: 实现**
  段脚本（拼进 `PROBE_CMD`）：`~/.claude/sessions` 不存在则不输出段；否则输出 `===CLAUDE===`，对每个 `*.json`
  取文件名 pid，`[ -d /proc/$pid ]` 才输出 `S ` + `tr -d '\n'` 后内容；`~/.ishell/claude/*.json` 中 `find -mmin -1440` 的输出
  `L ` + 内容；脚本存在输出 `I 1`；整段 `head -c 65536`。
  L 行输出为 `L <epoch> <json>`，epoch 取 `stat -c %Y`（statusline 脚本无 jq，不往 JSON 里注字段）。
  解析：额度取 mtime 最大的 L 中的 `rate_limits`；`resets_at` 已过当前时间的窗口在**显示层**处理（Task 6），解析层原样保留。
- [ ] **Step 4:** `cargo test claude_probe` 通过；`cargo test` 中现有 sysinfo 测试仍通过。

### Task 5: 一键安装 statusline

**Files:**
- Create: `src/ssh/claude_install.rs`
- Modify: `src/proto.rs`（`UiCommand::InstallClaudeMonitor`、`WorkerEvent::ClaudeMonitorInstalled { ok: bool, message: String }`）
- Modify: `src/ssh/mod.rs`（命令分发，仿 `DeployMcpAgent`：`tokio::spawn` 执行并回报）
- Modify: `Cargo.toml`（如需 `serde_json` 的 `preserve_order`）

**Interfaces:**
- Produces: `pub(super) const STATUSLINE_SCRIPT: &str`（脚本正文）、`pub(super) const OUR_COMMAND: &str = "~/.ishell/claude-statusline.sh";`
- Produces: `pub(super) enum Rewrite { AlreadyInstalled, Changed { new_json: String, orig_command: Option<String> } }`
- Produces: `pub(super) fn rewrite_settings(current: Option<&str>) -> anyhow::Result<Rewrite>`
- Produces: `pub(super) async fn install(handle: &Handle<ClientHandler>) -> (bool, String)`

- [ ] **Step 1: 写失败测试**
  - `no_file_creates_statusline`：`None` → `Changed`，`new_json` 解析后 `statusLine == {"type":"command","command":OUR_COMMAND}`，`orig_command == None`。
  - `keeps_other_fields_and_order`：`{"model":"opus","theme":"auto"}` → 新 JSON 中 `model`、`theme` 保留且在 `statusLine` 之前。
  - `existing_statusline_saved_as_orig`：`{"statusLine":{"type":"command","command":"~/my.sh"}}` → `orig_command == Some("~/my.sh")`。
  - `already_installed_is_idempotent`：`statusLine.command == OUR_COMMAND` → `AlreadyInstalled`。
  - `invalid_json_errors`：`"{ // comment\n}"` 与 `"[]"` → `Err`。
  - `script_is_posix`：`STATUSLINE_SCRIPT` 以 `#!/bin/sh` 开头，不含 `jq`、`python`、`[[`。
- [ ] **Step 2:** `cargo test claude_install` 失败。
- [ ] **Step 3: 实现**
  脚本：读 stdin 到变量；`grep -o '"session_id"[[:space:]]*:[[:space:]]*"[^"]*"'` 取 id（仅允许 `[A-Za-z0-9-]`，否则退出）；
  `mkdir -p ~/.ishell/claude` 写 `.tmp.$$` 再 `mv`；`~/.ishell/claude-statusline.orig` 存在则 `printf '%s' "$in" | sh -c "$(cat …orig)"`。
  `install()`：`exec_capture("cat ~/.claude/settings.json 2>/dev/null")`（区分「不存在」：先 `test -f` 用 exec_status）→
  `rewrite_settings` → 用 `exec_with_stdin` 依次：写脚本（`mkdir -p ~/.ishell && cat > ~/.ishell/claude-statusline.sh && chmod 700`）、
  有 orig 则写 `.orig`、`cp settings.json settings.json.ishell-bak`（文件存在时）、`mkdir -p ~/.claude && cat > settings.json.tmp && mv`。
  `AlreadyInstalled` 时只重写脚本。返回 `(true, 提示文案)`：「已启用 Claude 监控。新启动的 claude 立即生效；正在运行的 claude 重启后生效。」失败返回 `(false, 原因)`。
- [ ] **Step 4:** `cargo test claude_install` 通过。

### Task 6: 侧栏 Claude 区域

**Files:**
- Create: `src/ui/sidebar/claude.rs`
- Modify: `src/ui/sidebar/mod.rs`（`show` 增参 `claude_install_click: &mut bool`，在 CPU/内存等之后、进程表之前调用）
- Modify: `src/app/mod.rs:470`（传参；点击后 `s.cmd_tx.send(UiCommand::InstallClaudeMonitor)`）
- Modify: `src/app/session_events.rs`（`ClaudeMonitorInstalled` → `self.status` + `pending` 的 toast/warn，仿 `McpAgentDeployed`）

**Interfaces:**
- Consumes: Task 4 类型；Task 5 命令/事件。
- Produces: `pub fn claude_section(ui: &mut egui::Ui, info: &ClaudeInfo, now_epoch: u64, install_click: &mut bool)`
- Produces（纯函数，便于测试）：`pub fn reset_label(resets_at: Option<u64>, now: u64) -> String`、`pub fn status_label(status: &str) -> &'static str`

- [ ] **Step 1: 写失败测试**
  - `reset_relative`：`reset_label(Some(now+2*3600+13*60), now)` == `"2h13m 后重置"`（中文）。
  - `reset_passed`：`resets_at < now` → `"已重置"`。
  - `reset_far_uses_weekday`：> 24h → 含 `"重置"` 且含「周」字。
  - `status_map`：busy→`"运行中"`、idle→`"空闲"`、waiting→`"等待确认"`、其他→`"—"`。
- [ ] **Step 2:** 测试失败。
- [ ] **Step 3: 实现** 区域（标题图标用 `egui_phosphor` 现有图标，如 `ROBOT`/`SPARKLE` 择一）：
  未安装 → 一个小按钮「启用 Claude 监控」；已安装无额度 → 灰字「等待 Claude 刷新状态 …」；
  有额度 → 两行 `meter_row`（「会话额度」「本周额度」，已重置窗口显示 0% 与「已重置」）+ 重置文本；
  每个会话一行：状态圆点（busy 用强调色实心●，其余 ○）、名称、`模型 · effort`（缺失为「—」）、状态文字。
  `info.claude == None` 时整段不显示。
- [ ] **Step 4:** 测试通过；`cargo build` 通过。

### Task 7: 整体验证

- [ ] `cargo test` 全绿；`scripts/precheck.sh --quick` 通过（clippy 门禁）。
- [ ] `cargo build --release`。
- [ ] 端到端（本机 sshd，`127.0.0.1`，用户 wjz）：
  1. 开启持久会话连接 → 在里面 `sleep 9999` → 用 `ss -K dst 127.0.0.1 dport = :22`（需权限，不行就 kill 对应 `sshd-session` 进程）断开 → 重连后 `sleep` 仍在、屏幕无多余输入；`~/.config/ishell/connect.log` 有 `session ended after …: <原因>`。
  2. 点「启用 Claude 监控」→ 检查 `~/.claude/settings.json`、`.ishell-bak`、脚本；新开 `claude` 后侧栏出现会话与额度（对照 `/usage`）。
  以上截图确认（`xwd` + 已有 `xwd2png.py`）。
- [ ] 汇报结果，询问是否提交。
