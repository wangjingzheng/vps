//! 自动反向隧道在标签之间的协调：同一服务器的同一隧道端口只由一个标签持有，
//! 持有者关闭或不再重连时由仍连着的同服务器标签接手。
//! 见 docs/superpowers/specs/2026-12-07-auto-reverse-tunnel-design.md 第 4 节。

use super::{App, AutoRole, ForwardEntry};
use crate::proto::{ConnectConfig, ForwardKind, ForwardSpec, ReverseTunnel, UiCommand};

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
    /// 这个标签连上过（断线重连中的持有者不让位；从没连上过的让给已连上的）
    pub(super) ever_connected: bool,
}

/// 现任还活着就不换（正在重连也算活着），除非它从没连上过、而别的标签已连上；
/// 否则按标签顺序取第一个已连上的，再否则第一个活着的。
pub(super) fn pick_holder(current: Option<u64>, members: &[Member]) -> Option<u64> {
    let any_connected = members.iter().any(|m| m.connected && m.alive);
    if let Some(c) = current {
        if members
            .iter()
            .any(|m| m.uid == c && m.alive && (m.connected || m.ever_connected || !any_connected))
        {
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

/// 重连成功后要重建的转发：待命的自动条目跳过（别的标签在持有）；持有中的自动条目带上
/// 上一条连接的进程号，端口还被那条已断的旧连接占着时由 worker 认出并清掉。
pub(super) fn readd_specs(forwards: &[ForwardEntry]) -> Vec<ForwardSpec> {
    forwards
        .iter()
        .filter(|f| f.auto != Some(AutoRole::Standby))
        .map(|f| ForwardSpec {
            id: f.id,
            bind_host: f.bind_host.clone(),
            bind_port: f.bind_port,
            kind: f.kind.clone(),
            retry_when_busy: f.auto.is_some(),
            stale_pid: f.auto.and(f.server_pid),
        })
        .collect()
}

/// 自动隧道的转发规格：服务器 127.0.0.1:remote_port → 本机 127.0.0.1:local_port。
pub(super) fn auto_spec(id: u64, t: ReverseTunnel, stale_pid: Option<u32>) -> ForwardSpec {
    ForwardSpec {
        id,
        bind_host: "127.0.0.1".into(),
        bind_port: t.remote_port,
        kind: ForwardKind::Remote {
            local_host: "127.0.0.1".into(),
            local_port: t.local_port,
        },
        retry_when_busy: true,
        stale_pid,
    }
}

impl App {
    /// 每次 `pump_background` 末尾跑一遍：给开了隧道的标签补上自动条目，按隧道键定持有者，
    /// 只在持有者变化时发 `AddForward`；待命条目写明由哪个标签提供。
    pub(super) fn reconcile_tunnels(&mut self) {
        let mut groups: Vec<(TunnelKey, Vec<usize>)> = Vec::new();
        for (i, s) in self.sessions.iter().enumerate() {
            let Some(k) = tunnel_key(&s.cfg) else { continue };
            match groups.iter_mut().find(|(gk, _)| *gk == k) {
                Some((_, v)) => v.push(i),
                None => groups.push((k, vec![i])),
            }
        }
        // 该键的标签全关了：忘掉持有者、进程号和「已删除」
        self.tunnels.retain(|k, _| groups.iter().any(|(gk, _)| gk == k));

        for (key, idxs) in groups {
            let slot = self.tunnels.entry(key).or_default();
            if slot.dismissed {
                continue;
            }
            for &i in &idxs {
                let s = &mut self.sessions[i];
                let Some(t) = s.cfg.reverse_tunnel else { continue };
                if !s.forwards.iter().any(|f| f.auto.is_some()) {
                    let id = s.next_forward;
                    s.next_forward += 1;
                    s.forwards.push(auto_entry(id, t));
                }
            }
            let members: Vec<Member> = idxs
                .iter()
                .map(|&i| {
                    let s = &self.sessions[i];
                    Member {
                        uid: s.uid,
                        connected: s.connected,
                        alive: !s.stopped,
                        ever_connected: s.was_connected,
                    }
                })
                .collect();
            let holder = pick_holder(slot.holder, &members);
            if holder != slot.holder {
                for &i in &idxs {
                    let s = &mut self.sessions[i];
                    let Some(t) = s.cfg.reverse_tunnel else { continue };
                    let is_new = Some(s.uid) == holder;
                    let connected = s.connected;
                    let Some(f) = s.forwards.iter_mut().find(|f| f.auto.is_some()) else { continue };
                    if is_new {
                        f.auto = Some(AutoRole::Holder);
                        // 上一任持有者的连接若还占着端口，由新持有者认出并清掉
                        f.server_pid = slot.last_pid.or(f.server_pid);
                        f.ok = true;
                        f.waiting = false;
                        f.status = crate::i18n::tr("启动中 …", "Starting …").into();
                        if connected {
                            let _ = s.cmd_tx.send(UiCommand::AddForward(auto_spec(f.id, t, f.server_pid)));
                        }
                    } else if f.auto == Some(AutoRole::Holder) {
                        f.auto = Some(AutoRole::Standby);
                    }
                }
                slot.holder = holder;
            }
            let holder_title = holder
                .and_then(|u| self.sessions.iter().find(|s| s.uid == u))
                .map(|s| s.title.clone());
            for &i in &idxs {
                let s = &mut self.sessions[i];
                for f in s.forwards.iter_mut() {
                    match f.auto {
                        Some(AutoRole::Standby) => {
                            f.ok = true;
                            f.waiting = false;
                            f.status = standby_text(holder_title.as_deref());
                        }
                        Some(AutoRole::Holder) => {
                            if let Some(pid) = f.server_pid {
                                slot.last_pid = Some(pid);
                            }
                        }
                        None => {}
                    }
                }
            }
        }
    }

    /// 用户在转发窗口删掉了自动隧道：本次运行里关掉这台服务器的这条隧道（所有同键标签），
    /// 否则删掉后另一个标签马上接手，看起来像删不掉。该键的标签全关后忘掉。
    pub(super) fn dismiss_tunnel(&mut self, idx: usize) {
        let Some(key) = self.sessions.get(idx).and_then(|s| tunnel_key(&s.cfg)) else {
            return;
        };
        let slot = self.tunnels.entry(key.clone()).or_default();
        slot.dismissed = true;
        slot.holder = None;
        for s in self.sessions.iter_mut() {
            if tunnel_key(&s.cfg).as_ref() != Some(&key) {
                continue;
            }
            for f in s.forwards.iter().filter(|f| f.auto == Some(AutoRole::Holder)) {
                let _ = s.cmd_tx.send(UiCommand::RemoveForward(f.id));
            }
            s.forwards.retain(|f| f.auto.is_none());
        }
    }

    /// 失败后的「重试」：持有者重新申请一次。
    pub(super) fn retry_tunnel(&mut self, idx: usize) {
        let Some(s) = self.sessions.get_mut(idx) else { return };
        let Some(t) = s.cfg.reverse_tunnel else { return };
        if !s.connected {
            return;
        }
        let Some(f) = s.forwards.iter_mut().find(|f| f.auto == Some(AutoRole::Holder)) else {
            return;
        };
        f.ok = true;
        f.waiting = false;
        f.status = crate::i18n::tr("启动中 …", "Starting …").into();
        let _ = s.cmd_tx.send(UiCommand::AddForward(auto_spec(f.id, t, f.server_pid)));
    }
}

/// 新的自动条目（先待命，`reconcile_tunnels` 随即定角色）。
fn auto_entry(id: u64, t: ReverseTunnel) -> ForwardEntry {
    ForwardEntry {
        id,
        label: format!("127.0.0.1:{} ← 127.0.0.1:{}", t.remote_port, t.local_port),
        status: String::new(),
        ok: true,
        bind_host: "127.0.0.1".into(),
        bind_port: t.remote_port,
        kind: ForwardKind::Remote {
            local_host: "127.0.0.1".into(),
            local_port: t.local_port,
        },
        auto: Some(AutoRole::Standby),
        waiting: false,
        server_pid: None,
    }
}

fn standby_text(holder_title: Option<&str>) -> String {
    match (crate::i18n::current(), holder_title) {
        (crate::i18n::Lang::Zh, Some(t)) => format!("由标签「{t}」提供"),
        (crate::i18n::Lang::En, Some(t)) => format!("Provided by tab \"{t}\""),
        (crate::i18n::Lang::Zh, None) => "等待连接 …".into(),
        (crate::i18n::Lang::En, None) => "Waiting for a connection …".into(),
    }
}

/// 转发窗口里每条的圆点状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Dot {
    Ok,
    Waiting,
    Failed,
    Standby,
}

pub(super) fn entry_dot(e: &ForwardEntry) -> Dot {
    if e.auto == Some(AutoRole::Standby) {
        Dot::Standby
    } else if e.waiting {
        Dot::Waiting
    } else if !e.ok {
        Dot::Failed
    } else {
        Dot::Ok
    }
}

/// 有条目在等待或失败：标签栏「转发」按钮用警示色。
pub(super) fn forwards_need_attention(fs: &[ForwardEntry]) -> bool {
    fs.iter().any(|f| matches!(entry_dot(f), Dot::Waiting | Dot::Failed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{ConnectConfig, ReverseTunnel};

    fn m(uid: u64, connected: bool, alive: bool) -> Member {
        Member { uid, connected, alive, ever_connected: connected }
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
        let reconnecting = Member { uid: 1, connected: false, alive: true, ever_connected: true };
        assert_eq!(pick_holder(Some(1), &[reconnecting, m(2, true, true)]), Some(1));
    }

    #[test]
    fn never_connected_holder_yields_to_connected_tab() {
        // 持有者还卡在密码/指纹确认（从没连上过），另一个同服务器标签已连上：由连上的那个提供隧道
        assert_eq!(pick_holder(Some(1), &[m(1, false, true), m(2, true, true)]), Some(2));
        // 都没连上过时照旧不换
        assert_eq!(pick_holder(Some(1), &[m(1, false, true), m(2, false, true)]), Some(1));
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

    mod specs {
        use super::super::{auto_spec, readd_specs};
        use crate::app::{AutoRole, ForwardEntry};
        use crate::proto::{ForwardKind, ReverseTunnel};

        fn entry(id: u64, auto: Option<AutoRole>, server_pid: Option<u32>) -> ForwardEntry {
            ForwardEntry {
                id,
                label: String::new(),
                status: String::new(),
                ok: true,
                bind_host: "127.0.0.1".into(),
                bind_port: 2231,
                kind: ForwardKind::Remote { local_host: "127.0.0.1".into(), local_port: 22 },
                auto,
                waiting: false,
                server_pid,
            }
        }

        #[test]
        fn readd_skips_standby_and_carries_stale_pid() {
            let mut manual = entry(1, None, None);
            manual.kind = ForwardKind::Local { remote_host: "h".into(), remote_port: 80 };
            let specs = readd_specs(&[
                manual,
                entry(2, Some(AutoRole::Holder), Some(7)),
                entry(3, Some(AutoRole::Standby), Some(8)),
            ]);
            let got: Vec<_> = specs.iter().map(|s| (s.id, s.retry_when_busy, s.stale_pid)).collect();
            assert_eq!(got, vec![(1, false, None), (2, true, Some(7))]);
        }

        #[test]
        fn dot_states() {
            use super::super::{entry_dot, Dot};
            let mut standby = entry(1, Some(AutoRole::Standby), None);
            standby.ok = false;
            assert_eq!(entry_dot(&standby), Dot::Standby);
            let mut waiting = entry(2, Some(AutoRole::Holder), None);
            waiting.waiting = true;
            assert_eq!(entry_dot(&waiting), Dot::Waiting);
            let mut failed = entry(3, Some(AutoRole::Holder), None);
            failed.ok = false;
            assert_eq!(entry_dot(&failed), Dot::Failed);
            assert_eq!(entry_dot(&entry(4, None, None)), Dot::Ok);
        }

        #[test]
        fn attention_when_waiting_or_failed() {
            use super::super::forwards_need_attention;
            assert!(!forwards_need_attention(&[entry(1, None, None), entry(2, Some(AutoRole::Holder), None)]));
            let mut waiting = entry(3, Some(AutoRole::Holder), None);
            waiting.waiting = true;
            assert!(forwards_need_attention(&[waiting]));
            let mut failed = entry(4, None, None);
            failed.ok = false;
            assert!(forwards_need_attention(&[failed]));
            let mut standby = entry(5, Some(AutoRole::Standby), None);
            standby.ok = false;
            assert!(!forwards_need_attention(&[standby]));
        }

        #[test]
        fn auto_spec_shape() {
            let s = auto_spec(5, ReverseTunnel { remote_port: 2231, local_port: 22 }, Some(9));
            assert_eq!(
                (s.id, s.bind_host.as_str(), s.bind_port, s.retry_when_busy, s.stale_pid),
                (5, "127.0.0.1", 2231, true, Some(9))
            );
            assert!(matches!(s.kind, ForwardKind::Remote { ref local_host, local_port: 22 } if local_host == "127.0.0.1"));
        }
    }
}
