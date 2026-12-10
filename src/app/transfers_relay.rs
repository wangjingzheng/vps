//! Relay transfer lifecycle helpers.

use crate::proto::UiCommand;

use super::super::{App, RelayPhase};

impl App {
    /// 删除中转临时文件/目录及其专属随机任务目录（一并清理取消/失败遗留的 `.ishelldl`/`.ishellpart` 或目录软链）。
    pub(in crate::app) fn cleanup_relay_tmp(tmp: &std::path::Path, is_dir: bool) {
        if let Some(parent) = tmp.parent() {
            if std::fs::remove_dir_all(parent).is_ok() {
                return;
            }
        }
        if is_dir {
            let _ = std::fs::remove_dir_all(tmp);
        } else {
            let _ = std::fs::remove_file(tmp);
        }
        if let Some(parent) = tmp.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }

    /// 查询某会话某传输的完成状态（None=进行中/未知）。
    pub(in crate::app) fn transfer_ok(&self, uid: u64, id: u64) -> Option<bool> {
        let si = self.session_idx_by_uid(uid)?;
        self.sessions[si]
            .transfers
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.ok)
    }

    /// 该传输是否因冲突策略 `ConflictPolicy::Skip` 被跳过（跳过时剪切绝不能删源）。
    fn transfer_skipped(&self, uid: u64, id: u64) -> bool {
        let Some(si) = self.session_idx_by_uid(uid) else {
            return false;
        };
        self.sessions[si]
            .transfers
            .iter()
            .find(|t| t.id == id)
            .is_some_and(|t| t.skipped)
    }

    /// 检查 `spec` 目标路径是否正被其它进行中（可选含已暂停待续传）的传输（非 `(session_idx, self_id)`）占用：
    /// 下载按本地目标路径跨全会话判重；上传按同服务器 `(local, remote_dir)` 判重。
    pub(in crate::app) fn transfer_target_busy_elsewhere(
        &self,
        session_idx: usize,
        self_id: u64,
        spec: &crate::app::XferSpec,
        include_paused: bool,
    ) -> bool {
        match spec {
            crate::app::XferSpec::Download { local, .. } => {
                self.sessions.iter().enumerate().any(|(si, sess)| {
                    sess.transfers.iter().any(|t| {
                        if t.ok.is_some()
                            || (!include_paused && t.paused)
                            || (si == session_idx && t.id == self_id)
                        {
                            return false;
                        }
                        t.local.as_deref() == Some(local.as_str())
                            || matches!(
                                &t.spec,
                                Some(crate::app::XferSpec::Download { local: l, .. }) if l == local
                            )
                    })
                })
            }
            crate::app::XferSpec::Upload {
                local, remote_dir, ..
            } => {
                let peers = self.same_server_idxs(session_idx);
                peers.into_iter().any(|pi| {
                    self.sessions.get(pi).is_some_and(|sess| {
                        sess.transfers.iter().any(|t| {
                            if t.ok.is_some()
                                || (!include_paused && t.paused)
                                || (pi == session_idx && t.id == self_id)
                            {
                                return false;
                            }
                            matches!(
                                &t.spec,
                                Some(crate::app::XferSpec::Upload { local: l, remote_dir: r, .. })
                                    if l == local && r == remote_dir
                            )
                        })
                    })
                })
            }
        }
    }

    /// 跨会话安全续传：重连后将已暂停的传输逐条恢复，若另一会话正在写同一目标则暂缓等待。
    pub(in crate::app) fn resume_paused_transfers(&mut self) {
        for si in 0..self.sessions.len() {
            if !self.sessions[si].connected {
                continue;
            }
            let pending: Vec<(u64, crate::app::XferSpec)> = self.sessions[si]
                .transfers
                .iter()
                .filter(|t| t.paused && t.ok.is_none())
                .filter_map(|t| t.spec.clone().map(|spec| (t.id, spec)))
                .collect();
            for (id, spec) in pending {
                if self.transfer_target_busy_elsewhere(si, id, &spec, false) {
                    continue;
                }
                let sent = match &spec {
                    crate::app::XferSpec::Download {
                        remote,
                        local,
                        policy,
                    } => self.sessions[si]
                        .cmd_tx
                        .send(UiCommand::Download {
                            id,
                            remote: remote.clone(),
                            local: local.clone(),
                            policy: *policy,
                        })
                        .is_ok(),
                    crate::app::XferSpec::Upload {
                        local,
                        remote_dir,
                        remote_name,
                        policy,
                    } => self.sessions[si]
                        .cmd_tx
                        .send(UiCommand::Upload {
                            id,
                            local: local.clone(),
                            remote_dir: remote_dir.clone(),
                            remote_name: remote_name.clone(),
                            policy: *policy,
                        })
                        .is_ok(),
                };
                if sent {
                    if let Some(t) = self.sessions[si].transfers.iter_mut().find(|t| t.id == id) {
                        t.paused = false;
                        t.skipped = false;
                        t.message = crate::i18n::tr("续传中 …", "Resuming …").into();
                    }
                }
            }
        }
    }

    /// 取消目标解析：若 (uid,id) 命中某直传任务（源行或目标镜像行），标记该任务「已取消」
    /// 并返回源端真实传输 (src_uid, id)；否则原样返回。使镜像行的取消也能真正生效，
    /// 且用 cancelled 标记替代脆弱的取消文案比对（见 process_direct_jobs）。
    pub(in crate::app) fn cancel_target(&mut self, uid: u64, id: u64) -> (u64, u64) {
        if let Some(j) = self
            .xfer
            .direct_jobs
            .iter_mut()
            .find(|j| (j.src_uid == uid && j.id == id) || (j.dest_uid == uid && j.mir_id == id))
        {
            j.cancelled = true;
            (j.src_uid, j.id)
        } else {
            (uid, id)
        }
    }

    /// 查询某会话某传输的 (已传, 总量)（用于把源端下载进度反映到目标端「等待」行）。
    pub(in crate::app) fn transfer_done_total(&self, uid: u64, id: u64) -> Option<(u64, u64)> {
        let si = self.session_idx_by_uid(uid)?;
        self.sessions[si]
            .transfers
            .iter()
            .find(|t| t.id == id)
            .map(|t| (t.done, t.total))
    }

    /// 把目标会话里预占的「等待」上传占位行标记为失败（源端下载失败/源会话关闭时）。
    pub(in crate::app) fn fail_placeholder(&mut self, dest_uid: u64, up_id: u64, msg: &str) {
        if let Some(di) = self.session_idx_by_uid(dest_uid) {
            if let Some(t) = self.sessions[di]
                .transfers
                .iter_mut()
                .find(|t| t.id == up_id)
            {
                t.ok = Some(false);
                t.queued = false;
                t.note = String::new();
                t.message = msg.to_string();
            }
        }
    }

    /// 推进本机↔远端传输的善后：远端 peer 上那条 Upload/Download 成功后，剪切则删源、
    /// 远端→本机则刷新本机落地目录；失败/会话消失则丢弃（保留源，不删不刷新）。
    pub(in crate::app) fn process_local_xfers(&mut self) {
        let mut i = 0;
        while i < self.xfer.local_xfers.len() {
            let x = &self.xfer.local_xfers[i];
            let status = self.transfer_ok(x.xfer_uid, x.xfer_id);
            let gone = self.session_idx_by_uid(x.xfer_uid).is_none();
            match (status, gone) {
                (Some(true), _) => {
                    let x = self.xfer.local_xfers.remove(i);
                    // 剪切：传输成功且未被 Skip 时才删源（安全——目标写成功前源分毫不动）。
                    if x.is_cut && !self.transfer_skipped(x.xfer_uid, x.xfer_id) {
                        if let Some(di) = self.session_idx_by_uid(x.del_uid) {
                            let _ = self.sessions[di].cmd_tx.send(UiCommand::DeleteMany {
                                paths: vec![x.del_path],
                            });
                        }
                    }
                    // 远端→本机下载：本机落地目录不会靠 TransferDone.refresh_dir 自动刷新，手动刷。
                    if x.refresh_uid != 0 {
                        if let Some(ri) = self.session_idx_by_uid(x.refresh_uid) {
                            self.sessions[ri].refresh_dir(Some(x.refresh_dir));
                        }
                    }
                }
                (Some(false), _) | (None, true) => {
                    self.xfer.local_xfers.remove(i); // 失败或会话消失：保留源，丢弃追踪
                }
                (None, false) => i += 1, // 仍在传输
            }
        }
    }

    /// 推进跨服务器中转任务：下载完成→发起上传；上传完成→（剪切则删源）+ 清理临时。
    pub(in crate::app) fn process_relays(&mut self) {
        let mut i = 0;
        while i < self.xfer.relays.len() {
            enum Step {
                Wait,
                ToUpload,
                Done,
                Failed,
            }
            let step = {
                let r = &self.xfer.relays[i];
                match r.phase {
                    RelayPhase::Down(id) => match self.transfer_ok(r.src_uid, id) {
                        Some(true) => Step::ToUpload,
                        Some(false) => Step::Failed,
                        None if self.session_idx_by_uid(r.src_uid).is_none() => Step::Failed,
                        None => Step::Wait,
                    },
                    RelayPhase::Up(id) => match self.transfer_ok(r.dest_uid, id) {
                        Some(true) => Step::Done,
                        Some(false) => Step::Failed,
                        None if self.session_idx_by_uid(r.dest_uid).is_none() => Step::Failed,
                        None => Step::Wait,
                    },
                }
            };
            match step {
                Step::Wait => {
                    // 仍在下载：把源端进度实时反映到目标端「等待」占位行的提示上
                    if let RelayPhase::Down(dlid) = self.xfer.relays[i].phase {
                        let (src_uid, dest_uid, up_id) = (
                            self.xfer.relays[i].src_uid,
                            self.xfer.relays[i].dest_uid,
                            self.xfer.relays[i].up_id,
                        );
                        if let Some((done, total)) = self.transfer_done_total(src_uid, dlid) {
                            let note = if total > 0 {
                                let pct = (done as f64 / total as f64 * 100.0).round() as u32;
                                match crate::i18n::current() {
                                    crate::i18n::Lang::Zh => format!("等待源端下载 {pct}%…"),
                                    crate::i18n::Lang::En => format!("Waiting for source {pct}%…"),
                                }
                            } else {
                                crate::i18n::tr("等待源端下载…", "Waiting for source download…")
                                    .into()
                            };
                            if let Some(di) = self.session_idx_by_uid(dest_uid) {
                                if let Some(t) = self.sessions[di]
                                    .transfers
                                    .iter_mut()
                                    .find(|t| t.id == up_id && t.queued)
                                {
                                    t.note = note;
                                }
                            }
                        }
                    }
                    i += 1;
                }
                Step::ToUpload => {
                    let dl_skipped = if let RelayPhase::Down(dl_id) = self.xfer.relays[i].phase {
                        self.transfer_skipped(self.xfer.relays[i].src_uid, dl_id)
                    } else {
                        false
                    };
                    self.xfer.relays[i].dl_skipped = dl_skipped;
                    let dest_uid = self.xfer.relays[i].dest_uid;
                    let tmp = self.xfer.relays[i].tmp.to_string_lossy().into_owned();
                    let dest_dir = self.xfer.relays[i].dest_dir.clone();
                    let up_id = self.xfer.relays[i].up_id;
                    let policy = self.conflict_policy;
                    let sent = if let Some(di) = self.session_idx_by_uid(dest_uid) {
                        if self.sessions[di].connected
                            && self.sessions[di]
                                .cmd_tx
                                .send(UiCommand::Upload {
                                    id: up_id,
                                    local: tmp,
                                    remote_dir: dest_dir,
                                    remote_name: None,
                                    policy,
                                })
                                .is_ok()
                        {
                            // 若目标会话在源下载期间短暂断线后已重连，占位行可能被 apply_disconnected
                            // 标成 Some(false) 或被用户清除：必须复位为进行中（或补建），否则下一帧
                            // process_relays 会误判失败并在上传途中删掉 tmp 文件。
                            let base_name = self.xfer.relays[i]
                                .tmp
                                .file_name()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            if let Some(t) = self.sessions[di]
                                .transfers
                                .iter_mut()
                                .find(|t| t.id == up_id)
                            {
                                t.ok = None;
                                t.paused = false;
                                t.queued = false;
                                t.done = 0;
                                t.speed = 0.0;
                                t.last_done = 0;
                                t.last_t = None;
                                t.note.clear();
                                t.message.clear();
                            } else {
                                self.sessions[di].transfers.push(super::super::Transfer::new(
                                    up_id,
                                    base_name,
                                    crate::proto::TransferDir::Upload,
                                    0,
                                    None,
                                    None,
                                ));
                            }
                            true
                        } else {
                            if let Some(t) = self.sessions[di]
                                .transfers
                                .iter_mut()
                                .find(|t| t.id == up_id && t.ok.is_none())
                            {
                                t.ok = Some(false);
                                t.queued = false;
                                t.note.clear();
                                t.message = crate::i18n::tr("目标会话已断开", "Destination disconnected").into();
                            }
                            false
                        }
                    } else {
                        false
                    };
                    if sent {
                        self.xfer.relays[i].phase = RelayPhase::Up(up_id);
                        i += 1;
                    } else {
                        let (t, d) = (self.xfer.relays[i].tmp.clone(), self.xfer.relays[i].is_dir);
                        Self::cleanup_relay_tmp(&t, d);
                        self.xfer.relays.remove(i);
                    }
                }
                Step::Done => {
                    let (t, d, is_cut, dl_skipped, src_uid, src_path, dest_uid, up_id) = (
                        self.xfer.relays[i].tmp.clone(),
                        self.xfer.relays[i].is_dir,
                        self.xfer.relays[i].is_cut,
                        self.xfer.relays[i].dl_skipped,
                        self.xfer.relays[i].src_uid,
                        self.xfer.relays[i].src_path.clone(),
                        self.xfer.relays[i].dest_uid,
                        self.xfer.relays[i].up_id,
                    );
                    // 剪切：下载和上传均未跳过任何条目（目标冲突 Skip / 外指符号链接 / 特殊项）时才删源（安全）
                    if is_cut && !dl_skipped && !self.transfer_skipped(dest_uid, up_id) {
                        if let Some(sidx) = self.session_idx_by_uid(src_uid) {
                            let _ = self.sessions[sidx].cmd_tx.send(UiCommand::DeleteMany {
                                paths: vec![src_path],
                            });
                        }
                    }
                    Self::cleanup_relay_tmp(&t, d);
                    self.xfer.relays.remove(i);
                }
                Step::Failed => {
                    // 若在下载阶段失败：目标端占位行还停在「等待」，标记其失败避免空挂
                    if let RelayPhase::Down(_) = self.xfer.relays[i].phase {
                        let (dest_uid, up_id) =
                            (self.xfer.relays[i].dest_uid, self.xfer.relays[i].up_id);
                        self.fail_placeholder(
                            dest_uid,
                            up_id,
                            crate::i18n::tr("源端下载失败", "Source download failed"),
                        );
                    }
                    let (t, d) = (self.xfer.relays[i].tmp.clone(), self.xfer.relays[i].is_dir);
                    Self::cleanup_relay_tmp(&t, d);
                    self.xfer.relays.remove(i);
                }
            }
        }
    }
}
