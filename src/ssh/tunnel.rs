//! 自动反向隧道（连接设置里勾选的那条 `-R`）：申请监听、被拒时查清是谁占着端口、
//! 认出自己之前断开的旧连接并清掉、否则按节奏重试。
//! 见 docs/superpowers/specs/2026-12-07-auto-reverse-tunnel-design.md 第 5 节。

use std::sync::Arc;
use std::time::Duration;

use russh::client::Handle;

use super::auth::{exec_capture, RemoteFwdTable};
use super::forward::RemoteFwdGuard;
use super::{ClientHandler, UiSink};
use crate::i18n::{current, Lang};
use crate::proto::{ForwardKind, ForwardSpec, ServerProc, TunnelPhase, WorkerEvent};

/// 服务器上这个端口的监听情况。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Probe {
    /// 有人在监听；`pid` 只有在监听者属于本账号且有 `ss -p` 时才拿得到。
    Listening { pid: Option<u32> },
    /// 没人监听
    Free,
    /// 查不出来（`ss`/`netstat` 都没有，或输出不认识）
    Unknown,
}

/// 查端口监听者的远程命令。包在 `sh -c` 里（登录 shell 可能是 fish/csh），里面不用单引号。
/// 输出一行标记 `ISHELL_PROBE=SS|NETSTAT|NONE|FAIL`，其后是结果；登录时打印的杂讯在标记之前，解析时跳过。
/// 不用 `ss -H`（老版本没有），表头由解析跳过。
pub(super) fn probe_cmd(port: u16) -> String {
    format!(
        "sh -c 'if command -v ss >/dev/null 2>&1; then \
         if o=$(ss -ltnp sport = :{port} 2>/dev/null); then echo ISHELL_PROBE=SS; echo \"$o\"; \
         else echo ISHELL_PROBE=FAIL; fi; \
         elif command -v netstat >/dev/null 2>&1; then echo ISHELL_PROBE=NETSTAT; \
         netstat -an 2>/dev/null | grep -E \"[:.]{port}[[:space:]]\" | grep -i listen; \
         else echo ISHELL_PROBE=NONE; fi'"
    )
}

/// 解读 [`probe_cmd`] 的输出：从最后一个标记行往后读。
pub(super) fn parse_probe(out: &str, port: u16) -> Probe {
    let lines: Vec<&str> = out.lines().collect();
    let Some(at) = lines.iter().rposition(|l| l.trim().starts_with("ISHELL_PROBE=")) else {
        return Probe::Unknown;
    };
    let rest = &lines[at + 1..];
    match lines[at].trim().trim_start_matches("ISHELL_PROBE=") {
        "SS" => {
            let suffix = format!(":{port}");
            for line in rest {
                let local = line.split_whitespace().nth(3).unwrap_or("");
                if local.ends_with(&suffix) {
                    let pid = line
                        .split("pid=")
                        .nth(1)
                        .and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next())
                        .and_then(|d| d.parse().ok());
                    return Probe::Listening { pid };
                }
            }
            Probe::Free
        }
        "NETSTAT" => {
            if rest.iter().any(|l| !l.trim().is_empty()) {
                Probe::Listening { pid: None }
            } else {
                Probe::Free
            }
        }
        _ => Probe::Unknown,
    }
}

/// 结束旧连接进程的远程命令；成功时输出 `ISHELL_KILLED`。
///
/// sshd 的连接进程不可转储，普通用户的 `ss -p` 看不到它占着哪个端口，所以在服务器上逐条核对，
/// 任何一条不满足就什么也不做：
/// 1. 端口的监听 socket 属于本用户（`/proc/net/tcp{,6}` 的 uid 列；别的用户占着一律不动）；
/// 2. 进程启动时间和记下的一致（进程号被回收再分配就对不上）；
/// 3. 进程名是 sshd 的连接进程。
pub(super) fn kill_cmd(target: ServerProc, port: u16) -> String {
    let ServerProc { pid, start } = target;
    format!(
        "sh -c 'u=$(id -u); \
         grep -qE \":{port:04X} [0-9A-F]+:[0-9A-F]+ 0A [0-9A-F]+:[0-9A-F]+ [0-9A-F]+:[0-9A-F]+ [0-9A-F]+ +$u \" \
         /proc/net/tcp /proc/net/tcp6 2>/dev/null || exit 0; \
         s=$(sed \"s/.*) //\" /proc/{pid}/stat 2>/dev/null | cut -d\" \" -f20); \
         [ \"$s\" = \"{start}\" ] || exit 0; \
         c=$(cat /proc/{pid}/comm 2>/dev/null); \
         case \"$c\" in sshd-session|sshd) kill {pid} && echo ISHELL_KILLED;; esac'"
    )
}

/// 查本连接在服务器上的进程：从这个 sh 往上找到第一个 sshd 连接进程（中间隔着几层登录 shell
/// 都行，fish 也行），输出 `ISHELL_PPID=<pid> <启动时间>`；没有 /proc（非 Linux）时启动时间为空。
pub(super) const OWN_PROC_CMD: &str = "sh -c 'p=$$; while [ \"$p\" -gt 1 ] 2>/dev/null; do \
     c=$(ps -o comm= -p \"$p\" 2>/dev/null); \
     case \"$c\" in sshd-session|sshd|*/sshd|*/sshd-session) \
     s=$(sed \"s/.*) //\" /proc/$p/stat 2>/dev/null | cut -d\" \" -f20); \
     echo ISHELL_PPID=$p $s; exit 0;; esac; \
     p=$(ps -o ppid= -p \"$p\" 2>/dev/null | tr -d \" \"); \
     done'";

/// 解读 [`OWN_PROC_CMD`] 的输出（跳过登录杂讯，只认标记行）。没有启动时间就认不准，返回 None。
pub(super) fn parse_proc(out: &str) -> Option<ServerProc> {
    let line = out.lines().rev().find_map(|l| l.trim().strip_prefix("ISHELL_PPID="))?;
    let mut it = line.split_whitespace();
    let pid = it.next()?.parse().ok()?;
    let start = it.next()?.parse().ok()?;
    Some(ServerProc { pid, start })
}

pub(super) fn msg_listening(port: u16, local_port: u16) -> String {
    match current() {
        Lang::Zh => format!("远端监听中  127.0.0.1:{port} ← 127.0.0.1:{local_port}"),
        Lang::En => format!("Remote listening  127.0.0.1:{port} ← 127.0.0.1:{local_port}"),
    }
}

pub(super) fn msg_cleaning() -> String {
    crate::i18n::tr(
        "正在清理本机之前断开的旧连接…",
        "Clearing this computer's previous, dropped connection…",
    )
    .to_string()
}

pub(super) fn msg_waiting(port: u16, waited: Duration) -> String {
    let secs = waited.as_secs();
    match (current(), secs >= 60) {
        (Lang::Zh, false) => format!("服务器端口 {port} 被占用，等待释放…（已等 {secs} 秒）"),
        (Lang::Zh, true) => format!("服务器端口 {port} 被占用，等待释放…（已等 {} 分钟）", secs / 60),
        (Lang::En, false) => format!("Server port {port} is in use; waiting for it to free up… ({secs}s)"),
        (Lang::En, true) => format!(
            "Server port {port} is in use; waiting for it to free up… ({} min)",
            secs / 60
        ),
    }
}

pub(super) fn msg_denied(port: u16) -> String {
    match current() {
        Lang::Zh => format!("服务器拒绝在 127.0.0.1:{port} 监听，可能禁止了远端转发（AllowTcpForwarding）"),
        Lang::En => format!(
            "The server refused to listen on 127.0.0.1:{port}; remote forwarding may be disabled (AllowTcpForwarding)"
        ),
    }
}

pub(super) fn msg_unknown(port: u16) -> String {
    match current() {
        Lang::Zh => format!("服务器拒绝在 127.0.0.1:{port} 监听：端口被占用，或服务器禁止了远端转发"),
        Lang::En => format!(
            "The server refused to listen on 127.0.0.1:{port}: the port is in use, or remote forwarding is disabled"
        ),
    }
}

pub(super) fn msg_gave_up(port: u16) -> String {
    match current() {
        Lang::Zh => format!("服务器端口 {port} 一直被占用，可能是其他程序或用户在用。可在转发窗口点重试。"),
        Lang::En => format!(
            "Server port {port} stayed in use, probably by another program or user. You can retry from the forwarding window."
        ),
    }
}

/// 申请监听的结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Listen {
    Granted,
    /// 服务器明确拒绝（`RequestDenied`）
    Denied,
    /// 连接已经没了（断线中）：不是服务器的问题，安静结束，重连后由重建接着来
    Gone,
}

/// 自动隧道要对服务器做的四件事；生产用 [`SshTunnelOps`]，测试用假实现。
pub(super) trait TunnelOps {
    /// 申请在服务器 127.0.0.1:port 监听。
    async fn listen(&mut self, port: u16) -> Listen;
    async fn probe(&mut self, port: u16) -> Probe;
    /// 本连接在服务器上的进程（[`OWN_PROC_CMD`]）。
    async fn own_proc(&mut self) -> Option<ServerProc>;
    /// 结束旧连接进程（服务器端按 [`kill_cmd`] 逐条核对后才动手）；true = 已结束。
    async fn kill(&mut self, target: ServerProc, port: u16) -> bool;
}

/// 端口被占用时的重试节奏。
pub(super) struct RetryTiming {
    /// 第一次等待（照顾「持有者刚关、端口还没放」的接手）
    pub first: Duration,
    /// 之后每次等待
    pub every: Duration,
    /// 总时长，超过即放弃
    pub give_up: Duration,
    /// 结束旧连接后多久再申请
    pub after_kill: Duration,
}

pub(super) const TIMING: RetryTiming = RetryTiming {
    first: Duration::from_secs(2),
    every: Duration::from_secs(15),
    give_up: Duration::from_secs(20 * 60),
    after_kill: Duration::from_secs(1),
};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Acquire {
    Listening,
    Failed(String),
    /// 连接断了，什么也不报
    Gone,
}

/// 申请监听，直到成功或最终失败。过程中的「等待中」经 `report` 报出。
///
/// 被拒后查是谁占着端口：可能是 `stale`（本隧道之前那条已断的连接）且不是当前连接，就请服务器
/// 核对后结束它再试（看得到占用者时必须正是它；普通用户通常看不到，交给 [`kill_cmd`] 核对），
/// 只试一次；别人占着就等，第一次 `t.first`、之后每 `t.every`，总共 `t.give_up`。没人占着时可能是
/// 刚放开，立刻再申请一次；仍被拒才判定服务器禁止了转发。
pub(super) async fn acquire(
    ops: &mut impl TunnelOps,
    port: u16,
    stale: Option<ServerProc>,
    t: &RetryTiming,
    report: &mut impl FnMut(TunnelPhase, String),
) -> Acquire {
    let start = tokio::time::Instant::now();
    let mut waited_once = false;
    let mut tried_kill = false;
    let mut free_retry = false;
    loop {
        match ops.listen(port).await {
            Listen::Granted => return Acquire::Listening,
            Listen::Gone => return Acquire::Gone,
            Listen::Denied => {}
        }
        match ops.probe(port).await {
            Probe::Free if !free_retry => free_retry = true,
            Probe::Free => return Acquire::Failed(msg_denied(port)),
            Probe::Unknown => return Acquire::Failed(msg_unknown(port)),
            Probe::Listening { pid } => {
                // 认准了才动：有记下的旧连接；看得到占用者时它必须正是旧连接；查得到当前连接且不是它
                let target = stale.filter(|s| pid.is_none_or(|p| p == s.pid));
                let not_me = |own: ServerProc| target.is_some_and(|t| t.pid != own.pid);
                if !tried_kill && target.is_some() && ops.own_proc().await.is_some_and(not_me) {
                    tried_kill = true;
                    report(TunnelPhase::Waiting, msg_cleaning());
                    if ops.kill(target.unwrap(), port).await {
                        tokio::time::sleep(t.after_kill).await;
                        continue;
                    }
                }
                let waited = start.elapsed();
                if waited >= t.give_up {
                    return Acquire::Failed(msg_gave_up(port));
                }
                report(TunnelPhase::Waiting, msg_waiting(port, waited));
                tokio::time::sleep(if waited_once { t.every } else { t.first }).await;
                waited_once = true;
            }
        }
    }
}

/// 生产实现：申请监听走 `tcpip-forward`，其余走 exec 通道。
pub(super) struct SshTunnelOps {
    pub(super) handle: Arc<Handle<ClientHandler>>,
}

impl TunnelOps for SshTunnelOps {
    async fn listen(&mut self, port: u16) -> Listen {
        match self.handle.tcpip_forward("127.0.0.1", port as u32).await {
            Ok(_) => Listen::Granted,
            Err(russh::Error::RequestDenied) => Listen::Denied,
            Err(_) => Listen::Gone,
        }
    }
    async fn probe(&mut self, port: u16) -> Probe {
        match exec_capture(&self.handle, &probe_cmd(port)).await {
            Ok(out) => parse_probe(&out, port),
            Err(_) => Probe::Unknown,
        }
    }
    async fn own_proc(&mut self) -> Option<ServerProc> {
        exec_capture(&self.handle, OWN_PROC_CMD).await.ok().and_then(|o| parse_proc(&o))
    }
    async fn kill(&mut self, target: ServerProc, port: u16) -> bool {
        exec_capture(&self.handle, &kill_cmd(target, port))
            .await
            .is_ok_and(|o| o.contains("ISHELL_KILLED"))
    }
}

/// 自动反向隧道任务：申请到监听后登记转发表、报告本连接进程号，然后挂起直到被 abort。
pub async fn run_auto_tunnel(
    handle: Arc<Handle<ClientHandler>>,
    remote_fwds: RemoteFwdTable,
    spec: ForwardSpec,
    sink: UiSink,
) {
    let ForwardKind::Remote { local_host, local_port } = spec.kind.clone() else {
        return;
    };
    let port = spec.bind_port;
    let id = spec.id;
    let mut ops = SshTunnelOps { handle: handle.clone() };
    let mut report = |phase, message| sink.send(WorkerEvent::TunnelState { id, phase, message });
    match acquire(&mut ops, port, spec.stale, &TIMING, &mut report).await {
        Acquire::Listening => {}
        Acquire::Gone => return,
        // 探测途中连接断了，探测会落成「查不出来」：那不是服务器的问题，别弹「服务器拒绝」
        Acquire::Failed(_) if handle.is_closed() => return,
        Acquire::Failed(message) => {
            report(TunnelPhase::Failed, message);
            return;
        }
    }
    let key = ("127.0.0.1".to_string(), port as u32);
    remote_fwds
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.clone(), (local_host, local_port));
    let _guard = RemoteFwdGuard { handle, remote_fwds, key };
    let server_proc = ops.own_proc().await;
    report(TunnelPhase::Listening { server_proc }, msg_listening(port, local_port));
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    const SS_OWN: &str = "ISHELL_PROBE=SS\nState  Recv-Q Send-Q Local Address:Port Peer Address:PortProcess\nLISTEN 0      128        127.0.0.1:2231      0.0.0.0:*    users:((\"sshd-session\",pid=307878,fd=12))\n";
    const SS_OTHER_USER: &str = "ISHELL_PROBE=SS\nLISTEN 0      128        127.0.0.1:2231      0.0.0.0:*\n";

    #[test]
    fn ss_with_pid() {
        assert_eq!(parse_probe(SS_OWN, 2231), Probe::Listening { pid: Some(307878) });
    }

    #[test]
    fn ss_without_pid() {
        assert_eq!(parse_probe(SS_OTHER_USER, 2231), Probe::Listening { pid: None });
    }

    #[test]
    fn ss_header_only_is_free() {
        assert_eq!(
            parse_probe("ISHELL_PROBE=SS\nState  Recv-Q Send-Q Local Address:Port Peer Address:PortProcess\n", 2231),
            Probe::Free
        );
    }

    #[test]
    fn ss_other_port_is_free() {
        assert_eq!(parse_probe("ISHELL_PROBE=SS\nLISTEN 0 128 127.0.0.1:22310 0.0.0.0:*\n", 2231), Probe::Free);
    }

    #[test]
    fn ss_ipv6_listener() {
        assert_eq!(
            parse_probe("ISHELL_PROBE=SS\nLISTEN 0 128 [::1]:2231 [::]:*\n", 2231),
            Probe::Listening { pid: None }
        );
    }

    #[test]
    fn ss_several_processes_takes_first_pid() {
        let out = "ISHELL_PROBE=SS\nLISTEN 0 128 127.0.0.1:2231 0.0.0.0:* users:((\"sshd-session\",pid=5,fd=3),(\"x\",pid=6,fd=4))\n";
        assert_eq!(parse_probe(out, 2231), Probe::Listening { pid: Some(5) });
    }

    #[test]
    fn login_noise_before_marker_is_ignored() {
        let out = format!("Welcome to the server!\nLISTEN 0 128 127.0.0.1:9 x\n{SS_OWN}");
        assert_eq!(parse_probe(&out, 2231), Probe::Listening { pid: Some(307878) });
    }

    #[test]
    fn ss_failure_is_unknown() {
        assert_eq!(parse_probe("ISHELL_PROBE=FAIL\n", 2231), Probe::Unknown);
    }

    #[test]
    fn netstat_never_has_pid() {
        assert_eq!(
            parse_probe("ISHELL_PROBE=NETSTAT\ntcp4 0 0 127.0.0.1.2231 *.* LISTEN\n", 2231),
            Probe::Listening { pid: None }
        );
        assert_eq!(parse_probe("ISHELL_PROBE=NETSTAT\n", 2231), Probe::Free);
    }

    #[test]
    fn no_tool_or_garbage_is_unknown() {
        assert_eq!(parse_probe("ISHELL_PROBE=NONE\n", 2231), Probe::Unknown);
        assert_eq!(parse_probe("", 2231), Probe::Unknown);
        assert_eq!(parse_probe("SS\nLISTEN 0 128 127.0.0.1:2231 0.0.0.0:*\n", 2231), Probe::Unknown);
    }

    /// 远程命令都包在 `sh -c '…'` 里（登录 shell 可能是 fish/csh），里面不能再出现单引号。
    fn wrapped_in_sh(c: &str) -> bool {
        c.starts_with("sh -c '") && c.ends_with('\'') && c.matches('\'').count() == 2
    }

    #[test]
    fn commands_run_under_sh() {
        assert!(wrapped_in_sh(&probe_cmd(2231)), "{}", probe_cmd(2231));
        assert!(wrapped_in_sh(&kill_cmd(SP, 2231)), "{}", kill_cmd(SP, 2231));
        assert!(wrapped_in_sh(OWN_PROC_CMD), "{OWN_PROC_CMD}");
    }

    #[test]
    fn probe_cmd_filters_port() {
        let c = probe_cmd(2231);
        assert!(c.contains("sport = :2231") && c.contains("[:.]2231[[:space:]]"));
        assert!(!c.contains(" -H"), "older ss lacks -H; the parser skips the header");
    }

    const SP: ServerProc = ServerProc { pid: 42, start: 99 };

    #[test]
    fn kill_cmd_checks_identity() {
        // 普通用户看不到 sshd 连接进程占着哪个端口（进程不可转储），所以在服务器上核对：
        // 端口的监听 socket 属于本用户、进程启动时间对得上、进程名是 sshd 连接进程
        let c = kill_cmd(SP, 2231);
        assert!(c.contains("/proc/net/tcp") && c.contains("/proc/net/tcp6") && c.contains(":08B7 "), "{c}");
        assert!(c.contains("$(id -u)") && c.contains(" 0A "), "{c}");
        assert!(c.contains("/proc/42/stat") && c.contains("= \"99\""), "{c}");
        assert!(c.contains("/proc/42/comm") && c.contains("sshd-session|sshd)") && c.contains("kill 42"), "{c}");
        assert!(c.contains("ISHELL_KILLED"));
    }

    #[test]
    fn own_proc_walks_up_to_sshd() {
        assert!(OWN_PROC_CMD.contains("sshd-session") && OWN_PROC_CMD.contains("ISHELL_PPID="));
        assert!(OWN_PROC_CMD.contains("/stat"), "reports the start time too");
    }

    #[test]
    fn proc_parse() {
        let p = |pid, start| Some(ServerProc { pid, start });
        assert_eq!(parse_proc("ISHELL_PPID=307878 129964758\n"), p(307878, 129964758));
        assert_eq!(parse_proc("motd line\nISHELL_PPID=12 34\n"), p(12, 34));
        // 没有启动时间（不是 Linux）就认不准：不记
        assert_eq!(parse_proc("ISHELL_PPID=12 \n"), None);
        assert_eq!(parse_proc("ISHELL_PPID=12 x\n"), None);
        assert_eq!(parse_proc("307878 1\n"), None);
        assert_eq!(parse_proc("ISHELL_PPID=x 1\n"), None);
    }

    #[test]
    fn waiting_text_units() {
        assert!(msg_waiting(2231, Duration::from_secs(30)).contains("30 秒"));
        assert!(msg_waiting(2231, Duration::from_secs(150)).contains("2 分钟"));
    }

    mod acquire_loop {
        use super::super::*;
        use crate::proto::TunnelPhase;
        use std::collections::VecDeque;
        use std::time::Duration;

        /// 假服务器：`listen` 队列取空后一直拒绝；`probe` 队列保留最后一个值反复返回。
        #[derive(Default)]
        struct Fake {
            listen: VecDeque<Listen>,
            probe: VecDeque<Probe>,
            own: Option<ServerProc>,
            kill_ok: bool,
            killed: Vec<ServerProc>,
            listen_calls: usize,
        }

        impl TunnelOps for Fake {
            async fn listen(&mut self, _port: u16) -> Listen {
                self.listen_calls += 1;
                self.listen.pop_front().unwrap_or(Listen::Denied)
            }
            async fn probe(&mut self, _port: u16) -> Probe {
                if self.probe.len() > 1 {
                    self.probe.pop_front().unwrap()
                } else {
                    self.probe.front().cloned().unwrap_or(Probe::Unknown)
                }
            }
            async fn own_proc(&mut self) -> Option<ServerProc> {
                self.own
            }
            async fn kill(&mut self, target: ServerProc, _port: u16) -> bool {
                self.killed.push(target);
                self.kill_ok
            }
        }

        const FAST: RetryTiming = RetryTiming {
            first: Duration::from_millis(1),
            every: Duration::from_millis(2),
            give_up: Duration::from_millis(30),
            after_kill: Duration::from_millis(1),
        };

        fn sp(pid: u32) -> ServerProc {
            ServerProc { pid, start: 1000 + pid as u64 }
        }

        async fn run(f: &mut Fake, stale: Option<ServerProc>) -> (Acquire, Vec<(TunnelPhase, String)>) {
            let mut reports = Vec::new();
            let r = acquire(f, 2231, stale, &FAST, &mut |p, m| reports.push((p, m))).await;
            (r, reports)
        }

        fn fake(listen: &[bool], probe: Vec<Probe>) -> Fake {
            Fake {
                listen: listen.iter().map(|&ok| if ok { Listen::Granted } else { Listen::Denied }).collect(),
                probe: probe.into(),
                ..Default::default()
            }
        }

        #[tokio::test]
        async fn listens_first_try() {
            let mut f = fake(&[true], vec![]);
            let (r, reports) = run(&mut f, None).await;
            assert_eq!(r, Acquire::Listening);
            assert!(reports.is_empty());
        }

        #[tokio::test]
        async fn kills_own_stale_connection_when_listener_hidden() {
            // 真实服务器上普通用户的 ss 看不到 sshd 连接进程：仍按记下的旧连接去清（服务器端再核对）
            let mut f = fake(&[false, true], vec![Probe::Listening { pid: None }]);
            f.own = Some(sp(9));
            f.kill_ok = true;
            let (r, reports) = run(&mut f, Some(sp(7))).await;
            assert_eq!(r, Acquire::Listening);
            assert_eq!(f.killed, vec![sp(7)]);
            assert!(reports.contains(&(TunnelPhase::Waiting, msg_cleaning())));
        }

        #[tokio::test]
        async fn kills_own_stale_connection_when_listener_visible() {
            let mut f = fake(&[false, true], vec![Probe::Listening { pid: Some(7) }]);
            f.own = Some(sp(9));
            f.kill_ok = true;
            let (r, _) = run(&mut f, Some(sp(7))).await;
            assert_eq!(r, Acquire::Listening);
            assert_eq!(f.killed, vec![sp(7)]);
        }

        #[tokio::test]
        async fn never_kills_someone_else() {
            // 看得到占用者、而且不是记下的旧连接：别人的，不动
            let mut f = fake(&[false, false, true], vec![Probe::Listening { pid: Some(8) }]);
            f.own = Some(sp(9));
            f.kill_ok = true;
            let (r, _) = run(&mut f, Some(sp(7))).await;
            assert_eq!(r, Acquire::Listening);
            assert!(f.killed.is_empty());
        }

        #[tokio::test]
        async fn never_kills_without_remembered_connection() {
            let mut f = fake(&[], vec![Probe::Listening { pid: None }]);
            f.own = Some(sp(9));
            f.kill_ok = true;
            let (r, _) = run(&mut f, None).await;
            assert_eq!(r, Acquire::Failed(msg_gave_up(2231)));
            assert!(f.killed.is_empty());
        }

        #[tokio::test]
        async fn never_kills_current_connection() {
            for pid in [Some(7), None] {
                let mut f = fake(&[], vec![Probe::Listening { pid }]);
                f.own = Some(sp(7));
                f.kill_ok = true;
                let (r, _) = run(&mut f, Some(sp(7))).await;
                assert_eq!(r, Acquire::Failed(msg_gave_up(2231)));
                assert!(f.killed.is_empty());
            }
        }

        #[tokio::test]
        async fn never_kills_when_own_proc_unknown() {
            // 查不到自己是哪个进程时认不准，一律不动
            let mut f = fake(&[false, false, true], vec![Probe::Listening { pid: None }]);
            f.own = None;
            f.kill_ok = true;
            let (r, _) = run(&mut f, Some(sp(7))).await;
            assert_eq!(r, Acquire::Listening);
            assert!(f.killed.is_empty());
        }

        #[tokio::test]
        async fn kill_refused_falls_back_to_waiting() {
            // 服务器端核对没通过（不是本用户的监听、启动时间对不上等）：照常等，只试一次
            let mut f = fake(&[false, false, true], vec![Probe::Listening { pid: None }]);
            f.own = Some(sp(9));
            f.kill_ok = false;
            let (r, _) = run(&mut f, Some(sp(7))).await;
            assert_eq!(r, Acquire::Listening);
            assert_eq!(f.killed, vec![sp(7)], "kill is attempted once only");
        }

        #[tokio::test]
        async fn gives_up_after_limit() {
            let mut f = fake(&[], vec![Probe::Listening { pid: None }]);
            let t = std::time::Instant::now();
            let (r, reports) = run(&mut f, None).await;
            assert_eq!(r, Acquire::Failed(msg_gave_up(2231)));
            assert!(t.elapsed() >= FAST.give_up);
            assert!(reports.iter().all(|(p, _)| *p == TunnelPhase::Waiting));
        }

        #[tokio::test]
        async fn free_retries_once_then_denied() {
            let mut f = fake(&[], vec![Probe::Free]);
            let (r, _) = run(&mut f, None).await;
            assert_eq!(r, Acquire::Failed(msg_denied(2231)));
            assert_eq!(f.listen_calls, 2);
        }

        #[tokio::test]
        async fn free_then_success() {
            let mut f = fake(&[false, true], vec![Probe::Free]);
            let (r, _) = run(&mut f, None).await;
            assert_eq!(r, Acquire::Listening);
        }

        #[tokio::test]
        async fn connection_gone_while_waiting_is_silent() {
            // 等端口期间网络断了：不能报「服务器拒绝」，安静结束，由重连后的重建接着来
            let mut f = fake(&[false], vec![Probe::Listening { pid: None }]);
            f.listen.push_back(Listen::Gone);
            let (r, reports) = run(&mut f, None).await;
            assert_eq!(r, Acquire::Gone);
            assert!(reports.iter().all(|(p, _)| *p == TunnelPhase::Waiting));
        }

        #[tokio::test]
        async fn unknown_fails_fast() {
            let mut f = fake(&[], vec![Probe::Unknown]);
            let (r, _) = run(&mut f, None).await;
            assert_eq!(r, Acquire::Failed(msg_unknown(2231)));
        }
    }
}
