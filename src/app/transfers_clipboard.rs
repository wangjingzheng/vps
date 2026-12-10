//! Clipboard paste and same-host/cross-host paste dispatch.

use crate::proto::{ConflictPolicy, TransferDir, UiCommand};

use super::super::util::parent_dir;
use super::super::{
    App, FileClip, LocalPeerXfer, PendingPaste, Relay, RelayPhase, Transfer, XferSpec,
};

impl App {
    /// 复制 / 剪切选中项到 App 级剪贴板（跨 tab 共享）。
    pub(in crate::app) fn set_clip(
        &mut self,
        idx: usize,
        items: Vec<(String, bool)>,
        is_cut: bool,
    ) {
        let (uid, user, host, port, jump, label, src_local) = match self.sessions.get(idx) {
            Some(s) => (
                s.uid,
                s.cfg.username.clone(),
                s.cfg.host.clone(),
                s.cfg.port,
                s.cfg.jump.as_ref().map(|j| (j.host.clone(), j.port)),
                s.title.clone(),
                s.cfg.is_local(),
            ),
            None => return,
        };
        let n = items.len();
        self.xfer.file_clip = Some(FileClip {
            items,
            is_cut,
            src_uid: uid,
            src_user: user,
            src_host: host,
            src_port: port,
            src_jump: jump,
            src_label: label,
            src_local,
        });
        if let Some(s) = self.sessions.get_mut(idx) {
            s.status = match (is_cut, crate::i18n::current()) {
                (true, crate::i18n::Lang::Zh) => format!("已剪切 {n} 项（粘贴时移动）"),
                (false, crate::i18n::Lang::Zh) => format!("已复制 {n} 项到剪贴板"),
                (true, crate::i18n::Lang::En) => format!("Cut {n} item(s)"),
                (false, crate::i18n::Lang::En) => format!("Copied {n} item(s)"),
            };
        }
    }

    /// 粘贴到目标目录：同机直接 cp/mv；剪切或跨服务器需先二次确认。
    pub(in crate::app) fn start_paste(&mut self, idx: usize, dest_dir: String) {
        let Some(clip) = self.xfer.file_clip.as_ref() else {
            return;
        };
        let Some(dest) = self.sessions.get(idx) else {
            return;
        };
        let src_local = clip.src_local;
        let dest_local = dest.cfg.is_local();
        let clip_jump = clip.src_jump.as_ref().map(|(h, p)| (h.as_str(), *p));
        let dest_jump = dest.cfg.jump.as_ref().map(|j| (j.host.as_str(), j.port));
        let cross = src_local != dest_local
            || (!src_local
                && (clip.src_user != dest.cfg.username
                    || clip.src_host != dest.cfg.host
                    || clip.src_port != dest.cfg.port
                    || clip_jump != dest_jump));
        let src_dir = clip
            .items
            .first()
            .map(|(p, _)| parent_dir(p))
            .unwrap_or_default();
        let plan = PendingPaste {
            items: clip.items.clone(),
            is_cut: clip.is_cut,
            cross,
            src_uid: clip.src_uid,
            dest_uid: dest.uid,
            src_dir,
            dest_dir,
            src_label: clip.src_label.clone(),
            dest_label: dest.title.clone(),
            direct: false, // 传输方式由确认弹框里的互斥选择决定
            src_local,
            dest_local,
        };
        // 本机↔远端（恰好一端是本机）：本机文件就在 iShell 宿主机上，直接在远端 peer 上
        // Upload/Download 即可，不涉及「直传暴露私钥/中转落盘」的取舍，无需二次确认，直接执行。
        let one_local = cross && (src_local != dest_local);
        // 仅「跨远端服务器」需执行前确认（重操作 + 选直传/中转）；同机 / 本机↔远端都直接执行——
        // 同机移动是原子 mv、本机↔远端是普通上传下载，源在目标写成功前都不会丢，无需二次确认。
        if plan.cross && !one_local {
            self.xfer.confirm_direct = false; // 每次打开确认默认「中转」(更安全，直传会暴露私钥)
            self.xfer.pending_paste = Some(plan);
        } else {
            self.execute_paste(plan);
        }
    }

    /// 真正执行粘贴：同机服务器端 cp/mv；跨机建中转任务（下载→上传）。
    pub(in crate::app) fn execute_paste(&mut self, plan: PendingPaste) {
        let is_cut = plan.is_cut; // 提前取出：plan 在直传分支会被移动
        let dispatched = if !plan.cross {
            let srcs: Vec<String> = plan.items.iter().map(|(p, _)| p.clone()).collect();
            let policy = self.conflict_policy; // 先取出：下面要可变借用 self.sessions
            if let Some(di) = self.session_idx_by_uid(plan.dest_uid) {
                let n = srcs.len();
                let s = &mut self.sessions[di];
                if !s.connected {
                    let msg: String = crate::i18n::tr(
                        "会话未连接，无法粘贴",
                        "Session disconnected; cannot paste",
                    )
                    .into();
                    s.status = msg.clone();
                    self.toast = Some((msg, self.ctx.input(|i| i.time)));
                    return;
                }
                if s.cmd_tx
                    .send(UiCommand::CopyMove {
                        srcs,
                        dest_dir: plan.dest_dir.clone(),
                        do_move: plan.is_cut,
                        policy,
                    })
                    .is_ok()
                {
                    s.status = match (plan.is_cut, crate::i18n::current()) {
                        (true, crate::i18n::Lang::Zh) => format!("移动 {n} 项 …"),
                        (false, crate::i18n::Lang::Zh) => format!("复制 {n} 项 …"),
                        (true, crate::i18n::Lang::En) => format!("Moving {n} …"),
                        (false, crate::i18n::Lang::En) => format!("Copying {n} …"),
                    };
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else if plan.src_local != plan.dest_local {
            // 本机↔远端：直接在远端 peer 上 Upload/Download（本机文件本就在宿主机上）。
            self.execute_local_remote_paste(plan)
        } else if plan.direct {
            self.execute_direct(plan)
        } else {
            // 跨服务器中转：源会话与目标会话都须在线
            let Some(di) = self.session_idx_by_uid(plan.dest_uid) else {
                return;
            };
            let Some(si) = self.session_idx_by_uid(plan.src_uid) else {
                self.sessions[di].status = crate::i18n::tr(
                    "源会话已关闭，无法跨服务器粘贴",
                    "Source session closed; cannot paste across servers",
                )
                .into();
                return;
            };
            if !self.sessions[si].connected || !self.sessions[di].connected {
                let msg: String = crate::i18n::tr(
                    "源或目标会话未连接，无法跨服务器粘贴",
                    "Source or destination session disconnected; cannot paste across servers",
                )
                .into();
                self.sessions[di].status = msg.clone();
                self.toast = Some((msg, self.ctx.input(|i| i.time)));
                return;
            }
            let mut started_any = false;
            for (src_path, is_dir) in &plan.items {
                let Some(base) = src_path
                    .rsplit('/')
                    .find(|s| !s.is_empty())
                    .filter(|s| {
                        *s != "."
                            && *s != ".."
                            && !s.contains('\0')
                            && !(cfg!(windows) && (s.contains('\\') || s.contains(':')))
                    })
                    .map(|s| s.to_string())
                else {
                    self.sessions[di].status = crate::i18n::tr(
                        "已跳过含非法路径字符的远端文件名",
                        "Skipped remote filename with invalid path characters",
                    )
                    .into();
                    continue;
                };
                self.xfer.relay_seq += 1;
                // 中转临时目录：加入密码学随机段防 /tmp 可预测路径被 symlink 抢占；
                // Unix 下目录权限收紧为 0700，避免同机其他用户读取中转内容
                let mut rnd = [0u8; 8];
                let _ = getrandom::getrandom(&mut rnd);
                let rnd_hex: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
                let tmp = std::env::temp_dir()
                    .join("ishell-relay")
                    .join(format!(
                        "{}-{}-{}",
                        std::process::id(),
                        self.xfer.relay_seq,
                        rnd_hex
                    ))
                    .join(&base);
                if let Some(parent) = tmp.parent() {
                    let _ = std::fs::create_dir_all(parent);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(
                            parent,
                            std::fs::Permissions::from_mode(0o700),
                        );
                        if let Some(root) = parent.parent() {
                            let _ = std::fs::set_permissions(
                                root,
                                std::fs::Permissions::from_mode(0o700),
                            );
                        }
                    }
                }
                let dlid = {
                    let s = &mut self.sessions[si];
                    let id = s.next_xfer;
                    if s.cmd_tx
                        .send(UiCommand::Download {
                            id,
                            remote: src_path.clone(),
                            local: tmp.to_string_lossy().into_owned(),
                            policy: ConflictPolicy::Overwrite,
                        })
                        .is_err()
                    {
                        super::super::App::cleanup_relay_tmp(&tmp, *is_dir);
                        continue;
                    }
                    s.next_xfer += 1;
                    let mut tr = Transfer::new(
                        id,
                        base.clone(),
                        crate::proto::TransferDir::Download,
                        0,
                        Some(tmp.to_string_lossy().into_owned()),
                        None,
                    );
                    tr.is_relay = true;
                    s.transfers.push(tr);
                    id
                };
                started_any = true;
                // 在目标会话预占一条「等待」上传占位行：源端下载期间 B 也有可见状态
                let up_id = {
                    let s = &mut self.sessions[di];
                    let id = s.next_xfer;
                    s.next_xfer += 1;
                    let mut t = Transfer::new(
                        id,
                        base.clone(),
                        crate::proto::TransferDir::Upload,
                        0,
                        None,
                        None,
                    );
                    t.queued = true;
                    t.is_relay = true;
                    t.note =
                        crate::i18n::tr("等待源端下载…", "Waiting for source download…").into();
                    s.transfers.push(t);
                    id
                };
                self.xfer.relays.push(Relay {
                    src_path: src_path.clone(),
                    is_dir: *is_dir,
                    src_uid: plan.src_uid,
                    dest_uid: plan.dest_uid,
                    dest_dir: plan.dest_dir.clone(),
                    is_cut: plan.is_cut,
                    tmp,
                    phase: RelayPhase::Down(dlid),
                    up_id,
                    dl_skipped: false,
                });
            }
            if started_any {
                self.show_transfers = true;
                self.xfer_just_opened = true;
                let n = plan.items.len();
                self.sessions[di].status = match (plan.is_cut, crate::i18n::current()) {
                    (true, crate::i18n::Lang::Zh) => format!("跨服务器移动 {n} 项（经本地中转）…"),
                    (false, crate::i18n::Lang::Zh) => format!("跨服务器复制 {n} 项（经本地中转）…"),
                    (true, crate::i18n::Lang::En) => {
                        format!("Cross-server move {n} (via local relay) …")
                    }
                    (false, crate::i18n::Lang::En) => {
                        format!("Cross-server copy {n} (via local relay) …")
                    }
                };
            }
            started_any
        };
        // 仅在传输真正下发后才清空剪切板（弹出主机密钥确认/转中转提醒或提前失败时不丢失剪贴板）
        if is_cut && dispatched {
            self.xfer.file_clip = None;
        }
    }

    /// 本机↔远端粘贴：一端是本机会话、另一端是远端会话时执行。返回是否至少下发了一条传输。
    fn execute_local_remote_paste(&mut self, plan: PendingPaste) -> bool {
        let Some(di) = self.session_idx_by_uid(plan.dest_uid) else {
            return false;
        };
        let Some(si) = self.session_idx_by_uid(plan.src_uid) else {
            self.sessions[di].status =
                crate::i18n::tr("源会话已关闭，无法粘贴", "Source session closed").into();
            return false;
        };
        let peer_idx = if plan.src_local { di } else { si };
        if !self.sessions[peer_idx].connected {
            let msg: String = crate::i18n::tr(
                "远端会话未连接，无法粘贴",
                "Remote session disconnected; cannot paste",
            )
            .into();
            self.sessions[di].status = msg.clone();
            self.toast = Some((msg, self.ctx.input(|i| i.time)));
            return false;
        }
        let n = plan.items.len();
        let policy = self.conflict_policy;
        let mut started_any = false;

        if plan.src_local {
            // 本机 → 远端：在远端目标会话上传本机文件（远端 worker 直接读本机路径）。
            let dest_uid = self.sessions[di].uid;
            for (src_path, _is_dir) in &plan.items {
                let name = src_path
                    .rsplit(['/', '\\'])
                    .find(|s| !s.is_empty())
                    .unwrap_or("upload")
                    .to_string();
                let Some(id) = ({
                    let s = &mut self.sessions[di];
                    let id = s.next_xfer;
                    if s.cmd_tx
                        .send(UiCommand::Upload {
                            id,
                            local: src_path.clone(),
                            remote_dir: plan.dest_dir.clone(),
                            remote_name: None,
                            policy,
                        })
                        .is_ok()
                    {
                        s.next_xfer += 1;
                        s.transfers.push(Transfer::new(
                            id,
                            name,
                            TransferDir::Upload,
                            0,
                            None,
                            Some(XferSpec::Upload {
                                local: src_path.clone(),
                                remote_dir: plan.dest_dir.clone(),
                                remote_name: None,
                                policy,
                            }),
                        ));
                        Some(id)
                    } else {
                        None
                    }
                }) else {
                    continue;
                };
                started_any = true;
                // 剪切：上传成功后删本机源（远端目录由 Upload 的 refresh_dir 自动刷新）。
                if plan.is_cut {
                    self.xfer.local_xfers.push(LocalPeerXfer {
                        xfer_uid: dest_uid,
                        xfer_id: id,
                        is_cut: true,
                        del_uid: plan.src_uid,
                        del_path: src_path.clone(),
                        refresh_uid: 0,
                        refresh_dir: String::new(),
                    });
                }
            }
            if started_any {
                self.sessions[di].status = match (plan.is_cut, crate::i18n::current()) {
                    (true, crate::i18n::Lang::Zh) => format!("从本机移动 {n} 项到远端 …"),
                    (false, crate::i18n::Lang::Zh) => format!("从本机复制 {n} 项到远端 …"),
                    (true, crate::i18n::Lang::En) => format!("Moving {n} from local to remote …"),
                    (false, crate::i18n::Lang::En) => format!("Copying {n} from local to remote …"),
                };
            }
        } else {
            // 远端 → 本机：在远端源会话下载到本机目标目录；成功后刷新本机目录（+剪切删远端源）。
            let src_uid = self.sessions[si].uid;
            for (src_path, _is_dir) in &plan.items {
                let Some(base) = src_path
                    .rsplit('/')
                    .find(|s| !s.is_empty())
                    .filter(|s| {
                        *s != "."
                            && *s != ".."
                            && !s.contains('\0')
                            && !(cfg!(windows) && (s.contains('\\') || s.contains(':')))
                    })
                    .map(|s| s.to_string())
                else {
                    self.sessions[di].status = crate::i18n::tr(
                        "已跳过含非法路径字符的远端文件名",
                        "Skipped remote filename with invalid path characters",
                    )
                    .into();
                    continue;
                };
                let local = std::path::Path::new(&plan.dest_dir)
                    .join(&base)
                    .to_string_lossy()
                    .into_owned();
                let spec = XferSpec::Download {
                    remote: src_path.clone(),
                    local: local.clone(),
                    policy,
                };
                if self.transfer_target_busy_elsewhere(si, u64::MAX, &spec, true) {
                    let msg = crate::i18n::tr(
                        "另一会话正在下载同一目标文件，已跳过重复发起",
                        "Another session is already downloading this target; skipped duplicate",
                    );
                    self.sessions[di].status = msg.into();
                    self.toast = Some((msg.into(), self.ctx.input(|i| i.time)));
                    continue;
                }
                let Some(id) = ({
                    let s = &mut self.sessions[si];
                    let id = s.next_xfer;
                    if s.cmd_tx
                        .send(UiCommand::Download {
                            id,
                            remote: src_path.clone(),
                            local: local.clone(),
                            policy,
                        })
                        .is_ok()
                    {
                        s.next_xfer += 1;
                        s.transfers.push(Transfer::new(
                            id,
                            base,
                            TransferDir::Download,
                            0,
                            Some(local.clone()),
                            Some(spec),
                        ));
                        Some(id)
                    } else {
                        None
                    }
                }) else {
                    continue;
                };
                started_any = true;
                self.xfer.local_xfers.push(LocalPeerXfer {
                    xfer_uid: src_uid,
                    xfer_id: id,
                    is_cut: plan.is_cut,
                    del_uid: plan.src_uid,
                    del_path: src_path.clone(),
                    refresh_uid: plan.dest_uid,
                    refresh_dir: plan.dest_dir.clone(),
                });
            }
            if started_any {
                self.sessions[si].status = match (plan.is_cut, crate::i18n::current()) {
                    (true, crate::i18n::Lang::Zh) => format!("从远端移动 {n} 项到本机 …"),
                    (false, crate::i18n::Lang::Zh) => format!("从远端复制 {n} 项到本机 …"),
                    (true, crate::i18n::Lang::En) => format!("Moving {n} from remote to local …"),
                    (false, crate::i18n::Lang::En) => format!("Copying {n} from remote to local …"),
                };
            }
        }
        if started_any {
            self.show_transfers = true;
            self.xfer_just_opened = true;
        }
        started_any
    }
}
