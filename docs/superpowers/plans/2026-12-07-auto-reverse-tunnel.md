# 连接时自动建立反向隧道（第一期）Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 连接设置里勾选一次，以后每次连上这台服务器，iShell 自动建立 `127.0.0.1:<服务器端口> → 本机 127.0.0.1:<本机端口>`
的远端转发；同一服务器多个标签只由一个持有、持有者没了别的标签接手；断线重连时认出并清掉自己的旧连接。

**Architecture:** 配置一路从 `SavedConnection` → 表单 → `ConnectConfig.reverse_tunnel`。worker 侧新模块
`src/ssh/tunnel.rs`：自动隧道的「申请 → 被拒则查监听者 → 是自己的旧连接就 kill → 否则按节奏重试」循环，
通过 `TunnelOps` trait 注入，用假实现测。App 侧新模块 `src/app/tunnel.rs`：按隧道键协调持有者
（`pick_holder` 纯函数 + `App::reconcile_tunnels` 每次 `pump_background` 末尾跑一遍），自动条目和手动转发同在
`Session.forwards` 里，重连重建沿用 `readd`（跳过待命条目）。

**Tech Stack:** Rust、egui、russh（`Handle::tcpip_forward`、`exec_capture`）、tokio。

**Spec:** `docs/superpowers/specs/2026-12-07-auto-reverse-tunnel-design.md`

## Global Constraints

- 服务器端只监听 `127.0.0.1`；本机目标固定 `127.0.0.1:<本机端口>`。
- 服务器端口 1024–65535 必填；本机端口 1–65535，默认 22。
- 新增的 `SavedConnection` 字段全部带 serde 默认值，旧配置文件照常读。
- 只结束 iShell 自己记下的旧连接进程（`stale_pid`），且该进程正在监听这个端口、`/proc/<pid>/comm` 是
  `sshd-session` 或 `sshd`、不是当前连接自己；认不准的一律不动。
- 重试节奏：被占用时第一次 2 秒后，之后每 15 秒；总时长 20 分钟；kill 旧连接后 1 秒重试。
- 手动添加的转发（本地 / 动态 / 远端）行为不变：`retry_when_busy = false`、`stale_pid = None`，仍走
  `WorkerEvent::ForwardStatus`。
- AI 新开的窗口（`mcp_bridge.rs`）、本机终端、演示数据、测试辅助连接的 `reverse_tunnel` 一律 `None`。
- 所有文案用 `crate::i18n::tr(中, 英)`；同一次最终失败只弹一次 toast。
- 远程命令只走 exec 通道（`exec_capture`），不往终端敲字符。
- 分支 `feature/improvements` 上 README 说明提交（`docs: note that this is an unofficial modified build…`）
  要保持在最顶上：全部任务做完后把它挪回顶部（见 Task 8）。

## Review Focus

- 两个同服务器标签同一帧新建、都还没连上：只能有一个成为持有者。→ Task 5 `pick_holder` 测试。
- 持有者正在等待自动重连（未连上但没停止），另一个同服务器标签已连上：**不改派**。→ Task 5 测试。
- 别的用户占着端口时 `ss` 输出没有 `users:(...)` 列：判为「被占用、无进程号」，绝不 kill。→ Task 3 测试。
- `stale_pid` 恰好等于当前连接自己的进程号（重连很快、服务器复用了号）：不 kill。→ Task 4 测试。
- 自动条目正在「等待端口释放」时用户删除它：重试立刻停（`RemoveForward` abort 任务），其他标签不接手。
  → Task 6 Step 5 实现时确认：`dismiss_tunnel` 对持有者发 `RemoveForward`、置 `dismissed` 后 `reconcile_tunnels`
  跳过该键（第 2 步）；worker 的 abort 沿用现有 `forwards.remove(&id)` 路径。真机验收时手动试一次。

---

### Task 1: 配置字段与保存

**Files:**
- Modify: `src/proto.rs`（`ConnectConfig`、`ConnectConfig::local()`）
- Modify: `src/store/connections.rs`（`SavedConnection` + 测试）
- Modify: `src/app/mcp_bridge.rs:454`、`src/app/demo_init.rs:16,327`、`src/ssh/auth.rs:2002`、
  `src/ssh/mcp_deploy.rs:260`、`src/app/session.rs:889`（测试辅助）：补 `reverse_tunnel: None`

**Interfaces:**
- Produces:
  - `pub struct ReverseTunnel { pub remote_port: u16, pub local_port: u16 }`（`#[derive(Clone, Copy, Debug, PartialEq, Eq)]`，在 `src/proto.rs`）
  - `ConnectConfig.reverse_tunnel: Option<ReverseTunnel>`
  - `SavedConnection.reverse_tunnel: bool`、`.reverse_tunnel_remote_port: u16`（serde 默认 0）、
    `.reverse_tunnel_local_port: u16`（serde 默认 22，函数 `default_tunnel_local_port()`）

- [ ] **Step 1: 写失败测试**（`src/store/connections.rs` 的 `tests` 模块）

```rust
#[test]
fn saved_connection_tunnel_defaults() {
    let c: SavedConnection = serde_json::from_str(r#"{"name":"x","host":"h"}"#).unwrap();
    assert!(!c.reverse_tunnel);
    assert_eq!(c.reverse_tunnel_remote_port, 0);
    assert_eq!(c.reverse_tunnel_local_port, 22);
}

#[test]
fn saved_connection_tunnel_roundtrip() {
    let c = SavedConnection { reverse_tunnel: true, reverse_tunnel_remote_port: 2231, reverse_tunnel_local_port: 2200, ..Default::default() };
    let back: SavedConnection = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
    assert!(back.reverse_tunnel);
    assert_eq!((back.reverse_tunnel_remote_port, back.reverse_tunnel_local_port), (2231, 2200));
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test --bin ishell saved_connection_tunnel`
Expected: 编译失败（字段不存在）

- [ ] **Step 3: 加字段**：`SavedConnection` 三个字段放在 `persistent_session` 之后；`ConnectConfig` 加 `reverse_tunnel`
  （文档注释写明「勾选且是 SSH 连接时为 Some」）；所有构造 `ConnectConfig` 的地方补 `reverse_tunnel: None`
  （`grep -rn "tmux_session: None" src` 能找全，表单的 `build()` 在 Task 2 处理，这一步先给 `None`）。

- [ ] **Step 4: 运行确认通过**

Run: `cargo test --bin ishell saved_connection` → PASS；`cargo build --bin ishell` 无新警告

- [ ] **Step 5: Commit** `feat(tunnel): config fields for an auto reverse tunnel`

---

### Task 2: 连接设置表单

**Files:**
- Modify: `src/ui/connect/mod.rs`（`ConnectForm` 字段与 `Default`）
- Modify: `src/ui/connect/form.rs`（`reset_form`、`load_saved`、`save_current`、`build`，新增两个纯函数 + 测试）
- Modify: `src/ui/connect/form_view.rs`（新增 `reverse_tunnel_section`，在 `persistent_session_section` 之后调用）

**Interfaces:**
- Consumes: Task 1 的 `ReverseTunnel`、`SavedConnection` 新字段
- Produces（`src/ui/connect/form.rs`，`pub(super)`）:
  - `fn parse_tunnel_ports(enabled: bool, remote: &str, local: &str) -> Result<Option<ReverseTunnel>, String>`
  - `fn tunnel_hint(remote: &str) -> String`
- 表单字段：`reverse_tunnel: bool`、`rt_remote_port: String`（默认空）、`rt_local_port: String`（默认 `"22"`）

- [ ] **Step 1: 写失败测试**（`form.rs` 新建 `#[cfg(test)] mod tunnel_form_tests`）

```rust
#[test]
fn ports_ignored_when_off() {
    assert_eq!(parse_tunnel_ports(false, "", "abc"), Ok(None));
}
#[test]
fn ports_parsed_when_on() {
    assert_eq!(parse_tunnel_ports(true, " 2231 ", ""), Ok(Some(ReverseTunnel { remote_port: 2231, local_port: 22 })));
    assert_eq!(parse_tunnel_ports(true, "2231", "2200"), Ok(Some(ReverseTunnel { remote_port: 2231, local_port: 2200 })));
}
#[test]
fn remote_port_range_enforced() {
    for bad in ["", "80", "1023", "65536", "x"] {
        assert!(parse_tunnel_ports(true, bad, "22").is_err(), "{bad}");
    }
    assert!(parse_tunnel_ports(true, "1024", "22").is_ok());
}
#[test]
fn local_port_validated() {
    assert!(parse_tunnel_ports(true, "2231", "0").is_err());
    assert!(parse_tunnel_ports(true, "2231", "70000").is_err());
}
#[test]
fn hint_follows_port() {
    assert!(tunnel_hint("2231").contains("ssh -p 2231 "));
    assert!(tunnel_hint("").contains("<服务器端口>"));
}
```

- [ ] **Step 2: 运行确认失败**：`cargo test --bin ishell tunnel_form_tests` → 编译失败

- [ ] **Step 3: 实现**
  - `parse_tunnel_ports`：本机端口空 → 22。错误文案：`tr("隧道的服务器端口需为 1024–65535", "Tunnel server port must be 1024–65535")`、
    `tr("隧道的本机端口非法", "Invalid tunnel local port")`。
  - `tunnel_hint`：一段文字，三句（中文）：「本机需开启 SSH 服务（macOS：系统设置 → 通用 → 共享 → 远程登录）。」
    「服务器上的程序用 `ssh -p <端口> 本机用户名@localhost` 连回本机。」「服务器多人共用时，每人请用不同的端口。」
    端口为空时用 `<服务器端口>`（英文 `<server port>`）。
  - `build()`：在构造 `ConnectConfig` 前 `let reverse_tunnel = parse_tunnel_ports(...)?;`，填进去。
  - `save_current()`：存 `reverse_tunnel`、`rt_remote_port.trim().parse().unwrap_or(0)`、`rt_local_port.trim().parse().unwrap_or(22)`。
  - `load_saved()`：远端端口为 0 时填空串；本机端口为 0 时填 `"22"`。`reset_form()` 复位三项。
  - `reverse_tunnel_section`：复选框文案 `tr("允许服务器上的 AI 访问本机（反向隧道）", "Let AI on the server reach this computer (reverse tunnel)")`；
    勾选后一行两个窄输入框（「服务器端口」`2231` 作 hint、「本机端口」），下面用 `note_row`/小号 `TEXT_DIM` 显示 `tunnel_hint`。
    样式照抄 `persistent_session_section`（`add_space(4.0)`）。

- [ ] **Step 4: 运行确认通过**：`cargo test --bin ishell tunnel_form_tests` → PASS

- [ ] **Step 5: Commit** `feat(tunnel): reverse tunnel option in the connection form`

---

### Task 3: 远端探测与文案（纯函数）

**Files:**
- Create: `src/ssh/tunnel.rs`（`src/ssh/mod.rs` 加 `mod tunnel;`）

**Interfaces:**
- Produces（`pub(super)`，供 Task 4 使用）:
  - `enum Probe { Listening { pid: Option<u32> }, Free, Unknown }`（`Debug, PartialEq`）
  - `fn probe_cmd(port: u16) -> String`
  - `fn parse_probe(out: &str, port: u16) -> Probe`
  - `fn kill_cmd(pid: u32) -> String`（远端输出含 `KILLED` 表示已结束）
  - `fn parse_pid(out: &str) -> Option<u32>`（解析 `echo $PPID` 输出）
  - 文案：`msg_listening(port: u16, local_port: u16)`、`msg_cleaning()`、`msg_waiting(port: u16, waited: Duration)`、
    `msg_denied(port: u16)`、`msg_unknown(port: u16)`、`msg_gave_up(port: u16)`，均返回 `String`

- [ ] **Step 1: 写失败测试**（`tunnel.rs` 内 `#[cfg(test)] mod tests`）

```rust
const SS_OWN: &str = "SS\nLISTEN 0      128        127.0.0.1:2231      0.0.0.0:*    users:((\"sshd-session\",pid=307878,fd=12))\n";
const SS_OTHER_USER: &str = "SS\nLISTEN 0      128        127.0.0.1:2231      0.0.0.0:*\n";

#[test] fn ss_with_pid() { assert_eq!(parse_probe(SS_OWN, 2231), Probe::Listening { pid: Some(307878) }); }
#[test] fn ss_without_pid() { assert_eq!(parse_probe(SS_OTHER_USER, 2231), Probe::Listening { pid: None }); }
#[test] fn ss_empty_is_free() { assert_eq!(parse_probe("SS\n", 2231), Probe::Free); }
#[test] fn ss_other_port_is_free() {
    assert_eq!(parse_probe("SS\nLISTEN 0 128 127.0.0.1:22310 0.0.0.0:*\n", 2231), Probe::Free);
}
#[test] fn ss_ipv6_listener() {
    assert_eq!(parse_probe("SS\nLISTEN 0 128 [::1]:2231 [::]:*\n", 2231), Probe::Listening { pid: None });
}
#[test] fn netstat_never_has_pid() {
    assert_eq!(parse_probe("NETSTAT\ntcp4 0 0 127.0.0.1.2231 *.* LISTEN\n", 2231), Probe::Listening { pid: None });
    assert_eq!(parse_probe("NETSTAT\n", 2231), Probe::Free);
}
#[test] fn no_tool_or_garbage_is_unknown() {
    assert_eq!(parse_probe("NONE\n", 2231), Probe::Unknown);
    assert_eq!(parse_probe("", 2231), Probe::Unknown);
}
#[test] fn kill_cmd_checks_comm() {
    let c = kill_cmd(42);
    assert!(c.contains("/proc/42/comm") && c.contains("sshd-session|sshd)") && c.contains("kill 42"));
}
#[test] fn pid_parse() { assert_eq!(parse_pid("307878\n"), Some(307878)); assert_eq!(parse_pid("x"), None); }
#[test] fn waiting_text_units() {
    assert!(msg_waiting(2231, Duration::from_secs(30)).contains("30 秒"));
    assert!(msg_waiting(2231, Duration::from_secs(150)).contains("2 分钟"));
}
```

- [ ] **Step 2: 运行确认失败**：`cargo test --bin ishell ssh::tunnel` → 编译失败

- [ ] **Step 3: 实现**
  - `probe_cmd`：第一行输出工具名，再输出结果：
    `if command -v ss >/dev/null 2>&1; then echo SS; ss -Hltnp 'sport = :{port}' 2>/dev/null; elif command -v netstat >/dev/null 2>&1; then echo NETSTAT; netstat -an 2>/dev/null | grep -E '[:.]{port}[[:space:]]' | grep -i listen; else echo NONE; fi`
  - `parse_probe`：按首行分支。`SS`：后续每行第 4 个空白分隔字段以 `:{port}` 结尾即为监听，`pid=(\d+)` 取第一个；
    `NETSTAT`：后续有非空行即 `Listening { pid: None }`；其余 → `Unknown`。
  - `kill_cmd`：`c=$(cat /proc/{pid}/comm 2>/dev/null); case "$c" in sshd-session|sshd) kill {pid} && echo KILLED;; esac`
  - 文案（中/英）：
    - listening：`远端监听中  127.0.0.1:{port} ← 127.0.0.1:{local}` / `Remote listening  127.0.0.1:{port} ← 127.0.0.1:{local}`
    - cleaning：`正在清理本机之前断开的旧连接…` / `Clearing this computer's previous, dropped connection…`
    - waiting：`服务器端口 {port} 被占用，等待释放…（已等 {n} 秒|分钟）` / `Server port {port} is in use; waiting for it to free up… ({n}s|{n} min)`
      （≥60 秒用分钟，向下取整）
    - denied：`服务器拒绝在 127.0.0.1:{port} 监听，可能禁止了远端转发（AllowTcpForwarding）` / `The server refused to listen on 127.0.0.1:{port}; remote forwarding may be disabled (AllowTcpForwarding)`
    - unknown：`服务器拒绝在 127.0.0.1:{port} 监听：端口被占用，或服务器禁止了远端转发` / `The server refused to listen on 127.0.0.1:{port}: the port is in use, or remote forwarding is disabled`
    - gave_up：`服务器端口 {port} 一直被占用，可能是其他程序或用户在用。可在转发窗口点重试。` / `Server port {port} stayed in use, probably by another program or user. You can retry from the forwarding window.`

- [ ] **Step 4: 运行确认通过**：`cargo test --bin ishell ssh::tunnel` → PASS

- [ ] **Step 5: Commit** `feat(tunnel): remote listener probe and messages`

---

### Task 4: worker 侧自动隧道（申请 / 认旧连接 / 重试）

**Files:**
- Modify: `src/ssh/tunnel.rs`（`TunnelOps`、`RetryTiming`、`acquire`、`SshTunnelOps`、`run_auto_tunnel`）
- Modify: `src/proto.rs`（`ForwardSpec` 两个字段；`TunnelPhase`；`WorkerEvent::TunnelState`）
- Modify: `src/ssh/forward.rs`（`run_forward`：`spec.retry_when_busy` 为真时转给 `tunnel::run_auto_tunnel`）
- Modify: `src/app/windows/forward.rs:139`、`src/app/demo_init.rs:294`、`src/app/session_events.rs:131`：
  `ForwardSpec` 补 `retry_when_busy: false, stale_pid: None`（session_events 的 readd 在 Task 6 改成正式逻辑）

**Interfaces:**
- Consumes: Task 3 全部
- Produces:
  - `ForwardSpec.retry_when_busy: bool`、`ForwardSpec.stale_pid: Option<u32>`
  - `pub enum TunnelPhase { Listening { server_pid: Option<u32> }, Waiting, Failed }`（`Clone, Debug, PartialEq`）
  - `WorkerEvent::TunnelState { id: u64, phase: TunnelPhase, message: String }`
  - `tunnel.rs`：
    ```rust
    pub(super) trait TunnelOps {
        async fn listen(&mut self, port: u16) -> bool;          // true = 服务器同意监听 127.0.0.1:port
        async fn probe(&mut self, port: u16) -> Probe;
        async fn own_pid(&mut self) -> Option<u32>;             // 本连接在服务器上的进程号（echo $PPID）
        async fn kill(&mut self, pid: u32) -> bool;             // 输出含 KILLED
    }
    pub(super) struct RetryTiming { pub first: Duration, pub every: Duration, pub give_up: Duration, pub after_kill: Duration }
    pub(super) const TIMING: RetryTiming = RetryTiming { first: 2s, every: 15s, give_up: 20min, after_kill: 1s };
    pub(super) enum Acquire { Listening, Failed(String) }
    pub(super) async fn acquire(ops: &mut impl TunnelOps, port: u16, stale_pid: Option<u32>, t: &RetryTiming,
                                report: &mut impl FnMut(TunnelPhase, String)) -> Acquire;
    pub async fn run_auto_tunnel(handle: Arc<Handle<ClientHandler>>, remote_fwds: RemoteFwdTable, spec: ForwardSpec, sink: UiSink);
    ```

`acquire` 的流程（spec 第 5 节，测试未完全决定的部分）：

```
start = now; waited_once = false; tried_kill = false; free_retry = false
loop:
  if ops.listen(port) → return Listening
  match ops.probe(port):
    Free    → if !free_retry { free_retry = true; continue }   // 端口可能刚放开，立即再试一次
              else return Failed(msg_denied)
    Unknown → return Failed(msg_unknown)
    Listening{pid}:
      if !tried_kill && pid.is_some() && pid == stale_pid && ops.own_pid() != stale_pid:
          tried_kill = true; report(Waiting, msg_cleaning)
          if ops.kill(pid) { sleep(t.after_kill); continue }
      if now - start >= t.give_up → return Failed(msg_gave_up)
      report(Waiting, msg_waiting(now - start))
      sleep(if waited_once { t.every } else { t.first }); waited_once = true
```

- [ ] **Step 1: 写失败测试**（`tunnel.rs` 测试模块；假实现 `Fake { listen: VecDeque<bool>, probe: VecDeque<Probe>, own: Option<u32>, kill_ok: bool, killed: Vec<u32> }`，
  队列取空后 `listen` 返回 false、`probe` 返回最后一个值；测试用 `FAST = RetryTiming { first: 1ms, every: 2ms, give_up: 30ms, after_kill: 1ms }`，
  `report` 收集到 `Vec<(TunnelPhase, String)>`）

```rust
#[tokio::test] async fn listens_first_try() {
    // listen=[true] → Listening，无任何 report
}
#[tokio::test] async fn kills_own_stale_connection() {
    // listen=[false,true], probe=[Listening{pid:Some(7)}], own=Some(9), stale=Some(7)
    // → Listening；killed == [7]；report 里有一条 Waiting + msg_cleaning()
}
#[tokio::test] async fn never_kills_someone_else() {
    // listen=[false,false,true], probe=[Listening{pid:Some(8)}], stale=Some(7) → Listening；killed 为空
}
#[tokio::test] async fn never_kills_without_pid() {
    // probe=[Listening{pid:None}], stale=Some(7) → 最终 Failed(msg_gave_up(2231))；killed 为空
}
#[tokio::test] async fn never_kills_current_connection() {
    // probe=[Listening{pid:Some(7)}], own=Some(7), stale=Some(7) → killed 为空
}
#[tokio::test] async fn kill_refused_falls_back_to_waiting() {
    // listen=[false,false,true], probe=[Listening{pid:Some(7)}], kill_ok=false, stale=Some(7) → Listening；kill 只尝试一次
}
#[tokio::test] async fn gives_up_after_limit() {
    // probe 一直 Listening{pid:None} → Failed(msg_gave_up(2231))，耗时 ≥ FAST.give_up
}
#[tokio::test] async fn free_retries_once_then_denied() {
    // listen 全 false，probe=[Free] → Failed(msg_denied(2231))，listen 被调用 2 次
}
#[tokio::test] async fn free_then_success() {
    // listen=[false,true], probe=[Free] → Listening
}
#[tokio::test] async fn unknown_fails_fast() {
    // probe=[Unknown] → Failed(msg_unknown(2231))
}
```

- [ ] **Step 2: 运行确认失败**：`cargo test --bin ishell ssh::tunnel` → 编译失败

- [ ] **Step 3: 实现 `acquire`**（按上面的流程）及 proto 改动、各处 `ForwardSpec` 补字段。

- [ ] **Step 4: 运行确认通过**：`cargo test --bin ishell ssh::tunnel` → PASS

- [ ] **Step 5: 实现 `SshTunnelOps` 与 `run_auto_tunnel`**
  - `SshTunnelOps { handle: Arc<Handle<ClientHandler>> }`：`listen` = `handle.tcpip_forward("127.0.0.1", port).await.is_ok()`；
    `probe`/`own_pid`/`kill` 用 `auth::exec_capture` 执行 `probe_cmd` / `echo $PPID` / `kill_cmd`，exec 失败分别给
    `Probe::Unknown` / `None` / `false`。
  - `run_auto_tunnel`：`spec.bind_port` 是服务器端口，`spec.kind` 是 `Remote { local_host, local_port }`。`acquire` 期间每次
    `report` 发 `WorkerEvent::TunnelState { id, phase, message }`；`Failed(m)` → 发 `Failed` 后返回；`Listening` → 往 `remote_fwds`
    登记 `(("127.0.0.1", port), (local_host, local_port))`、挂上与 `run_remote_forward` 相同的 `Guard`（可把 Guard 提成
    `forward.rs` 里的 `pub(super) struct RemoteFwdGuard` 共用），再 `own_pid()`，发
    `TunnelState { phase: Listening { server_pid }, message: msg_listening(port, local_port) }`，然后 `pending` 挂起。
  - `forward::run_forward`：`ForwardKind::Remote` 且 `spec.retry_when_busy` → `tunnel::run_auto_tunnel(...)`。

- [ ] **Step 6: 全量测试**：`cargo test` → 全部 PASS；`cargo build --release --bin ishell` 无新警告

- [ ] **Step 7: Commit** `feat(tunnel): worker acquires the auto tunnel, clears its own stale connection, retries`

---

### Task 5: 持有者协调（纯逻辑）

**Files:**
- Create: `src/app/tunnel.rs`（`src/app/mod.rs` 加 `mod tunnel;`）

**Interfaces:**
- Consumes: Task 1 `ConnectConfig.reverse_tunnel`
- Produces（`pub(super)`）:
  - `#[derive(Clone, Debug, PartialEq, Eq, Hash)] struct TunnelKey { host: String, port: u16, remote_port: u16 }`
  - `fn tunnel_key(cfg: &ConnectConfig) -> Option<TunnelKey>`：本机会话或 `reverse_tunnel` 为 `None` → `None`；host 去空白转小写
  - `struct Member { uid: u64, connected: bool, alive: bool }`
  - `fn pick_holder(current: Option<u64>, members: &[Member]) -> Option<u64>`
  - `#[derive(Default)] struct TunnelSlot { holder: Option<u64>, last_pid: Option<u32>, dismissed: bool }`

`pick_holder` 规则：`current` 仍在 `members` 里且 `alive` → 保持；否则按 `members` 顺序取第一个 `connected && alive`；
再否则取第一个 `alive`；都没有 → `None`。

- [ ] **Step 1: 写失败测试**

```rust
fn m(uid: u64, connected: bool, alive: bool) -> Member { Member { uid, connected, alive } }

#[test] fn key_none_without_tunnel_or_local() { /* ConnectConfig::local() 和 reverse_tunnel=None 都给 None */ }
#[test] fn key_normalizes_host() { /* " VPS.Example " 与 "vps.example" 键相等；remote_port 不同键不同 */ }
#[test] fn first_connected_wins() { assert_eq!(pick_holder(None, &[m(1,false,true), m(2,true,true)]), Some(2)); }
#[test] fn simultaneous_unconnected_pick_one() { assert_eq!(pick_holder(None, &[m(1,false,true), m(2,false,true)]), Some(1)); }
#[test] fn keeps_reconnecting_holder() { assert_eq!(pick_holder(Some(1), &[m(1,false,true), m(2,true,true)]), Some(1)); }
#[test] fn hands_over_when_holder_closed() { assert_eq!(pick_holder(Some(1), &[m(2,true,true)]), Some(2)); }
#[test] fn hands_over_when_holder_stopped() { assert_eq!(pick_holder(Some(1), &[m(1,false,false), m(2,true,true)]), Some(2)); }
#[test] fn nobody_alive() { assert_eq!(pick_holder(Some(1), &[m(1,false,false)]), None); }
```

- [ ] **Step 2: 运行确认失败**：`cargo test --bin ishell app::tunnel` → 编译失败
- [ ] **Step 3: 实现** 上述类型与函数
- [ ] **Step 4: 运行确认通过**：`cargo test --bin ishell app::tunnel` → PASS
- [ ] **Step 5: Commit** `feat(tunnel): pick one holder per server tunnel`

---

### Task 6: App 接线（条目、协调、重连、删除、事件）

**Files:**
- Modify: `src/app/types.rs`（`ForwardEntry` 新字段，`AutoRole`）
- Modify: `src/app/session.rs`（`Session.stopped`；`spawn_session` 初值；`reconnect_session` 清 `stopped`）
- Modify: `src/app/session_events.rs`（`Connected` 清 `stopped` 并用 `readd_specs`；`apply_disconnected` 置 `stopped`；
  处理 `WorkerEvent::TunnelState`）
- Modify: `src/app/tunnel.rs`（`impl App`：`reconcile_tunnels`、`dismiss_tunnel`、`retry_tunnel`；`readd_specs`、`auto_spec`）
- Modify: `src/app/mod.rs`（`App.tunnels: HashMap<TunnelKey, TunnelSlot>` 及初始化）
- Modify: `src/app/frame.rs`（`pump_background` 末尾调用 `self.reconcile_tunnels()`）
- Modify: `src/app/windows/forward.rs`（删除自动条目时改走 `dismiss_tunnel`）、`src/app/demo_init.rs:282`（新字段默认值）

**Interfaces:**
- Consumes: Task 4 `ForwardSpec` 新字段、`TunnelPhase`、`WorkerEvent::TunnelState`；Task 5 全部
- Produces:
  - `pub(super) enum AutoRole { Holder, Standby }`；`ForwardEntry.auto: Option<AutoRole>`、`.waiting: bool`、`.server_pid: Option<u32>`
  - `Session.stopped: bool`：断线且不会再自动重连时为真
  - `pub(super) fn readd_specs(forwards: &[ForwardEntry]) -> Vec<ForwardSpec>`：跳过 `Standby`；自动 `Holder` 条目
    `retry_when_busy = true`、`stale_pid = entry.server_pid`；手动条目 `false`/`None`
  - `pub(super) fn auto_spec(id: u64, t: ReverseTunnel, stale_pid: Option<u32>) -> ForwardSpec`
    （`bind_host "127.0.0.1"`、`bind_port t.remote_port`、`Remote { local_host: "127.0.0.1", local_port: t.local_port }`、`retry_when_busy: true`）
  - `impl App { fn reconcile_tunnels(&mut self); fn dismiss_tunnel(&mut self, idx: usize); fn retry_tunnel(&mut self, idx: usize) }`

`reconcile_tunnels` 每次调用（只在变化时发命令）：
1. 按 `tunnel_key` 把会话分组；没有会话的键从 `self.tunnels` 删掉（`dismissed` 随之忘掉）。
2. 键已 `dismissed`：跳过（不建条目）。
3. 组里每个会话若还没有自动条目，追加一条（`id = next_forward++`，`auto: Some(Standby)`，标签同手动远端转发格式
   `127.0.0.1:{remote} ← 127.0.0.1:{local}`）。
4. `new = pick_holder(slot.holder, members)`，`alive = !s.stopped`。若 `new != slot.holder`：旧持有者（若还在）条目改
   `Standby`；新持有者条目改 `Holder`，**若已连上**发 `AddForward(auto_spec(id, t, slot.last_pid))` 并把状态置
   `启动中 …`；未连上则等它 `Connected` 时由 `readd_specs` 发。
5. 待命条目状态写 `由标签「{持有者 title}」提供` / `Provided by tab "{title}"`（无持有者：`等待连接 …` / `Waiting for a connection …`），
   `ok = true`、`waiting = false`。
6. 持有者条目 `server_pid` 为 `Some` 时同步到 `slot.last_pid`。

`dismiss_tunnel(idx)`：该会话的键 `dismissed = true`、`holder = None`；同键所有会话：持有者条目发 `RemoveForward(id)`，
所有自动条目移除。

`retry_tunnel(idx)`：该会话的自动条目是 `Holder` 时发 `AddForward(auto_spec(id, t, entry.server_pid.or(slot.last_pid)))`，
状态 `启动中 …`、`ok = true`。

`TunnelState` 处理（`session_events.rs`）：`Listening { server_pid }` → `ok = true, waiting = false, server_pid = server_pid`；
`Waiting` → `ok = true, waiting = true`；`Failed` → `ok = false, waiting = false`，并
`pending.warn.push(format!("{}{message}", tr("反向隧道未建立：", "Reverse tunnel not set up: ")))`。三种都把 `status = message`。

- [ ] **Step 1: 写失败测试**（`src/app/tunnel.rs` 测试模块；`ForwardEntry` 构造用一个测试辅助 `entry(id, auto, server_pid)`）

```rust
#[test] fn readd_skips_standby_and_carries_stale_pid() {
    // [手动 Local id1, 自动 Holder id2 server_pid Some(7), 自动 Standby id3]
    // → 两条：id1 (retry false, stale None)，id2 (retry true, stale Some(7))
}
#[test] fn auto_spec_shape() {
    let s = auto_spec(5, ReverseTunnel { remote_port: 2231, local_port: 22 }, Some(9));
    assert_eq!((s.id, s.bind_host.as_str(), s.bind_port, s.retry_when_busy, s.stale_pid), (5, "127.0.0.1", 2231, true, Some(9)));
    assert!(matches!(s.kind, ForwardKind::Remote { ref local_host, local_port: 22 } if local_host == "127.0.0.1"));
}
```

- [ ] **Step 2: 运行确认失败**：`cargo test --bin ishell app::tunnel` → 编译失败

- [ ] **Step 3: 实现** 字段、`readd_specs`、`auto_spec`；`session_events.rs` 的 `readd` 改用 `readd_specs(&self.forwards)`；
  `stopped` 在 `apply_disconnected` 里置为「`should_auto_reconnect` 为假」，`reconnect_session` 和 `Connected` 里清零。

- [ ] **Step 4: 运行确认通过**：`cargo test --bin ishell app::tunnel` → PASS

- [ ] **Step 5: 实现** `reconcile_tunnels` / `dismiss_tunnel` / `retry_tunnel`、`App.tunnels`、`pump_background` 调用点、
  `TunnelState` 处理、转发窗口删除分支（被删条目 `auto.is_some()` → `self.dismiss_tunnel(idx)`，否则保持原逻辑）。

- [ ] **Step 6: 全量测试与构建**：`cargo test` → 全部 PASS；`cargo build --release --bin ishell` 无新警告

- [ ] **Step 7: Commit** `feat(tunnel): coordinate the auto tunnel across tabs, rebuild on reconnect`

---

### Task 7: 转发窗口与标签栏显示

**Files:**
- Modify: `src/app/windows/forward.rs`（列表渲染）
- Modify: `src/app/layout_tabs.rs:58-80`（「转发」按钮颜色）
- Modify: `src/app/tunnel.rs`（纯函数 + 测试）

**Interfaces:**
- Consumes: Task 6 `ForwardEntry` 新字段、`App::retry_tunnel`
- Produces: `pub(super) enum Dot { Ok, Waiting, Failed, Standby }`；`pub(super) fn entry_dot(e: &ForwardEntry) -> Dot`；
  `pub(super) fn forwards_need_attention(fs: &[ForwardEntry]) -> bool`（有 `!ok` 或 `waiting` 的条目）

- [ ] **Step 1: 写失败测试**

```rust
#[test] fn dot_states() {
    // Standby → Dot::Standby（不论 ok）；waiting → Waiting；!ok → Failed；其余 Ok
}
#[test] fn attention_when_waiting_or_failed() {
    // 全 ok → false；任一 waiting 或 !ok → true；Standby 条目不算
}
```

- [ ] **Step 2: 运行确认失败**：`cargo test --bin ishell app::tunnel` → 编译失败
- [ ] **Step 3: 实现** 两个纯函数；渲染：
  - 圆点颜色：`Ok` → `Palette::OK`，`Waiting` → `Palette::WARN`，`Failed` → `Palette::DANGER`，`Standby` → `Palette::TEXT_DIM`。
  - 自动条目在标签前加小号强调色「自动」/`auto`。
  - 自动条目不显示编辑按钮；保留删除（行内二次确认不变）；`Holder` 且 `Failed` 时多一个重试按钮
    （`icon::ARROW_CLOCKWISE`，悬停 `tr("重试", "Retry")`，点击 → `self.retry_tunnel(idx)`）。
  - 状态行颜色：`Failed` → `DANGER`，`Waiting` → `WARN`，其余 `TEXT_DIM`。
  - 标签栏「转发」按钮：`forwards_need_attention` 为真时 `RichText` 用 `Palette::WARN`。
- [ ] **Step 4: 运行确认通过**：`cargo test --bin ishell app::tunnel` → PASS；`cargo build --release --bin ishell`
- [ ] **Step 5: Commit** `feat(tunnel): show auto/standby/waiting state in the forwarding window`

---

### Task 8: README、全量验证、整理分支

**Files:**
- Modify: `README.md:84`、`README.zh-CN.md:84`

- [ ] **Step 1: README**：「端口转发」条目改为「本地转发 + 远端转发（-R）+ 动态 SOCKS5 代理」/
  「local forward + remote forward (-R) + dynamic SOCKS5 proxy」，下面加一段子条目介绍新连接设置：作用（服务器上的
  AI 经隧道访问本机）、怎么填（服务器端口 1024–65535、本机端口默认 22）、服务器上用 `ssh -p <端口> 本机用户名@localhost`
  连回、多人共用服务器要错开端口、多个标签只由一个持有并自动接手。
- [ ] **Step 2: 全量验证**：`cargo test` → 全部 PASS（基线 722 + 50，新增若干）；`cargo build --release --bin ishell` 无新警告。
- [ ] **Step 3: Commit** `docs: README covers remote forwarding and the auto reverse tunnel`
- [ ] **Step 4: 把 README 说明提交挪回顶部**：找到 `docs: note that this is an unofficial modified build of wqkx/ishell`
  的提交号 `R`，`git branch backup-before-reorder`，然后
  `git rebase --onto R~1 R` 再 `git cherry-pick R`；确认 `git log --oneline -1` 是该说明提交、`git diff backup-before-reorder`
  为空，再删备份分支。
- [ ] **Step 5: 交给用户真机验收**（spec「测试」一节 1–7 及 3b），在 VPS 上配合检查 `ss -ltnp | grep <端口>`。
