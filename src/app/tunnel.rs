//! 自动反向隧道在标签之间的协调：同一服务器的同一隧道端口只由一个标签持有，
//! 持有者关闭或不再重连时由仍连着的同服务器标签接手。
//! 见 docs/superpowers/specs/2026-12-07-auto-reverse-tunnel-design.md 第 4 节。

use crate::proto::ConnectConfig;

/// 哪台服务器的哪个隧道端口。服务器的端口空间全机共享，所以不含用户名；用 IP 和域名分别
/// 连同一台机器时认不出是同一台，退回 worker 的「被外部占用」重试。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct TunnelKey {
    host: String,
    port: u16,
    remote_port: u16,
}

/// 本机会话或没开反向隧道 → None。
pub(super) fn tunnel_key(cfg: &ConnectConfig) -> Option<TunnelKey> {
    if cfg.is_local() {
        return None;
    }
    let t = cfg.reverse_tunnel?;
    Some(TunnelKey {
        host: cfg.host.trim().to_lowercase(),
        port: cfg.port,
        remote_port: t.remote_port,
    })
}

/// 参与挑选持有者的一个标签。`alive` = 标签开着且不处于「已停止」（断线且不再自动重连）。
pub(super) struct Member {
    pub(super) uid: u64,
    pub(super) connected: bool,
    pub(super) alive: bool,
}

/// 现任还活着就不换（正在重连也算活着）；否则按标签顺序取第一个已连上的，再否则第一个活着的。
pub(super) fn pick_holder(current: Option<u64>, members: &[Member]) -> Option<u64> {
    if let Some(c) = current {
        if members.iter().any(|m| m.uid == c && m.alive) {
            return Some(c);
        }
    }
    members
        .iter()
        .find(|m| m.connected && m.alive)
        .or_else(|| members.iter().find(|m| m.alive))
        .map(|m| m.uid)
}

/// 一个隧道键在 App 里的状态。
#[derive(Default)]
pub(super) struct TunnelSlot {
    /// 当前持有者的会话 uid
    pub(super) holder: Option<u64>,
    /// 最近一次持有这条隧道的连接在服务器上的进程号（改派后交给新持有者认旧连接）
    pub(super) last_pid: Option<u32>,
    /// 用户在转发窗口删掉了自动隧道：本次运行不再自动建，直到该键的标签全部关掉
    pub(super) dismissed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{ConnectConfig, ReverseTunnel};

    fn m(uid: u64, connected: bool, alive: bool) -> Member {
        Member { uid, connected, alive }
    }

    fn ssh_cfg(host: &str, remote_port: u16) -> ConnectConfig {
        let mut c = ConnectConfig::local();
        c.transport = crate::proto::Transport::Ssh;
        c.host = host.into();
        c.port = 22;
        c.reverse_tunnel = Some(ReverseTunnel { remote_port, local_port: 22 });
        c
    }

    #[test]
    fn key_none_without_tunnel_or_local() {
        assert_eq!(tunnel_key(&ConnectConfig::local()), None);
        let mut c = ssh_cfg("h", 2231);
        c.reverse_tunnel = None;
        assert_eq!(tunnel_key(&c), None);
        let mut l = ConnectConfig::local();
        l.reverse_tunnel = Some(ReverseTunnel { remote_port: 2231, local_port: 22 });
        assert_eq!(tunnel_key(&l), None);
    }

    #[test]
    fn key_normalizes_host() {
        assert_eq!(tunnel_key(&ssh_cfg(" VPS.Example ", 2231)), tunnel_key(&ssh_cfg("vps.example", 2231)));
        assert_ne!(tunnel_key(&ssh_cfg("vps.example", 2231)), tunnel_key(&ssh_cfg("vps.example", 2232)));
        assert!(tunnel_key(&ssh_cfg("vps.example", 2231)).is_some());
    }

    #[test]
    fn first_connected_wins() {
        assert_eq!(pick_holder(None, &[m(1, false, true), m(2, true, true)]), Some(2));
    }

    #[test]
    fn simultaneous_unconnected_pick_one() {
        assert_eq!(pick_holder(None, &[m(1, false, true), m(2, false, true)]), Some(1));
    }

    #[test]
    fn keeps_reconnecting_holder() {
        assert_eq!(pick_holder(Some(1), &[m(1, false, true), m(2, true, true)]), Some(1));
    }

    #[test]
    fn hands_over_when_holder_closed() {
        assert_eq!(pick_holder(Some(1), &[m(2, true, true)]), Some(2));
    }

    #[test]
    fn hands_over_when_holder_stopped() {
        assert_eq!(pick_holder(Some(1), &[m(1, false, false), m(2, true, true)]), Some(2));
    }

    #[test]
    fn nobody_alive() {
        assert_eq!(pick_holder(Some(1), &[m(1, false, false)]), None);
    }
}
