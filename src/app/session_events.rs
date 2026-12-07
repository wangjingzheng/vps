//! Session 事件排空：从 App God Object 拆出，行为不变。
//! `Session::drain_events` 每帧从 worker 通道取事件并更新会话状态。

use crate::proto::{UiCommand, WorkerEvent};

use super::{KbdPrompt, Session, Transfer, XferSpec};

impl Session {
    /// 排空后台事件，更新本地状态。
    /// 排空 worker 事件，带每帧预算：终端数据 ≤2MB、事件 ≤512 条/帧。
    /// 超出预算的事件留在队列、下一帧继续（返回 true 表示还有积压需要重绘）——
    /// 远端持续大量输出时 UI 仍按帧渲染，不会被「全量排空循环」饿死。
    pub(crate) fn drain_events(&mut self) -> bool {
        // 同步帧看门狗定时兜底：远端帧中静默挂起时不必等下一包。
        let sync_replies = self.terminal.tick_sync_watchdog();
        if !sync_replies.is_empty() {
            let _ = self.cmd_tx.send(UiCommand::TerminalInput(sync_replies));
        }
        // 系统信息走独立 watch 通道（只保留最新一份，不随 UI 排空节奏堆积），每帧单独取一次。
        if self.sysinfo_rx.has_changed().unwrap_or(false) {
            if let Some(info) = self.sysinfo_rx.borrow_and_update().clone() {
                // 历史曲线记录当前选中网卡（空=全部）的速率
                let (rx, tx) = if self.selected_nic.is_empty() {
                    (info.net_rx_bps, info.net_tx_bps)
                } else {
                    info.nets
                        .iter()
                        .find(|n| n.name == self.selected_nic)
                        .map(|n| (n.rx_bps, n.tx_bps))
                        .unwrap_or((info.net_rx_bps, info.net_tx_bps))
                };
                self.net_hist.push(rx, tx);
                self.sysinfo = Some(info);
            }
        }
        let mut term_budget: usize = 2 * 1024 * 1024;
        let mut evt_budget: usize = 512;
        loop {
            if evt_budget == 0 || term_budget == 0 {
                return true; // 预算耗尽且可能仍有积压
            }
            let ev = match self.evt_rx.try_recv() {
                Ok(ev) => ev,
                Err(std::sync::mpsc::TryRecvError::Empty) => return false,
                // worker 任务结束且未发 Disconnected（panic 监视漏网 / 旧路径）：通道断开
                // 不能再当「没有事件」——否则 connected 永真、输入全哑、永不重连。
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    if self.connected {
                        self.apply_disconnected(
                            crate::i18n::tr("会话已断开", "Session disconnected").into(),
                        );
                    }
                    return false;
                }
            };
            evt_budget -= 1;
            match ev {
                WorkerEvent::Status(s) => {
                    // ⚠ 前缀的警告（如编码丢字）转交 App 层弹顶部 toast，避免只写状态栏被后续消息滚走
                    if s.starts_with('⚠') {
                        self.pending.warn.push(s.clone());
                    }
                    self.status = s;
                }
                WorkerEvent::Connected => {
                    self.connected = true;
                    self.was_connected = true;
                    self.reconnect_tries = 0;
                    self.reconnect_at = None;
                    self.shell_exited = false;
                    self.stopped = false;
                    self.status = crate::i18n::tr("已连接", "Connected").into();
                    // 同时复位输入时钟：注入的前提之一是「本次连接以来没敲过键」
                    // （见 Terminal::never_typed），重连后要重新开始计。
                    self.terminal.reset_input_clock();
                    // OSC 7 上报片段同理：新 shell 的 PROMPT_COMMAND/precmd 里没有上报钩子。
                    self.osc7_injected = false;
                    // 重连后恢复工作目录（若断线前由 OSC 7 记录过）。
                    //
                    // **不在这里直接注入。** `Connected` 是「SSH 连上了」，不是「shell 已经在
                    // 提示符上等着了」——此刻远端多半正在吐 MOTD/banner，甚至可能停在某个登录
                    // 脚本起的程序或密码提示符上。往那儿打一行 `cd …\r`，轻则被 MOTD 冲掉、
                    // 回显原样留在屏幕上（这里此前连 expect_echo 都没有），重则把这一行喂给
                    // 那个正在等输入的程序。这和其它「替用户敲键盘」的注入是同一类问题，那边已经有一
                    // 整套闲置判据，这里改成复用它：先记下意图，等 shell 真的闲下来再注入
                    // （见 layout_body.rs 里的分支与 `cwd_restore_decision`）。
                    //
                    // AI 专用会话同样需要恢复 cwd：它是唯一自动做 OSC 7 注入的会话，重连后
                    // 若跳过 cd，list_sessions / 后续命令会落在 $HOME 而非断线前目录。
                    // （旧注释「ai_owned 从不做 OSC 7」已过时，见 frame.rs ai_session_snippet。）
                    if self.restore_cwd && !self.last_cwd.is_empty() {
                        self.restore_cwd_until =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(15));
                    } else {
                        self.restore_cwd = false;
                        self.restore_cwd_until = None;
                    }
                    // OSC 7 注入改为「点菜单时按需注入」（那时 shell 闲置在提示符，回显可被可靠吞掉），
                    // 不在连接时自动注入，避免与 MOTD/首个提示符的输出竞争、以及每次连接都注入。
                    // 断线前被中断的传输由 App::resume_paused_transfers 跨会话判重后再安全续传，
                    // 避免另一会话已接管同一 .ishellpart 时并发踩踏。
                    // 断线前建立的端口转发：用新通道重建（沿用原 id/配置）。首次连接时 forwards 为空，无操作。
                    let readd = super::tunnel::readd_specs(&self.forwards);
                    for spec in readd {
                        let _ = self.cmd_tx.send(UiCommand::AddForward(spec));
                    }
                }
                WorkerEvent::ShellExited(code) => {
                    // exit N：shell 已死，排队的哨兵永远不会打印。用退出码直接收尾挂起的
                    // AI 运行（finished=true）；随后的 Disconnected 不再重复处理（pending
                    // 已清空或只剩缓存结果，cancel 会保留缓存）。
                    //
                    // ShellExited 常先于 Eof/Disconnected 到达——这是用户敲 `exit` 的明确
                    // 关闭意图，必须抑制随后 Disconnected 触发的自动重连（否则会重连最多
                    // 5 次、~60s，关不掉会话）。
                    self.shell_exited = true;
                    self.finish_ai_run_with_exit_code(code);
                }
                WorkerEvent::Disconnected(reason) => {
                    self.apply_disconnected(reason);
                }
                WorkerEvent::McpBound(ok) => {
                    // 新 worker 会重新登记；`reconnect_session` 换 worker 时已把它复位成 false。
                    self.mcp_bound = ok;
                }
                WorkerEvent::MonitorSupport(ok) => {
                    self.monitor_ok = Some(ok);
                    // 本机会话本就不提供 /proc 系统监控（那是远端 Linux 采样），MonitorSupport(false)
                    // 是预期状态，不该弹「远端非 Linux」这句误导性提示。
                    if !ok && !self.cfg.is_local() {
                        self.pending.warn.push(
                            crate::i18n::tr(
                                "远端非 Linux 或缺少 /proc，系统监控已禁用",
                                "Remote is not Linux or lacks /proc; system monitor disabled",
                            )
                            .into(),
                        );
                    }
                }
                WorkerEvent::TerminalData(bytes) => {
                    term_budget = term_budget.saturating_sub(bytes.len());
                    let replies = self.terminal.feed(&bytes);
                    if !replies.is_empty() {
                        let _ = self.cmd_tx.send(UiCommand::TerminalInput(replies));
                    }
                    if let Some(c) = self.terminal.cwd() {
                        self.last_cwd = c.to_string();
                    }
                }
                WorkerEvent::DirListing {
                    req_path,
                    path,
                    entries,
                    gen,
                } => {
                    self.files.on_listing_req(req_path, path, entries, gen);
                }
                WorkerEvent::DirListFailed {
                    path,
                    message,
                    retryable,
                } => {
                    self.status = message;
                    self.files.on_list_failed(path, retryable);
                }
                WorkerEvent::ProcDetail { pid, cmd, cwd, exe } => {
                    self.proc_detail = Some((pid, cmd, cwd, exe));
                }
                WorkerEvent::TunnelState { id, phase, message } => {
                    use crate::proto::TunnelPhase;
                    if let Some(f) = self.forwards.iter_mut().find(|f| f.id == id) {
                        match phase {
                            TunnelPhase::Listening { server_proc } => {
                                f.ok = true;
                                f.waiting = false;
                                f.server_proc = server_proc;
                            }
                            TunnelPhase::Waiting => {
                                f.ok = true;
                                f.waiting = true;
                            }
                            TunnelPhase::Failed => {
                                f.ok = false;
                                f.waiting = false;
                                // 只有持有者会去建，同一原因只弹这一次
                                self.pending.warn.push(format!(
                                    "{}{message}",
                                    crate::i18n::tr("反向隧道未建立：", "Reverse tunnel not set up: ")
                                ));
                            }
                        }
                        f.status = message;
                    }
                }
                WorkerEvent::ForwardStatus { id, ok, message } => {
                    if let Some(f) = self.forwards.iter_mut().find(|f| f.id == id) {
                        f.ok = ok;
                        f.status = message;
                    }
                }
                WorkerEvent::KbdPrompt {
                    name,
                    instructions,
                    prompts,
                } => {
                    let answers = vec![String::new(); prompts.len()];
                    self.kbd_prompt = Some(KbdPrompt {
                        name,
                        instructions,
                        prompts,
                        answers,
                    });
                }
                WorkerEvent::HostKeyPrompt {
                    host,
                    fingerprint,
                    changed,
                } => {
                    self.pending_hostkey = Some((host, fingerprint, changed));
                    self.status =
                        crate::i18n::tr("等待确认主机指纹 …", "Awaiting host key …").into();
                }
                WorkerEvent::FileOpened {
                    id,
                    path,
                    content,
                    encoding,
                    eol,
                    mtime,
                    size,
                    lossy,
                } => {
                    // 先看是不是 MCP read_file 在等这次读取（或者是个该丢弃的迟到墓碑）——
                    // 是的话直接把内容 move 给它，不转发给编辑器 UI（这种读取没有对应的
                    // 编辑器标签页），也不需要为了先探测匹配而白白 clone 一份大内容。
                    if self.file_read_op_would_resolve(id) {
                        self.try_resolve_file_read(id, Ok(content));
                    } else {
                        self.pending.open.push(super::pending::OpenedFile {
                            id,
                            path,
                            content,
                            encoding,
                            eol,
                            mtime,
                            size,
                            lossy,
                        });
                        self.status = crate::i18n::tr("已打开文件", "File opened").into();
                    }
                }
                WorkerEvent::FileSaved {
                    id,
                    path,
                    mtime,
                    size,
                    in_place,
                } => {
                    if !self.file_write_op_would_resolve(id) {
                        self.pending.saved.push((id, path, mtime, size, in_place));
                    } else {
                        self.try_resolve_file_write(id, Ok(mtime));
                    }
                }
                WorkerEvent::FileSaveProgress { path, done, total } => {
                    self.pending.save_progress.push((path, done, total));
                }
                WorkerEvent::FileTail {
                    path,
                    from,
                    data,
                    offset,
                    truncated,
                } => {
                    self.pending
                        .tail
                        .push((path, from, data, offset, truncated));
                }
                WorkerEvent::PdfInfo { id, path: _, pages } => {
                    self.pending.pdf_info.push((id, pages));
                }
                WorkerEvent::PdfPage { path, page, data } => {
                    self.pending.pdf_page.push((path, page, data));
                }
                WorkerEvent::PdfSearch {
                    path,
                    query: _,
                    hits,
                    message,
                } => {
                    self.pending.pdf_search.push((path, hits, message));
                }
                WorkerEvent::DocOpened { id, path: _, data } => {
                    self.pending.doc.push((id, data));
                }
                WorkerEvent::FileTooLarge { id, path, size } => {
                    // 绝大多数情况下没有 MCP 文件操作在等：先廉价判断一下，避免每次普通的
                    // "打开大文件"事件都白白 format! 一次。
                    if self.file_read_op_would_resolve(id) {
                        // MCP 调用方没有 GUI 的「确认后强制打开」弹窗——错误文案里直接给出
                        // 逃生通道，否则调用方只会看到一句干巴巴的"文件过大"无从下手。
                        self.try_resolve_file_read(id, Err(format!(
                            "文件过大（{size} 字节），如确认需要请用 force=true 重试（硬上限 {}MB）",
                            crate::limits::FILE_HARD_LIMIT / 1024 / 1024
                        )));
                    } else {
                        self.pending.too_large.push((id, path, size));
                    }
                }
                WorkerEvent::FileSaveFailed { id, path, message } => {
                    if self.file_write_op_would_resolve(id) {
                        self.try_resolve_file_write(id, Err(message));
                    } else {
                        self.pending.save_failed.push((id, path, message));
                    }
                }
                WorkerEvent::ClaudeMonitorInstalled { ok, message } => {
                    // 成功与失败都弹 toast：安装是用户点按钮触发的一次性动作，要有明确回应。
                    let message = if ok { message } else { format!("⚠ {message}") };
                    self.status = message.clone();
                    self.pending.warn.push(message);
                }
                WorkerEvent::TmuxKilled { name, ok, message } => {
                    let short = name.strip_prefix("ishell-").unwrap_or(&name);
                    if ok {
                        self.status = match crate::i18n::current() {
                            crate::i18n::Lang::Zh => format!("已结束 tmux 会话 {short}"),
                            crate::i18n::Lang::En => format!("Ended tmux session {short}"),
                        };
                    } else {
                        let m = match crate::i18n::current() {
                            crate::i18n::Lang::Zh => format!("⚠ 结束 tmux 会话 {short} 失败：{message}"),
                            crate::i18n::Lang::En => format!("⚠ Failed to end tmux session {short}: {message}"),
                        };
                        self.status = m.clone();
                        self.pending.warn.push(m);
                    }
                }
                WorkerEvent::McpAgentDeployed { ok, message } => {
                    if ok {
                        // message 是远端可执行文件的绝对路径。把注册命令**打进终端但不回车**
                        // ——注册要在这台服务器上执行一次，用户看得见命令内容再决定按不按，
                        // 和「配置 AI 完成通知」那条菜单是同一个套路。
                        let cmd = super::session::mcp_register_cmd(&message);
                        let _ = self.cmd_tx.send(crate::proto::UiCommand::TerminalInput(
                            cmd.clone().into_bytes(),
                        ));
                        self.terminal.push_input_line(&cmd);
                        self.status = match crate::i18n::current() {
                            crate::i18n::Lang::Zh => format!(
                                "已部署 {message}（版本与本 iShell 一致）。终端里已备好注册命令，回车执行即可。"
                            ),
                            crate::i18n::Lang::En => format!(
                                "Deployed {message} (same version as this iShell). The register command is typed into the terminal — press Enter to run it."
                            ),
                        };
                    } else {
                        self.status = message;
                    }
                }
                WorkerEvent::FileSaveConflict { id, path } => {
                    if self.file_write_op_would_resolve(id) {
                        self.try_resolve_file_write(id, Err("文件已被外部修改，写入被拒绝".into()));
                    } else {
                        self.pending.conflict.push((id, path));
                    }
                }
                WorkerEvent::FileLoadProgress { id, done, total } => {
                    self.pending.load_progress.push((id, done, total));
                }
                WorkerEvent::FileLoadFailed { id, message } => {
                    if self.file_read_op_would_resolve(id) {
                        self.try_resolve_file_read(id, Err(message));
                    } else {
                        self.pending.load_fail.push((id, message.clone()));
                        self.status = match crate::i18n::current() {
                            crate::i18n::Lang::Zh => format!("打开失败：{message}"),
                            crate::i18n::Lang::En => format!("Open failed: {message}"),
                        };
                    }
                }
                WorkerEvent::ImageOpened { path, data } => {
                    self.pending.image.push((path, data));
                    self.status = crate::i18n::tr("已打开图片", "Image opened").into();
                }
                WorkerEvent::OpDone {
                    message,
                    refresh_dir,
                } => {
                    self.status = message;
                    // 刷新操作目标目录。拖拽移动到「非当前目录」的文件夹时，源目录(cwd)
                    // 已在前端乐观移除被移动项、不在此刷新，避免整目录重载导致的跳动。
                    self.refresh_dir(refresh_dir);
                }
                WorkerEvent::TransferStart {
                    id,
                    name,
                    total,
                    dir,
                    local,
                } => {
                    if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
                        t.name = name;
                        t.total = total;
                        t.dir = dir;
                        // worker 已真正开传：清除「等待」/「暂停」/旧终态
                        t.ok = None;
                        t.paused = false;
                        t.queued = false;
                        // 冲突重命名后，worker 上报的是最终本地路径；更新它，使「打开所在文件夹」定位到重命名后的文件
                        if local.is_some() {
                            t.local = local;
                        }
                        // 上传开传后，目标目录/重命名后的最终名已确定：锁定 remote_name 并将续传策略切为
                        // Overwrite，避免目录上传中断后重连/重试在 Skip 下误报完成、或在 Rename 下新建重复目录。
                        if matches!(dir, crate::proto::TransferDir::Upload) {
                            if let Some(XferSpec::Upload {
                                remote_name,
                                policy,
                                ..
                            }) = &mut t.spec
                            {
                                *remote_name = Some(t.name.clone());
                                *policy = crate::proto::ConflictPolicy::Overwrite;
                            }
                        }
                    } else {
                        self.transfers
                            .push(Transfer::new(id, name, dir, total, local, None));
                    }
                }
                WorkerEvent::TransferProgress { id, done } => {
                    if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
                        let now = std::time::Instant::now();
                        match t.last_t {
                            Some(prev) => {
                                let dt = now.duration_since(prev).as_secs_f64();
                                if dt >= 0.25 {
                                    let inst = done.saturating_sub(t.last_done) as f64 / dt;
                                    // 指数平滑，读数更稳
                                    t.speed = if t.speed <= 0.0 {
                                        inst
                                    } else {
                                        t.speed * 0.6 + inst * 0.4
                                    };
                                    t.last_done = done;
                                    t.last_t = Some(now);
                                }
                            }
                            None => {
                                t.last_done = done;
                                t.last_t = Some(now);
                            }
                        }
                        t.done = done;
                    }
                }
                WorkerEvent::TransferNote { id, note } => {
                    if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
                        t.note = note;
                    }
                }
                WorkerEvent::RelaySourceResult { id, result } => {
                    self.pending.relay_source.push((id, result));
                }
                WorkerEvent::TempKeyTrusted { op_id, ok, message } => {
                    self.pending.temp_key_trusted.push((op_id, ok, message));
                }
                WorkerEvent::TempKeyUntrusted { op_id, ok, message } => {
                    self.pending.temp_key_untrusted.push((op_id, ok, message));
                }
                WorkerEvent::DirectRelayStarted { op_id } => {
                    self.pending.direct_relay_started.push(op_id);
                }
                WorkerEvent::DirectRelayDone { op_id, ok, message } => {
                    self.pending.direct_relay_done.push((op_id, ok, message));
                }
                WorkerEvent::TransferDone {
                    id,
                    ok,
                    skipped,
                    message,
                    refresh_dir,
                } => {
                    // 回填 MCP 响应本身不影响下面继续走 self.transfers 记账——
                    // AI 发起的这次复制也应该像普通传输一样，在传输窗口里对用户可见。
                    if self.file_copy_op_would_resolve(id) {
                        self.try_resolve_file_copy(
                            id,
                            if ok { Ok(()) } else { Err(message.clone()) },
                        );
                    }
                    // 跨会话拷贝（copy_between_sessions）状态机匹配自己关心的 op_id 用；
                    // 无关 id 由 App 层驱动函数直接忽略。
                    self.pending.copy_done.push((id, ok, message.clone()));
                    // 「粘贴图片」上传完：把远端路径打进终端。失败就说清楚，别让用户以为
                    // 粘上了却什么都没发生。同时删掉本机用于中转上传的临时 PNG。
                    let mut is_paste_image = false;
                    if let Some(remote) = self.pending_paste_image.remove(&id) {
                        is_paste_image = true;
                        if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
                            if let Some(local) = t.local.take() {
                                let _ = std::fs::remove_file(&local);
                            }
                        }
                        if ok {
                            // 收紧权限：/tmp 是所有人可读的，而截图常常带敏感内容。
                            // 上传本身按 umask 落地（多半 644），这里补一刀。
                            let _ = self.cmd_tx.send(crate::proto::UiCommand::Chmod {
                                path: remote.clone(),
                                mode: 0o600,
                            });
                            self.type_pasted_path(&remote);
                        } else {
                            self.status = match crate::i18n::current() {
                                crate::i18n::Lang::Zh => {
                                    format!("粘贴的图片上传失败：{message}")
                                }
                                crate::i18n::Lang::En => {
                                    format!("Failed to upload the pasted image: {message}")
                                }
                            };
                        }
                    }
                    let connected = self.connected;
                    if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
                        t.note = String::new();
                        t.queued = false;
                        if !ok && !connected && t.spec.is_some() {
                            // 断线引起的失败：转为暂停，等重连续传
                            t.paused = true;
                            t.speed = 0.0;
                            t.message =
                                crate::i18n::tr("已中断，重连后续传", "Interrupted; will resume")
                                    .into();
                        } else {
                            t.ok = Some(ok);
                            t.skipped = skipped;
                            if ok && t.total == 0 {
                                t.total = t.done;
                            }
                            t.message = message.clone();
                            t.speed = 0.0;
                        }
                    }
                    if !is_paste_image {
                        self.status = message;
                    }
                    // 上传成功：记下「待选中」的文件名，列表刷新后在该目录选中它（拖动上传后高亮所传文件）
                    if ok {
                        if let Some((dir, name)) = self
                            .transfers
                            .iter()
                            .find(|t| t.id == id)
                            .and_then(|t| match &t.spec {
                                Some(XferSpec::Upload { remote_dir, .. }) => {
                                    Some((remote_dir.clone(), t.name.clone()))
                                }
                                _ => None,
                            })
                        {
                            match &mut self.files.pending_select {
                                Some((d, names)) if *d == dir => {
                                    names.insert(name);
                                }
                                _ => {
                                    self.files.pending_select =
                                        Some((dir, std::iter::once(name).collect()))
                                }
                            }
                        }
                    }
                    self.refresh_dir(refresh_dir);
                }
                WorkerEvent::Error(e) => self.status = e,
                WorkerEvent::UsageReady { id, result } => self.pending.usage.push((id, result)),
            }
        }
    }

    /// 统一处理「会话已断开」：显式 `Disconnected` 事件与通道 `TryRecvError::Disconnected`
    /// （worker 静默死亡）共用，避免两条路径状态分叉。
    fn apply_disconnected(&mut self, reason: String) {
        self.connected = false;
        self.pending_hostkey = None;
        self.status = reason;
        // 断线时丢弃未完成的同步帧：半帧属于已死的会话，留着会被重连后
        // 的看门狗刷进新会话屏幕。
        self.terminal.reset_sync();
        // 断线意味着这个会话上任何挂起的 AI 命令都注定等不到哨兵了（worker 重启
        // 后旧连接的输出流已经没了）——给还在等的 poll_run 一个明确的"未完成"
        // 响应，而不是让它一直空等到自己的超时，也避免这个会话被"忙碌"卡住。
        // 已缓存结果的（exit N 先于断线到达）不在此列：cancel 内部会保留。
        self.cancel_pending_ai_run("会话已断线");
        self.cancel_pending_file_op();
        // 进行中的可续传任务标记为暂停，等重连后续传；历史已失败/已取消的（t.ok == Some(false)）
        // 绝不能被复活重传；无 spec 的中转/直连任务标记为断线失败，防止占位行与中转状态机永久挂死。
        for t in &mut self.transfers {
            if t.ok.is_none() {
                if t.spec.is_some() {
                    t.paused = true;
                    t.speed = 0.0;
                    t.message =
                        crate::i18n::tr("已中断，重连后续传", "Interrupted; will resume").into();
                } else {
                    t.ok = Some(false);
                    t.queued = false;
                    t.note.clear();
                    t.speed = 0.0;
                    t.message = crate::i18n::tr("连接已断开", "Disconnected").into();
                }
            }
        }
        // 仅对"曾连上又掉线"的会话自动重连，最多 5 次，指数退避。
        // 本机会话不自动重连；远端敲 `exit`（ShellExited 已置位）也不重连——那是明确关闭意图。
        const MAX_TRIES: u32 = 5;
        let will_reconnect = super::session::should_auto_reconnect(
            self.was_connected,
            self.cfg.is_local(),
            self.shell_exited,
            self.reconnect_tries,
        );
        self.stopped = !will_reconnect;
        if will_reconnect {
            let secs = (2u64 << self.reconnect_tries.min(4)).min(30); // 2,4,8,16,30
            self.reconnect_at =
                Some(std::time::Instant::now() + std::time::Duration::from_secs(secs));
            let tail = match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!("{secs}s 后重连"),
                crate::i18n::Lang::En => format!("reconnect in {secs}s"),
            };
            self.status = format!("{} · {}", self.status, tail);
        } else if self.was_connected && !self.shell_exited && self.reconnect_tries >= MAX_TRIES {
            let msg = crate::i18n::tr(
                "自动重连已停止（已达 5 次），请手动重新连接",
                "Auto-reconnect stopped after 5 tries; reconnect manually",
            );
            self.status = format!("{} · {}", self.status, msg);
            self.pending.warn.push(msg.into());
        }
    }
}
