//! 自动反向隧道（连接设置里勾选的那条 `-R`）：申请监听、被拒时查清是谁占着端口、
//! 认出自己之前断开的旧连接并清掉、否则按节奏重试。
//! 见 docs/superpowers/specs/2026-12-07-auto-reverse-tunnel-design.md 第 5 节。

use std::time::Duration;

use crate::i18n::{current, Lang};

/// 服务器上这个端口的监听情况。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Probe {
    /// 有人在监听；`pid` 只有在监听者属于本账号且有 `ss -p` 时才拿得到。
    Listening { pid: Option<u32> },
    /// 没人监听
    Free,
    /// 查不出来（`ss`/`netstat` 都没有，或输出不认识）
    Unknown,
}

/// 查端口监听者的远程命令。首行输出用的工具名（SS / NETSTAT / NONE），其后是结果。
pub(super) fn probe_cmd(port: u16) -> String {
    format!(
        "if command -v ss >/dev/null 2>&1; then echo SS; ss -Hltnp 'sport = :{port}' 2>/dev/null; \
         elif command -v netstat >/dev/null 2>&1; then echo NETSTAT; \
         netstat -an 2>/dev/null | grep -E '[:.]{port}[[:space:]]' | grep -i listen; \
         else echo NONE; fi"
    )
}

/// 解读 [`probe_cmd`] 的输出。
pub(super) fn parse_probe(out: &str, port: u16) -> Probe {
    let mut lines = out.lines();
    match lines.next().map(str::trim) {
        Some("SS") => {
            let suffix = format!(":{port}");
            for line in lines {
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
        Some("NETSTAT") => {
            if lines.any(|l| !l.trim().is_empty()) {
                Probe::Listening { pid: None }
            } else {
                Probe::Free
            }
        }
        _ => Probe::Unknown,
    }
}

/// 结束旧连接进程的远程命令：只在它确实是 sshd 的连接进程时才 kill；成功时输出 KILLED。
pub(super) fn kill_cmd(pid: u32) -> String {
    format!(
        "c=$(cat /proc/{pid}/comm 2>/dev/null); case \"$c\" in sshd-session|sshd) kill {pid} && echo KILLED;; esac"
    )
}

/// 解读 `echo $PPID` 的输出：本连接在服务器上的进程号。
pub(super) fn parse_pid(out: &str) -> Option<u32> {
    out.trim().parse().ok()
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

#[cfg(test)]
mod tests {
    use super::*;

    const SS_OWN: &str = "SS\nLISTEN 0      128        127.0.0.1:2231      0.0.0.0:*    users:((\"sshd-session\",pid=307878,fd=12))\n";
    const SS_OTHER_USER: &str = "SS\nLISTEN 0      128        127.0.0.1:2231      0.0.0.0:*\n";

    #[test]
    fn ss_with_pid() {
        assert_eq!(parse_probe(SS_OWN, 2231), Probe::Listening { pid: Some(307878) });
    }

    #[test]
    fn ss_without_pid() {
        assert_eq!(parse_probe(SS_OTHER_USER, 2231), Probe::Listening { pid: None });
    }

    #[test]
    fn ss_empty_is_free() {
        assert_eq!(parse_probe("SS\n", 2231), Probe::Free);
    }

    #[test]
    fn ss_other_port_is_free() {
        assert_eq!(parse_probe("SS\nLISTEN 0 128 127.0.0.1:22310 0.0.0.0:*\n", 2231), Probe::Free);
    }

    #[test]
    fn ss_ipv6_listener() {
        assert_eq!(parse_probe("SS\nLISTEN 0 128 [::1]:2231 [::]:*\n", 2231), Probe::Listening { pid: None });
    }

    #[test]
    fn netstat_never_has_pid() {
        assert_eq!(
            parse_probe("NETSTAT\ntcp4 0 0 127.0.0.1.2231 *.* LISTEN\n", 2231),
            Probe::Listening { pid: None }
        );
        assert_eq!(parse_probe("NETSTAT\n", 2231), Probe::Free);
    }

    #[test]
    fn no_tool_or_garbage_is_unknown() {
        assert_eq!(parse_probe("NONE\n", 2231), Probe::Unknown);
        assert_eq!(parse_probe("", 2231), Probe::Unknown);
    }

    #[test]
    fn kill_cmd_checks_comm() {
        let c = kill_cmd(42);
        assert!(c.contains("/proc/42/comm") && c.contains("sshd-session|sshd)") && c.contains("kill 42"));
    }

    #[test]
    fn pid_parse() {
        assert_eq!(parse_pid("307878\n"), Some(307878));
        assert_eq!(parse_pid("x"), None);
    }

    #[test]
    fn probe_cmd_filters_port() {
        let c = probe_cmd(2231);
        assert!(c.contains("sport = :2231") && c.contains("[:.]2231[[:space:]]"));
    }

    #[test]
    fn waiting_text_units() {
        assert!(msg_waiting(2231, Duration::from_secs(30)).contains("30 秒"));
        assert!(msg_waiting(2231, Duration::from_secs(150)).contains("2 分钟"));
    }
}
