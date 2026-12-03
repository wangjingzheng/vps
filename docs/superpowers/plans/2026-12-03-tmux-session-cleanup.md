# tmux 会话清理 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 主动关闭持久会话标签时三按钮询问是否结束 tmux 会话；侧栏列出并可结束 VPS 上的 `ishell-*` tmux 会话。

**Architecture:** 现有 2 秒一次的主机探测（`PROBE_CMD`）加 `===TMUX===` 段 → `SysInfo.tmux`；worker 新增
`UiCommand::KillTmuxSession`，在命令循环里**内联 await**（带 5s 超时）执行 kill，因此紧随其后的 `Disconnect`
一定在 kill 完成后才处理；UI 侧改造 `close_tab_dialog`，侧栏新增 `tmux` 区。

**Tech Stack:** Rust、egui、russh（`exec_capture`）。

**Spec:** `docs/superpowers/specs/2026-12-03-tmux-session-cleanup-design.md`

## Global Constraints

- 只处理 `tmux -L ishell` 服务器上、名字匹配 `ishell-[A-Za-z0-9_-]+` 的会话；不合规的名字既不显示也不 kill。
- 远程命令只走 exec 通道（`exec_capture`），不往终端敲字符。
- 网络断开 / 自动重连路径不得出现任何 tmux 弹窗或 kill。
- 所有文案用 `crate::i18n::tr(中, 英)`。
- 非持久会话标签、退出 iShell 的行为不变（退出框只加一行说明）。

## Review Focus

- 关闭的标签里同时有 AI 窗口（非持久）：只对带 `cfg.tmux_session` 且已连接的成员发 kill。→ Task 4 测 `close_dialog_kind`。
- 探测输出里混入非 ishell 名字或带引号/分号的名字：解析时丢弃，kill 构造返回 None。→ Task 1、Task 2 测试。
- tmux 未安装 / 没有 ishell 服务器：段为空，侧栏不显示该区，不报错。→ Task 1 测试。
- kill 时网络卡住：5s 超时后继续处理后续命令（Disconnect 不被无限阻塞）。→ Task 2 用超时常量，人工核对。
- 侧栏「结束」一个有客户端连着的会话：确认框文字必须警告。→ Task 3 测 `kill_confirm_text`。

---

### Task 0: 提交问题 1 的修复（tmux 放行 OSC 52）

- [ ] `cargo test --bin ishell tmux_command` 全过
- [ ] Commit `src/ssh/auth.rs`：`fix(tmux): forward OSC 52 so claude can copy inside persistent sessions`

### Task 1: 探测 tmux 会话列表

**Files:**
- Modify: `src/proto.rs`（`SysInfo` 加字段、新结构、名字校验）
- Create: `src/ssh/tmux_probe.rs`（解析）
- Modify: `src/ssh/sysinfo.rs`（`PROBE_CMD` 加段、`parse` 填字段）、`src/ssh/mod.rs`（`mod tmux_probe;`）

**Interfaces — Produces:**
- `pub struct TmuxSessionInfo { pub name: String, pub attached: u32, pub activity: u64, pub command: String }`（`#[derive(Clone, Debug, Default, PartialEq)]`）
- `SysInfo.tmux: Vec<TmuxSessionInfo>`（Default 为空）
- `pub fn is_ishell_tmux_name(s: &str) -> bool`（`proto.rs`）
- `pub(super) fn parse_tmux_section(body: &str) -> Vec<TmuxSessionInfo>`

- [ ] **Step 1: 写失败测试**（`tmux_probe.rs`、`sysinfo.rs`、`proto.rs` 内 `#[cfg(test)]`）
  - `parses_tab_separated_rows`：`"ishell-a-1\t1\t1764700000\tclaude\nishell-b-2\t0\t1764500000\tbash\n"` → 两项，字段对应。
  - `drops_foreign_and_malformed`：`"mywork\t0\t1\tbash\nishell-x;rm\t0\t1\tbash\nishell-ok-1\tx\t1\tbash\nishell-c-3\t0\t5\n"` → 只剩 `ishell-c-3`（command 为空串）。
  - `is_ishell_tmux_name`：`ishell-a-1` 真；`ishell-`、`ishell-a'b`、`foo-1` 假。
  - `probe_cmd_has_tmux_section_before_end`：`PROBE_CMD` 含 `===TMUX===` 且在 `===END===` 之前，含 `tmux -L ishell list-sessions`。
  - `tmux_empty_without_section`：无 TMUX 段时 `info.tmux.is_empty()`。
- [ ] **Step 2:** `cargo test --bin ishell tmux` → 编译失败/FAIL
- [ ] **Step 3: 实现**
  - `PROBE_CMD` 在 `===END===` 前加：
    `echo '===TMUX==='; command -v tmux >/dev/null 2>&1 && tmux -L ishell list-sessions -F '#{session_name}	#{session_attached}	#{session_activity}	#{pane_current_command}' 2>/dev/null`（字段间是真 Tab）
  - 解析：按 `\t` 切，至少 3 列；名字过校验；attached/activity 解析失败则丢弃该行；第 4 列缺省空串。
- [ ] **Step 4:** 测试通过
- [ ] **Step 5: Commit** `feat(tmux): probe ishell tmux sessions for the sidebar`

### Task 2: worker 执行 kill

**Files:** Modify `src/proto.rs`、`src/ssh/auth.rs`（命令构造）、`src/ssh/mod.rs`（命令循环）、`src/app/session_events.rs`（事件处理）

**Interfaces — Produces:**
- `UiCommand::KillTmuxSession { name: String }`
- `WorkerEvent::TmuxKilled { name: String, ok: bool, message: String }`
- `pub(super) fn tmux_kill_command(name: &str) -> Option<String>`（`auth.rs`，名字不合规返回 None）

- [ ] **Step 1: 失败测试**（`auth.rs` 的 `tmux_command_tests`）
  - `kill_command_quotes_valid_name`：`tmux_kill_command("ishell-a-1") == Some("tmux -L ishell kill-session -t 'ishell-a-1'".into())`
  - `kill_command_rejects_unsafe_name`：`"ishell-a';reboot;'"`、`"other"` → None
- [ ] **Step 2:** 运行 → FAIL
- [ ] **Step 3: 实现**
  - `mod.rs` 命令循环新增分支：**不 spawn**，直接 `tokio::time::timeout(Duration::from_secs(5), exec_capture(&handle, &cmd)).await`；结果发 `TmuxKilled`（名字不合规 → ok=false）。注释说明为何内联：保证随后的 `Disconnect` 在 kill 完成后才处理。
  - 本机（Local）worker 若有独立命令循环，忽略该命令即可。
  - `session_events.rs`：`TmuxKilled` → ok 时 `status` 提示「已结束 tmux 会话 X」；失败推 `pending.warn`。
- [ ] **Step 4:** `cargo test --bin ishell` 全过、`cargo build` 无警告
- [ ] **Step 5: Commit** `feat(tmux): worker command to kill an ishell tmux session`

### Task 3: 侧栏「tmux 会话」区

**Files:** Create `src/ui/sidebar/tmux.rs`；Modify `src/ui/sidebar/mod.rs`（`show` 增参并调用）、`src/app/mod.rs`（传参、确认框状态）、`src/app/dialogs.rs` 或新建 `src/app/tmux_kill.rs`（确认框）

**Interfaces — Produces:**
- `pub fn tmux_section(ui: &mut egui::Ui, sessions: &[TmuxSessionInfo], own: Option<&str>, now: u64, kill_click: &mut Option<(String, bool)>)` —— 点「结束」置 `(name, attached>0)`
- `pub fn idle_label(attached: u32, activity: u64, now: u64) -> String`
- `pub fn kill_confirm_text(name: &str, attached: bool) -> String`
- `App.pending_tmux_kill: Option<(u64 /*session uid*/, String, bool)>`

- [ ] **Step 1: 失败测试**（`tmux.rs`）
  - `idle_label`：attached=1 → 含「使用中」；attached=0、now-activity=90s → 「闲置 1 分钟」；=3h → 「闲置 3 小时」；=3d+1h → 「闲置 3 天」。（i18n 测试环境默认中文，参照 `claude.rs` 现有测试写法）
  - `kill_confirm_text("ishell-a-1", true)` 含「正在使用」；`false` 不含。
- [ ] **Step 2:** 运行 → FAIL
- [ ] **Step 3: 实现**
  - 区段在 Claude 区之后，`info.tmux` 为空不显示。每行：名字去掉 `ishell-`、`idle_label`、command；`own` 那行标「当前」且无按钮。排版仿 `claude.rs`。
  - App：`kill_click` 有值 → `pending_tmux_kill = Some((s.uid, name, attached))`；模态框两按钮「结束」(DANGER)/「取消」，文案用 `kill_confirm_text`；确认 → 该 uid 会话的 `cmd_tx.send(KillTmuxSession{name})`。会话已不在则丢弃。
- [ ] **Step 4:** 测试通过；`cargo build`
- [ ] **Step 5: Commit** `feat(sidebar): list ishell tmux sessions with a kill button`

### Task 4: 关标签三按钮询问

**Files:** Modify `src/app/editor_win.rs`（`close_tab_dialog`）、`src/app/session.rs`（纯函数）、`src/app/dialogs.rs`（退出框一行说明）

**Interfaces — Produces:**
- `pub(super) enum CloseKind { Plain, AskTmux }`
- `pub(super) fn close_dialog_kind(members: &[(bool /*persistent*/, bool /*connected*/)]) -> CloseKind` —— 任一成员持久且已连接 → `AskTmux`
- `pub(super) fn closing_leaves_tmux(members: &[(bool, bool)]) -> bool` —— 有持久但未连接的成员 → true（关后提示）

- [ ] **Step 1: 失败测试**（`session.rs` 测试模块）
  - `[(false,true)]` → Plain；`[(true,true)]` → AskTmux；`[(true,false)]` → Plain；`[(false,true),(true,true)]` → AskTmux。
  - `closing_leaves_tmux(&[(true,false)])` 真；`&[(true,true)]` 假；`&[(false,false)]` 假。
- [ ] **Step 2:** 运行 → FAIL
- [ ] **Step 3: 实现**
  - `AskTmux` 时弹窗显示原有提示 + 「tmux 会话里正在运行：X」（从该会话 `sysinfo.tmux` 按 `cfg.tmux_session` 查 command；查不到省略），按钮「结束会话并关闭」(DANGER) /「保留会话」/「取消」。
  - 「结束会话并关闭」：对每个持久且已连接的成员先 `cmd_tx.send(KillTmuxSession{name})`，再按原逻辑 close（发 `Disconnect`）。worker 按序处理，保证先 kill。
  - `Plain` 保持原两按钮。关闭后若 `closing_leaves_tmux` → `pending.warn` 推「tmux 会话已保留，可在侧栏清理」。注意：不需要确认就直接关的路径（`request_close_one`、标签 × 的无确认分支）也要走这个提示。
  - 退出确认框：任一会话 `cfg.tmux_session.is_some()` 时加一行「持久会话（tmux）将保留，下次连接自动接回」。
- [ ] **Step 4:** `cargo test` 全过；`cargo clippy --all-targets` 无新增警告
- [ ] **Step 5: Commit** `feat(tmux): ask whether to end the tmux session when closing a tab`

### Task 5: 端到端核对（VPS 上，无 GUI）

- [ ] 用 Task 1 的 `PROBE_CMD` 片段在 VPS 上跑一次，确认输出能被解析（真实 Tab 分隔）
- [ ] 用 `tmux -L ishell-e2e` 起一个会话，对 `tmux_kill_command` 的输出（替换 socket）执行，确认会话消失
- [ ] GUI 行为（弹窗、侧栏）需在 Mac 上编译验证——列入交给用户的验证清单
