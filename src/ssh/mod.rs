//! SSH 后台 worker：运行在 tokio 运行时上，负责建立连接、维护交互式 shell
//! 通道、SFTP 通道，并周期性采集系统信息。通过 channel 与 UI 线程通信。

mod auth;
mod claude_install;
mod claude_probe;
mod commands;
mod forward;
mod mcp_deploy;
mod mcp_session;
mod sftp;
pub mod sysinfo;
mod tmux_probe;
mod tunnel;
mod xfer;

/// 「找一个本地不冲突的新名字」：下载的 Rename 冲突策略要用，本机会话的粘贴/拖拽
/// （`crate::local::files`）也要用。函数本身住在传输子模块里（它是跟着下载落地一起长出来的），
/// 这里向 crate 内转出一个名字，省得为共用它把整条 `xfer` 私有链都掀开。
pub(crate) use xfer::util::local_nonexistent;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use russh::ChannelMsg;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::proto::{ConnectConfig, UiCommand, WorkerEvent};
use sysinfo::{SysSampler, PROBE_CMD};

/// 结束 tmux 会话的最长等待：内联执行会挡住命令循环（包括随后的 Disconnect）。
const TMUX_KILL_TIMEOUT: Duration = Duration::from_secs(5);
/// shell 通道收到 EOF 后补等 exit-status 的上限（真断线时最多多等这么久才开始重连）。
const EXIT_AFTER_EOF_WAIT: Duration = Duration::from_secs(1);

pub(super) use auth::ClientHandler;
use auth::{
    connect, exec_capture, DisconnectSlot, exec_status, exec_stream, open_sftp, open_shell,
};
use sftp::{handle_fs_op, list_dir, read_file_chunked, read_image_file, remote_parent, tail_file};
use xfer::{
    direct_relay_copy, start_xfer, trust_temp_key, untrust_temp_key, PendingXfer, XferCancel,
    MAX_CONCURRENT_XFER,
};

/// 发往 UI 的事件通道（std mpsc），附带 egui 上下文用于主动请求重绘。
/// worker → UI 主事件通道容量。有界是为了在窗口最小化 / UI 卡顿时给生产端背压，
/// 避免 `yes` / `cat` 大文件把无界队列撑到 OOM（sysinfo 早因此改成了 watch）。
/// 满时 `UiSink::send` 会阻塞等到有空位（含终端数据），内存上限约
/// 512 × 典型 8KiB chunk ≈ 4MiB；控制类事件同样走这条通道。
pub const WORKER_EVT_CAP: usize = 512;

#[derive(Clone)]
pub struct UiSink {
    tx: std::sync::mpsc::SyncSender<WorkerEvent>,
    ctx: egui::Context,
    /// 系统信息走独立的 watch 通道而非 mpsc 队列：窗口最小化等导致 UI 长时间不排空时，
    /// mpsc 会把每 2 秒一份的快照无限堆积（真实内存暴涨根因）；watch 只保留「最新一份」，
    /// 天然与是否被及时消费无关，恢复窗口后也不会有积压可"爆发式重绘"。
    sysinfo_tx: Arc<tokio::sync::watch::Sender<Option<crate::proto::SysInfo>>>,
}

impl UiSink {
    pub fn new(
        tx: std::sync::mpsc::SyncSender<WorkerEvent>,
        ctx: egui::Context,
        sysinfo_tx: Arc<tokio::sync::watch::Sender<Option<crate::proto::SysInfo>>>,
    ) -> Self {
        Self {
            tx,
            ctx,
            sysinfo_tx,
        }
    }
    pub(crate) fn send(&self, ev: WorkerEvent) {
        match self.tx.try_send(ev) {
            Ok(()) => {
                self.ctx.request_repaint();
            }
            Err(std::sync::mpsc::TrySendError::Full(ev)) => {
                // 有界通道已满：先催 UI 排空，再阻塞等到有空位。
                // 在多线程 Tokio worker 线程中必须通过 `block_in_place` 让出核心池槽位，
                // 防止 2 线程 Tokio 运行时被同步阻塞饿死（导致全部会话心跳/转发/MCP 停摆）。
                self.ctx.request_repaint();
                if tokio::runtime::Handle::try_current()
                    .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
                {
                    tokio::task::block_in_place(|| {
                        let _ = self.tx.send(ev);
                    });
                } else {
                    let _ = self.tx.send(ev);
                }
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {}
        }
    }
    /// 周期性系统信息快照：覆盖式发送（只留最新），不进入 mpsc 队列。
    pub(crate) fn send_sysinfo(&self, info: crate::proto::SysInfo) {
        let _ = self.sysinfo_tx.send(Some(info));
        self.ctx.request_repaint();
    }
}

/// russh-sftp 的 Status 错误 Display 有「Permission denied: Permission denied」式整串
/// 重复（状态码与其文本各拼一遍），原样包进文案会让调用方误读成两层不同的错误。所有
/// 「把 SFTP 错误包进人读文案」的出口统一走这里：冒号前后确认是同一串时折叠为一层。
pub(in crate::ssh) fn dedup_status(msg: &str) -> &str {
    match msg.split_once(':') {
        Some((head, tail)) if !head.is_empty() && head.trim() == tail.trim() => head.trim(),
        _ => msg,
    }
}

/// worker 入口：在 tokio 任务中运行，直到断开。所有错误都转成 UI 事件上报。
pub async fn run(
    cfg: ConnectConfig,
    mut cmd_rx: UnboundedReceiver<UiCommand>,
    sink: UiSink,
    hostkey_rx: UnboundedReceiver<bool>,
    session_uid: u64,
) {
    sink.send(WorkerEvent::Status(match crate::i18n::current() {
        crate::i18n::Lang::Zh => format!("正在连接 {}:{} …", cfg.host, cfg.port),
        crate::i18n::Lang::En => format!("Connecting {}:{} …", cfg.host, cfg.port),
    }));

    // `_jump_handle` 须保持存活：目标连接的底层流跑在它的 direct-tcpip 通道上
    crate::connlog::begin(&cfg);
    let connect_started = std::time::Instant::now();
    let (handle, _jump_handle, remote_fwds, x11, mcp_forward_path, kbd_prelude, disconnect_reason) =
        match connect(&cfg, &sink, hostkey_rx, &mut cmd_rx, session_uid).await {
            Ok(h) => {
                crate::connlog::note(&format!(
                    "connected + authenticated in {:?}",
                    connect_started.elapsed()
                ));
                h
            }
            Err(e) => {
                crate::connlog::note(&format!(
                    "connect FAILED after {:?}: {e:#}",
                    connect_started.elapsed()
                ));
                // 失败后独立探测第一跳（有跳板机就是跳板机）的解析与 TCP，分清是网络层还是 SSH 层；
                // 放到后台，不拖慢本 worker 退出和 UI 的重连。
                let (h, p) = cfg
                    .jump
                    .as_ref()
                    .map_or((&cfg.host, cfg.port), |j| (&j.host, j.port));
                tokio::spawn(crate::connlog::probe(h.clone(), p));
                let hint = if cfg!(target_os = "macos") {
                    crate::connlog::local_network_hint(&e)
                        .map_or(String::new(), |h| format!("\n{h}"))
                } else {
                    String::new()
                };
                sink.send(WorkerEvent::Disconnected(match crate::i18n::current() {
                    crate::i18n::Lang::Zh => format!("连接失败：{e}{hint}"),
                    crate::i18n::Lang::En => format!("Connect failed: {e}{hint}"),
                }));
                return;
            }
        };
    let handle = Arc::new(handle);
    // 会话存活时长从这里算（认证完成），断线时连同原因一起写进 connect.log。
    let session_started = std::time::Instant::now();
    // 见过 exit-status 就是用户自己退出：随后的 Eof 不必再等断线原因。
    let mut shell_exit_seen = false;
    // 侧栏/关标签发起的 tmux kill 任务；连接结束前要等它们跑完（见循环后）。
    let mut tmux_kills: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    // 等 UI 上报真实窗口尺寸再开 PTY，避免 80×24 → 真尺寸的闪一下。
    // 鉴权期间 layout 通常已把 Resize 打进通道；prelude 里其它命令主循环优先消化。
    let (pty_cols, pty_rows, mut cmd_prelude) =
        crate::pty_size::resolve_initial_pty_size(&mut cmd_rx, kbd_prelude).await;
    // 启动期用户已主动断开：检查整个 prelude（非仅 front），不浪费远端通道、不发虚假 Connected。
    if cmd_prelude
        .iter()
        .any(|c| matches!(c, UiCommand::Disconnect))
    {
        sink.send(WorkerEvent::Disconnected(
            crate::i18n::tr("已断开", "Disconnected").into(),
        ));
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            handle.disconnect(russh::Disconnect::ByApplication, "", "en"),
        )
        .await;
        return;
    }

    // 1) 交互式 shell 通道
    let mut shell = match open_shell(
        &handle,
        cfg.forward_agent,
        cfg.forward_x11,
        pty_cols,
        pty_rows,
        &x11,
        &sink,
        cfg.tmux_session.as_deref(),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            sink.send(WorkerEvent::Disconnected(match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!("打开 shell 失败：{e}"),
                crate::i18n::Lang::En => format!("Open shell failed: {e}"),
            }));
            return;
        }
    };

    // 2) SFTP 通道（Arc 共享，供并发任务使用，避免阻塞主循环）
    let mut sftp = match open_sftp(&handle).await {
        Ok(s) => Some(Arc::new(s)),
        Err(e) => {
            sink.send(WorkerEvent::Error(match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!("SFTP 不可用：{e}"),
                crate::i18n::Lang::En => format!("SFTP unavailable: {e}"),
            }));
            None
        }
    };
    // SFTP 会话「假死」自愈：弱网下底层通道被扰动后，russh-sftp 的请求可能永久挂起（既不返回
    // 也不报错），且本会话不会自愈——后续所有列目录/读取都卡死、界面一直转圈。为此引入：
    //   · sftp_gen  ：会话代号。热替换会话时自增，用于忽略「上一代」会话迟到的死亡上报；
    //   · dead 通道 ：某个 SFTP 操作超时（判定为假死）时上报其所属代号，触发主循环重连；
    //   · new 通道  ：后台重连任务把新会话（或失败 None）回送主循环热替换。
    let mut sftp_gen: u64 = 0;
    let (sftp_dead_tx, mut sftp_dead_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
    let (sftp_new_tx, mut sftp_new_rx) =
        tokio::sync::mpsc::unbounded_channel::<Option<russh_sftp::client::SftpSession>>();
    let mut sftp_reconnecting = false;
    // 后台重开一条 SFTP 通道，结果经 sftp_new_tx 回送；调用方需自行先把 sftp_reconnecting
    // 置 true 去重（两处调用点——会话假死上报、以及 sftp 本就是 None 时的 ListDir——共用同一
    // 套重连逻辑，不重复实现）。
    let spawn_sftp_reconnect = {
        let handle = handle.clone();
        let tx = sftp_new_tx.clone();
        move || {
            let h = handle.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                let fresh = match tokio::time::timeout(Duration::from_secs(15), open_sftp(&h)).await
                {
                    Ok(Ok(s)) => Some(s),
                    _ => None, // 超时或失败：回送 None，主循环解锁重连位，下个操作会再次触发
                };
                let _ = tx.send(fresh);
            });
        }
    };

    // 2.5) AI/MCP 反向转发：在这台远端主机上注册一个反向转发 socket，服务器上的代理连它时，
    // 连接经这条 SSH 通道直接进到本进程的 MCP 处理端（不经本机任何 socket），让「能 SSH 到这台
    // 服务器的人」也能连到它控制本机 iShell（复用这条已认证/加密的 SSH 连接，不额外开监听端口）。
    // 仅当设置里已开启 AI/MCP 控制时才注册；失败不影响正常连接使用。
    //
    // 远端路径带随机后缀（而非固定名字）：同一台主机短时间内被反复连接/重连时，服务器端
    // 可能因为迟迟未判定旧连接已死（无 keepalive 时 TCP 层探测很慢）而拒绝复用同一个固定
    // 路径的新注册请求（"rejected by the other party"）。加上随机后缀后各次连接互不冲突。
    // 注册成功后，路径连同本次运行的密钥一起写进服务器上这个登录 shell 的会话文件
    // （`mcp_session::register`）——代理沿进程祖先找到它、只连这一条，**不再**按通配去发现。
    //
    // 这些 socket 文件统一放进 `~/.ishell-mcp/` 子目录（而不是散落在 `$HOME` 根），且在本次
    // 连接正常断开时（见下方 `run()` 收尾处）主动删除本次注册的那一个——用一个共享的
    // `Option<String>` 槽位把闭包里算出的 remote_path 带到 `run()` 的外层作用域，因为
    // `streamlocal_forward` 的注册发生在一个独立 `tokio::spawn` 任务里，算出的路径出不了
    // 这个闭包。同时在注册前顺手清理这个子目录里 mtime 超过 24 小时的旧 socket 文件——不做
    // 连通性探测（不依赖远端装了 nc/socat），单纯用时间兜底崩溃/异常退出导致的遗留，避免
    // 无限堆积。
    // 注册在独立任务里异步完成。收尾时要先等它把 remote_path 落进槽位再清理。
    // 登记本会话在当前 worker 生命周期内签发的独立 MCP 密钥，退出时按 key 精确撤销，
    // 避免断线重连后旧 worker 延迟退场把新 worker 刚注册的密钥删掉。
    let mcp_session_key: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let (reg_done_tx, reg_done_rx) = tokio::sync::oneshot::channel::<()>();
    let mcp_forward_task: Option<tokio::task::JoinHandle<()>> = if crate::app::mcp_remote_enabled() {
        let fwd_handle = handle.clone();
        let path_slot = mcp_forward_path.clone();
        let key_slot = mcp_session_key.clone();
        let fwd_sink = sink.clone();
        Some(tokio::spawn(async move {
            // 注册尝试的结论：成功则返回落地的 remote_path，放弃/失败则 None。
            let registered: Option<String> = async {
                // 1) 探测远端 $HOME + 规整主机名（单条命令、带 10s 超时与最多 3 次重试，
                // 避免启动瞬间与 shell/sftp/probe 并发撞上 sshd MaxSessions 时一次失败就永久失联）。
                let probe_cmd = "sh -c 'h=$(printf \"%s\" \"$(uname -n 2>/dev/null)\" | LC_ALL=C tr -c \"A-Za-z0-9._-\" \"_\"); case $h in \"\"|.|..) h=unknown;; esac; printf \"%s\\n%s\\n\" \"$HOME\" \"$h\"'";
                let mut probed: Option<(String, String)> = None;
                for attempt in 0..3 {
                    if attempt > 0 {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                    if let Ok(Ok(out)) = tokio::time::timeout(
                        Duration::from_secs(10),
                        exec_capture(&fwd_handle, probe_cmd),
                    )
                    .await
                    {
                        let lines: Vec<&str> = out
                            .lines()
                            .map(str::trim)
                            .filter(|l| !l.is_empty())
                            .collect();
                        if lines.len() >= 2 {
                            let h = lines[lines.len() - 2];
                            let tag = lines[lines.len() - 1];
                            if h.starts_with('/') {
                                probed = Some((h.to_string(), tag.to_string()));
                                break;
                            }
                        }
                    }
                }
                let Some((home, host_tag)) = probed else {
                    fwd_sink.send(WorkerEvent::Status(
                        crate::i18n::tr(
                            "MCP：探测不到远端 HOME，这个终端里的 AI 无法使用 iShell",
                            "MCP: cannot determine the remote $HOME — an AI in this terminal cannot use iShell",
                        )
                        .into(),
                    ));
                    return None;
                };
                // 按主机名短哈希分目录存放 socket（~/.ishell-mcp/s/<12hex>/m-<16hex>.sock）：
                // 既在 NFS 共享 $HOME 的多机集群中按主机隔离 24h 清扫，又把固定后缀压在 48 字节内，
                // 避免云主机长 FQDN 撞破 Linux(107)/macOS(103) `sun_path` 上限导致绑定失败。
                let host_hash = {
                    let mut h: u64 = 0xcbf29ce484222325;
                    for b in host_tag.as_bytes() {
                        h ^= *b as u64;
                        h = h.wrapping_mul(0x100000001b3);
                    }
                    format!("{:012x}", h & 0x0000_ffff_ffff_ffff)
                };
                let home = home.trim_end_matches('/');
                let base_dir = format!("{home}/.ishell-mcp");
                let sock_root = format!("{base_dir}/s");
                let sock_dir = format!("{sock_root}/{host_hash}");
                let legacy_sock_dir = format!("{base_dir}/sock/{host_tag}");
                let _ = tokio::time::timeout(
                    Duration::from_secs(10),
                    exec_status(
                        &fwd_handle,
                        &format!(
                            "mkdir -p -m 700 {sd} && chmod 700 {bd} {sr} {sd} 2>/dev/null; find {sd} -maxdepth 1 -name 'm-*.sock' -mmin +1440 -delete 2>/dev/null; find {lsd} -maxdepth 1 -name 'mcp-*.sock' -mmin +1440 -delete 2>/dev/null; find {bd} -maxdepth 1 -name 'mcp-*.sock' -mmin +1440 -delete 2>/dev/null",
                            bd = sh_quote(&base_dir),
                            sr = sh_quote(&sock_root),
                            sd = sh_quote(&sock_dir),
                            lsd = sh_quote(&legacy_sock_dir),
                        ),
                    ),
                )
                .await;
                let mut remote_path = String::new();
                let mut fwd_res = Err("未尝试".to_string());
                for attempt in 0..3 {
                    if attempt > 0 {
                        // 上次超时后 sshd 可能已经绑定了旧路径：换新随机路径避免 StreamLocalBindUnlink=no 撞 EADDRINUSE。
                        let _ = tokio::time::timeout(
                            Duration::from_secs(2),
                            fwd_handle.cancel_streamlocal_forward(remote_path.clone()),
                        )
                        .await;
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                    let nonce = crate::mcp_protocol::random_hex(8).unwrap_or_else(|| {
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| format!("{:016x}_{attempt}", d.as_nanos() as u64))
                            .unwrap_or_else(|_| format!("{attempt}"))
                    });
                    remote_path = format!("{sock_dir}/m-{nonce}.sock");
                    match tokio::time::timeout(
                        Duration::from_secs(10),
                        fwd_handle.streamlocal_forward(remote_path.clone()),
                    )
                    .await
                    {
                        Ok(Ok(())) => {
                            fwd_res = Ok(());
                            break;
                        }
                        Ok(Err(e)) => fwd_res = Err(e.to_string()),
                        Err(_) => fwd_res = Err("反向转发请求超时".to_string()),
                    }
                }
                match fwd_res {
                    Ok(()) => {
                        // 先为本条 SSH 会话签发独立密钥再开放 mcp_forward_path，任一步失败立刻回滚清理，
                        // 杜绝「路径已开放但会话密钥为空」的越权认证窗口。
                        match crate::app::register_session_mcp_key(session_uid) {
                            None => {
                                fwd_sink.send(WorkerEvent::Status(
                                    crate::i18n::tr(
                                        "⚠ MCP：本机熵源不可用，本次运行不提供 AI 控制",
                                        "⚠ MCP: no entropy source — AI control is unavailable this run",
                                    )
                                    .into(),
                                ));
                                let _ = mcp_session::unregister(&fwd_handle, &remote_path).await;
                                None
                            }
                            Some(key) => {
                                *key_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(key.clone());
                                *path_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(remote_path.clone());
                                match mcp_session::register(&fwd_handle, &remote_path, &key).await {
                                    Ok(_) => {
                                        fwd_sink.send(WorkerEvent::McpBound(true));
                                        Some(remote_path)
                                    }
                                    Err(e) => {
                                        log::warn!("MCP 会话登记失败：{e}");
                                        *path_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                                        if let Some(k) =
                                            key_slot.lock().unwrap_or_else(|e| e.into_inner()).take()
                                        {
                                            crate::app::unregister_session_mcp_key(session_uid, &k);
                                        }
                                        let _ = mcp_session::unregister(&fwd_handle, &remote_path).await;
                                        fwd_sink.send(WorkerEvent::McpBound(false));
                                        fwd_sink.send(WorkerEvent::Status(
                                            crate::i18n::mcp_register_failed(&e),
                                        ));
                                        None
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        log::debug!("AI/MCP 反向转发注册失败：{e}");
                        fwd_sink.send(WorkerEvent::Status(match crate::i18n::current() {
                            crate::i18n::Lang::Zh => format!(
                                "MCP：服务器拒绝了反向转发（可能是 sshd 禁止 Unix socket 转发），这个终端里的 AI 无法使用 iShell：{e}"
                            ),
                            crate::i18n::Lang::En => format!(
                                "MCP: the server refused the reverse forward (sshd may forbid Unix-socket forwarding) — an AI in this terminal cannot use iShell: {e}"
                            ),
                        }));
                        None
                    }
                }
            }
            .await;
            let _ = reg_done_tx.send(());
            // keepalive：每 15 分钟检查一次挂钟（SystemTime）距上次刷新是否已达 4 小时——
            // 笔记本合盖休眠会暂停 CLOCK_MONOTONIC（旧的 6h interval 因此漏拍，唤醒后远端 mtime
            // 超过 24h 被清扫误删），挂钟检查可在唤醒后 15 分钟内及时刷新 mtime；且单次 touch
            // 带 15 秒超时，防止通道挂死永久卡住心跳循环。
            if let Some(remote_path) = registered {
                let mut tick = tokio::time::interval(Duration::from_secs(15 * 60));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                tick.tick().await;
                let mut last_touch = std::time::SystemTime::now();
                let touch_cmd = format!("touch -c {}", sh_quote(&remote_path));
                loop {
                    tick.tick().await;
                    let due = last_touch
                        .elapsed()
                        .map_or(true, |d| d >= Duration::from_secs(4 * 3600));
                    if due {
                        if let Ok(Ok((0, _))) = tokio::time::timeout(
                            Duration::from_secs(15),
                            exec_status(&fwd_handle, &touch_cmd),
                        )
                        .await
                        {
                            last_touch = std::time::SystemTime::now();
                        }
                    }
                }
            }
        }))
    } else {
        None
    };

    // 3) 系统信息采集任务（独立 handle 克隆，互不阻塞）
    // 先探测 uname：非 Linux 或无 /proc 则禁用监控，避免空数据/误杀进程。
    let probe_handle = handle.clone();
    let probe_sink = sink.clone();
    let probe_task = tokio::spawn(async move {
        let linux_ok = match exec_capture(
            &probe_handle,
            "uname -s 2>/dev/null; test -r /proc/stat && echo HAS_PROC",
        )
        .await
        {
            Ok(out) => {
                let u = out.to_ascii_lowercase();
                u.contains("linux") && u.contains("has_proc")
            }
            Err(_) => false,
        };
        probe_sink.send(WorkerEvent::MonitorSupport(linux_ok));
        if !linux_ok {
            return;
        }
        let mut sampler = SysSampler::new();
        let mut ticker = tokio::time::interval(Duration::from_secs(2));
        // 默认的 Burst 会在一次探测超过 2s（网络抖动 / 目标机负载高）之后把欠下的 tick 一次性
        // 补齐，于是连着几次背靠背地探测；而进程 CPU% 是按两次采样的墙钟间隔做差分的，
        // 间隔被压到接近 0 会把百分比放大成离谱的数字。改成 Delay：慢了就顺延，不补课。
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut consec_err = 0u32;
        loop {
            ticker.tick().await;
            match exec_capture(&probe_handle, PROBE_CMD).await {
                Ok(out) => {
                    consec_err = 0;
                    let info = sampler.parse(&out);
                    probe_sink.send_sysinfo(info);
                }
                Err(_) => {
                    // 仅在底层连接已关闭或连续多次失败时退出；并发文件传输偶发撞 MaxSessions 不应杀死监控
                    consec_err += 1;
                    if probe_handle.is_closed() || consec_err >= 5 {
                        break;
                    }
                }
            }
        }
    });

    sink.send(WorkerEvent::Connected);

    // 端口转发监听任务：id -> JoinHandle
    let mut forwards: HashMap<u64, tokio::task::JoinHandle<()>> = HashMap::new();

    // 分层统计和列名字分开停：进子目录只列名字，不能把还在算的父目录统计掐掉。
    let mut usage_level: Option<(tokio::task::JoinHandle<()>, Arc<AtomicBool>)> = None;
    let mut usage_list: Option<(tokio::task::JoinHandle<()>, Arc<AtomicBool>)> = None;

    // 传输并发控制：进行中计数 + 排队 + 取消标志；完成时由任务经 xfer_done 通知主循环
    let mut active_xfer = 0usize;
    let mut pending_xfer: VecDeque<PendingXfer> = VecDeque::new();
    let mut xfer_cancels: HashMap<u64, XferCancel> = HashMap::new();
    let mut direct_relay_cancels: Vec<(Arc<AtomicBool>, tokio::sync::oneshot::Sender<()>)> =
        Vec::new();
    let key_tracker = xfer::KeyCleanupTracker::new();
    let (xfer_done_tx, mut xfer_done_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
    // 按路径严格 FIFO 串联 WriteFile：在 select 循环里同步登记 oneshot 链尾再 spawn，
    // 保证同一路径连续保存 v1→v2 既互斥又严格按到达顺序执行，v1 绝不会反超覆写 v2。
    let mut write_tails: HashMap<String, tokio::sync::oneshot::Receiver<()>> = HashMap::new();

    // 4) 主循环：转发终端数据、处理 UI 指令
    loop {
        tokio::select! {
            // 某个传输结束：腾出名额并尝试启动排队中的任务
            Some(_done_id) = xfer_done_rx.recv() => {
                xfer_cancels.remove(&_done_id);
                active_xfer = active_xfer.saturating_sub(1);
                while active_xfer < MAX_CONCURRENT_XFER {
                    if let Some(p) = pending_xfer.pop_front() {
                        start_xfer(&handle, &sink, &xfer_done_tx, &mut xfer_cancels, &key_tracker, p);
                        active_xfer += 1;
                    } else {
                        break;
                    }
                }
            }
            // SFTP 操作上报会话假死：仅当上报的是「当前代」会话、且未在重连时，才后台重开一条
            // SFTP 通道（去重，避免多任务同时上报引发重连风暴）。开通/失败均经 sftp_new_rx 回送。
            Some(dead_gen) = sftp_dead_rx.recv() => {
                if dead_gen == sftp_gen && !sftp_reconnecting {
                    sftp_reconnecting = true;
                    spawn_sftp_reconnect();
                }
            }
            // 重连结果回送：成功则热替换会话并自增代号（旧会话的迟到死亡上报据此被忽略）。
            Some(fresh) = sftp_new_rx.recv() => {
                sftp_reconnecting = false;
                if let Some(s) = fresh {
                    sftp = Some(Arc::new(s));
                    sftp_gen += 1;
                }
            }
            msg = shell.wait() => {
                match msg {
                    Some(ChannelMsg::Data { data }) => {
                        sink.send(WorkerEvent::TerminalData(data.to_vec()));
                    }
                    Some(ChannelMsg::ExtendedData { data, .. }) => {
                        sink.send(WorkerEvent::TerminalData(data.to_vec()));
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        // exit N：shell 死了，排队的哨兵永远不会打印。把退出码带给 UI，
                        // 让它给挂起的 AI 运行一个 finished=true + 真实退出码的收尾，
                        // 而不是等随后的 EOF 落成一句笼统的「远程关闭了会话」。
                        //
                        // 依赖「它排在 Eof/Close 之前到达」——SSH 协议里 exit-status 是关通道
                        // 前发的，实测也如此。万一顺序反了（或对端根本不发 exit-status），
                        // 下面的 Eof 分支会 break，退出码丢失、退回「断线」那条旧路径：
                        // 降级而非出错，但别把这个顺序当成保证。
                        shell_exit_seen = true;
                        sink.send(WorkerEvent::ShellExited(exit_status as i32));
                    }
                    Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                        // 先 EOF 后 exit-status 的服务端：补等退出码，否则会被当成断线自动重连。
                        if matches!(msg, Some(ChannelMsg::Eof)) && !shell_exit_seen {
                            if let Some(code) = exit_status_after_eof(&mut shell, EXIT_AFTER_EOF_WAIT).await {
                                shell_exit_seen = true;
                                sink.send(WorkerEvent::ShellExited(code as i32));
                            }
                        }
                        let kind = if msg.is_none() { ShellEnd::Dropped } else { ShellEnd::Closed };
                        let reason = if shell_exit_seen {
                            None
                        } else {
                            wait_disconnect_reason(&disconnect_reason).await
                        };
                        note_session_end(session_started, reason.as_deref(), shell_exit_seen);
                        sink.send(WorkerEvent::Disconnected(end_message(reason.as_deref(), kind)));
                        break;
                    }
                    _ => {}
                }
            }
            cmd = async {
                if let Some(c) = cmd_prelude.pop_front() {
                    Some(c)
                } else {
                    cmd_rx.recv().await
                }
            } => {
                match cmd {
                    Some(UiCommand::TerminalInput(bytes)) => {
                        if shell.data(&bytes[..]).await.is_err() {
                            let reason = wait_disconnect_reason(&disconnect_reason).await;
                            note_session_end(session_started, reason.as_deref(), false);
                            sink.send(WorkerEvent::Disconnected(end_message(reason.as_deref(), ShellEnd::WriteFailed)));
                            break;
                        }
                    }
                    Some(UiCommand::Resize { cols, rows }) => {
                        let _ = shell
                            .window_change(cols.max(1) as u32, rows.max(1) as u32, 0, 0)
                            .await;
                    }
                    Some(UiCommand::ListDir { path, gen: list_gen }) => {
                        // 独立任务执行，避免慢/挂起的目录卡死整个 worker
                        if let Some(sftp) = &sftp {
                            let sftp = sftp.clone();
                            let s = sink.clone();
                            // 该操作发起时的会话代号 + 死亡上报句柄：会话层错误即判定假死并上报，触发重连。
                            let gen = sftp_gen;
                            let dead_tx = sftp_dead_tx.clone();
                            tokio::spawn(async move {
                                // russh-sftp 自带每请求超时（见 open_sftp 的 set_timeout），弱网下请求要么
                                // 成功、要么返回错误，不会永久挂起——故不再叠加外层 timeout（那会抢在其前面
                                // 误杀「慢但能成」的列举）。据错误类型区分：路径级错误（Status，如不存在/无权限）
                                // 只回失败；会话级错误（超时/通道关闭/IO）判为假死，上报代号触发 SFTP 重连。
                                match list_dir(&sftp, &path).await {
                                    Ok((canon, entries)) => {
                                        s.send(WorkerEvent::DirListing {
                                            req_path: Some(path),
                                            path: canon,
                                            entries,
                                            gen: list_gen,
                                        });
                                    }
                                    Err(e) => {
                                        use russh_sftp::client::error::Error as SftpErr;
                                        // 路径级错误（Status：不存在/无权限）不可重试；其余（超时/通道关闭/IO）为
                                        // 会话级错误 → 可重试并触发 SFTP 重连。
                                        let retryable = !matches!(e, SftpErr::Status(_));
                                        if retryable {
                                            let _ = dead_tx.send(gen);
                                        }
                                        let message = match crate::i18n::current() { crate::i18n::Lang::Zh => format!("读取目录失败：{e}"), crate::i18n::Lang::En => format!("List dir failed: {e}") };
                                        s.send(WorkerEvent::DirListFailed { path, message, retryable });
                                    }
                                }
                            });
                        } else {
                            // SFTP 未就绪（首次初始化失败，或上一轮重连本身超时/失败）：回报可重试
                            // 失败让 UI 保持自动重试的同时，这里也必须顺带再触发一次重连尝试——
                            // 否则 sftp 永远停在 None，之后每次 ListDir 都只会走到这个分支干等，
                            // 用户点多少次刷新都没用，只能整条 SSH 会话重连才能恢复（好网络下这条
                            // 分支只在启动瞬间命中一次，之前没暴露；弱网下一旦上一轮重连超时/失败
                            // 落到这里，就再也没有第二次机会）。
                            if !sftp_reconnecting {
                                sftp_reconnecting = true;
                                spawn_sftp_reconnect();
                            }
                            sink.send(WorkerEvent::DirListFailed {
                                path,
                                message: crate::i18n::tr("SFTP 未就绪", "SFTP not ready").into(),
                                retryable: true,
                            });
                        }
                    }
                    // 传输：独立任务（独立 SFTP 通道），不阻塞交互 shell
                    Some(UiCommand::Download { id, remote, local, policy }) => {
                        let p = PendingXfer::Download { id, remote, local, policy };
                        if active_xfer < MAX_CONCURRENT_XFER {
                            start_xfer(&handle, &sink, &xfer_done_tx, &mut xfer_cancels, &key_tracker, p);
                            active_xfer += 1;
                        } else {
                            pending_xfer.push_back(p);
                        }
                    }
                    Some(UiCommand::Upload { id, local, remote_dir, remote_name, policy }) => {
                        let p = PendingXfer::Upload { id, local, remote_dir, remote_name, policy };
                        if active_xfer < MAX_CONCURRENT_XFER {
                            start_xfer(&handle, &sink, &xfer_done_tx, &mut xfer_cancels, &key_tracker, p);
                            active_xfer += 1;
                        } else {
                            pending_xfer.push_back(p);
                        }
                    }
                    Some(UiCommand::UploadFromMcp { id, source, size, remote_path }) => {
                        let p = PendingXfer::UploadFromMcp { id, source, size, remote_path };
                        if active_xfer < MAX_CONCURRENT_XFER {
                            start_xfer(&handle, &sink, &xfer_done_tx, &mut xfer_cancels, &key_tracker, p);
                            active_xfer += 1;
                        } else {
                            pending_xfer.push_back(p);
                        }
                    }
                    Some(UiCommand::DownloadToMcp { id, remote_path, download_sink }) => {
                        let p = PendingXfer::DownloadToMcp { id, remote_path, download_sink };
                        if active_xfer < MAX_CONCURRENT_XFER {
                            start_xfer(&handle, &sink, &xfer_done_tx, &mut xfer_cancels, &key_tracker, p);
                            active_xfer += 1;
                        } else {
                            pending_xfer.push_back(p);
                        }
                    }
                    Some(UiCommand::RelayReadFile { id, remote_path, writer }) => {
                        let p = PendingXfer::RelayReadFile { id, remote_path, writer };
                        if active_xfer < MAX_CONCURRENT_XFER {
                            start_xfer(&handle, &sink, &xfer_done_tx, &mut xfer_cancels, &key_tracker, p);
                            active_xfer += 1;
                        } else {
                            pending_xfer.push_back(p);
                        }
                    }
                    Some(UiCommand::RelayWriteFile { id, remote_path, size, reader }) => {
                        let p = PendingXfer::RelayWriteFile { id, remote_path, size, reader };
                        if active_xfer < MAX_CONCURRENT_XFER {
                            start_xfer(&handle, &sink, &xfer_done_tx, &mut xfer_cancels, &key_tracker, p);
                            active_xfer += 1;
                        } else {
                            pending_xfer.push_back(p);
                        }
                    }
                    // 跨会话拷贝-直连优先模式：这三条都是轻量的一次性操作（几条 exec 命令，
                    // 或一次 scp/rsync 直传），不经过 PendingXfer/active_xfer 那套 SFTP 传输
                    // 排队机制，直接各自 spawn 一个任务、结果经 WorkerEvent 回报即可。
                    Some(UiCommand::TrustTempKey { op_id, pub_key_line }) => {
                        let h = handle.clone();
                        let s = sink.clone();
                        tokio::spawn(async move {
                            match trust_temp_key(&h, &pub_key_line).await {
                                Ok(()) => s.send(WorkerEvent::TempKeyTrusted { op_id, ok: true, message: String::new() }),
                                Err(e) => s.send(WorkerEvent::TempKeyTrusted { op_id, ok: false, message: e.to_string() }),
                            }
                        });
                    }
                    Some(UiCommand::UntrustTempKey { op_id, marker }) => {
                        let h = handle.clone();
                        let s = sink.clone();
                        tokio::spawn(async move {
                            let (ok, message) = match untrust_temp_key(&h, &marker).await {
                                Ok(()) => (true, String::new()),
                                Err(e) => (false, e.to_string()),
                            };
                            s.send(WorkerEvent::TempKeyUntrusted {
                                op_id,
                                ok,
                                message,
                            });
                        });
                    }
                    Some(UiCommand::DirectRelayCopy {
                        op_id,
                        src_path,
                        dest_user,
                        dest_host,
                        dest_port,
                        dest_path,
                        priv_key_pem,
                        cancel,
                    }) => {
                        if let Some(sftp) = &sftp {
                            direct_relay_cancels.retain(|(c, tx)| !c.load(Ordering::Relaxed) && !tx.is_closed());
                            let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
                            direct_relay_cancels.push((cancel.clone(), stop_tx));
                            let h = handle.clone();
                            let sftp = sftp.clone();
                            let s = sink.clone();
                            let kt = key_tracker.clone();
                            tokio::spawn(async move {
                                let work = direct_relay_copy(
                                    h, sftp, op_id, src_path, dest_user, dest_host, dest_port,
                                    dest_path, priv_key_pem, cancel, kt, &s,
                                );
                                tokio::select! {
                                    biased;
                                    _ = work => {}
                                    _ = stop_rx => {}
                                }
                            });
                        } else {
                            sink.send(WorkerEvent::DirectRelayDone {
                                op_id,
                                ok: false,
                                message: crate::i18n::tr("SFTP 未就绪", "SFTP not ready").into(),
                            });
                        }
                    }
                    Some(UiCommand::CancelTransfer(id)) => {
                        if let Some(c) = xfer_cancels.get_mut(&id) {
                            // 进行中：置协作标志 + 触发 stop 信号（drop 传输 future，
                            // 立即中止卡在 flush/shutdown 的上传），任务随后上报「已取消」
                            c.flag.store(true, Ordering::Relaxed);
                            if let Some(stop) = c.stop.take() {
                                let _ = stop.send(());
                            }
                        } else if let Some(pos) = pending_xfer.iter().position(|p| p.id() == id) {
                            // 仍在排队：直接移除并上报已取消
                            pending_xfer.remove(pos);
                            sink.send(WorkerEvent::TransferDone {
                                id, ok: false, skipped: false, message: crate::i18n::tr("已取消", "Canceled").into(), refresh_dir: None,
                            });
                        }
                    }
                    Some(UiCommand::ReadFile { id, path, force, encoding }) => {
                        if let Some(sftp) = &sftp {
                            let sftp = sftp.clone();
                            let s = sink.clone();
                            tokio::spawn(async move {
                                read_file_chunked(&sftp, &path, force, encoding.as_deref(), id, &s).await;
                            });
                        } else {
                            // SFTP 未就绪：移除占位标签并提示（否则永久「下载中」）
                            sink.send(WorkerEvent::FileLoadFailed { id, message: crate::i18n::tr("SFTP 未就绪", "SFTP not ready").into() });
                        }
                    }
                    Some(UiCommand::TailFile { path, offset }) => {
                        if let Some(sftp) = &sftp {
                            let sftp = sftp.clone();
                            let s = sink.clone();
                            tokio::spawn(async move {
                                tail_file(&sftp, &path, offset, &s).await;
                            });
                        }
                    }
                    Some(UiCommand::PdfInfo { id, path }) => {
                        commands::spawn_pdf_info(handle.clone(), sink.clone(), id, path);
                    }
                    Some(UiCommand::PdfPage { path, page, dpi }) => {
                        commands::spawn_pdf_page(handle.clone(), sink.clone(), path, page, dpi);
                    }
                    Some(UiCommand::PdfSearch { path, query }) => {
                        commands::spawn_pdf_search(handle.clone(), sink.clone(), path, query);
                    }
                    Some(UiCommand::ReadDoc { id, path }) => {
                        if let Some(sftp) = &sftp {
                            let sftp = sftp.clone();
                            let s = sink.clone();
                            tokio::spawn(async move {
                                use tokio::io::AsyncReadExt;
                                // 文档查看上限 20MB（docx 通常远小于此）
                                const DOC_LIMIT: u64 = 20 * 1024 * 1024;
                                let size = sftp.metadata(&path).await.ok().and_then(|m| m.size).unwrap_or(0);
                                if size > DOC_LIMIT {
                                    s.send(WorkerEvent::FileLoadFailed { id, message: match crate::i18n::current() {
                                        crate::i18n::Lang::Zh => format!("文档过大（>{}MB）", DOC_LIMIT / 1024 / 1024),
                                        crate::i18n::Lang::En => format!("Document too large (>{}MB)", DOC_LIMIT / 1024 / 1024),
                                    } });
                                    return;
                                }
                                // 分块下载并上报进度（驱动占位标签的珊瑚线进度条，与编辑器一致）
                                s.send(WorkerEvent::FileLoadProgress { id, done: 0, total: size });
                                let res: anyhow::Result<Vec<u8>> = async {
                                    let mut f = sftp.open(&path).await?;
                                    let mut data = Vec::with_capacity(size.min(DOC_LIMIT) as usize);
                                    let mut buf = vec![0u8; 128 * 1024];
                                    let mut last = 0usize;
                                    loop {
                                        let n = f.read(&mut buf).await?;
                                        if n == 0 {
                                            break;
                                        }
                                        data.extend_from_slice(&buf[..n]);
                                        // metadata.size 只是读取前的一次性快照：服务端不报告/请求失败/
                                        // 文件读取期间持续增长/上报了不准确的大小，都可能让实际读到的
                                        // 字节数远超上面检查过的 size。这里对累计长度做真正的硬上限，
                                        // 不能只靠开始前那一次检查。
                                        if data.len() as u64 > DOC_LIMIT {
                                            anyhow::bail!(match crate::i18n::current() {
                                                crate::i18n::Lang::Zh => format!("文档过大（>{}MB）", DOC_LIMIT / 1024 / 1024),
                                                crate::i18n::Lang::En => format!("Document too large (>{}MB)", DOC_LIMIT / 1024 / 1024),
                                            });
                                        }
                                        if data.len() - last >= 256 * 1024 {
                                            last = data.len();
                                            s.send(WorkerEvent::FileLoadProgress { id, done: data.len() as u64, total: size.max(data.len() as u64) });
                                        }
                                    }
                                    Ok(data)
                                }
                                .await;
                                match res {
                                    Ok(data) => s.send(WorkerEvent::DocOpened { id, path, data }),
                                    Err(e) => s.send(WorkerEvent::FileLoadFailed { id, message: e.to_string() }),
                                }
                            });
                        } else {
                            sink.send(WorkerEvent::FileLoadFailed { id, message: crate::i18n::tr("SFTP 未就绪", "SFTP not ready").into() });
                        }
                    }
                    Some(UiCommand::ReadImage { path }) => {
                        if let Some(sftp) = &sftp {
                            let sftp = sftp.clone();
                            let s = sink.clone();
                            tokio::spawn(async move {
                                match read_image_file(&sftp, &path).await {
                                    Ok(data) => s.send(WorkerEvent::ImageOpened { path, data }),
                                    Err(e) => {
                                        let raw = e.to_string();
                                        let detail = dedup_status(&raw);
                                        s.send(WorkerEvent::Error(match crate::i18n::current() {
                                            crate::i18n::Lang::Zh => format!("打开失败：{detail}"),
                                            crate::i18n::Lang::En => format!("Open failed: {detail}"),
                                        }))
                                    }
                                }
                            });
                        }
                    }
                    // 删除经 shell `rm` 执行：SFTP 的 remove_dir 只能删空目录、且对
                    // 指向目录的符号链接会失败；`rm -rf/-f` 与其它终端工具行为一致，
                    // 能删非空目录、各类链接与带特殊字符的文件名。
                    Some(UiCommand::DeleteMany { paths }) => {
                        let h = handle.clone();
                        let s = sink.clone();
                        tokio::spawn(async move {
                            if paths.is_empty() {
                                return;
                            }
                            let n = paths.len();
                            let parent = remote_parent(&paths[0]);
                            // 一条 rm -rf 处理所有路径（文件/目录通用）：单通道，避免多文件并发
                            // 开过多 SSH 会话（服务端 MaxSessions 默认 ~10）导致「只删掉几个」。
                            // `--` 终止选项解析，避免以 - 开头的文件名被当作开关。
                            let mut joined = String::new();
                            for p in &paths {
                                joined.push_str(&sh_quote(p));
                                joined.push(' ');
                            }
                            let cmd = format!("rm -rf -- {joined}");
                            let sh_cmd = format!("sh -c {}", sh_quote(&cmd));
                            match exec_status(&h, &sh_cmd).await {
                                Ok((0, _)) => s.send(WorkerEvent::OpDone {
                                    message: match crate::i18n::current() { crate::i18n::Lang::Zh => format!("已删除 {n} 项"), crate::i18n::Lang::En => format!("Deleted {n} item(s)") },
                                    refresh_dir: Some(parent),
                                }),
                                Ok((code, err)) => s.send(WorkerEvent::OpDone {
                                    message: match crate::i18n::current() {
                                        crate::i18n::Lang::Zh => format!("删除失败（码 {code}）：{}", err.trim()),
                                        crate::i18n::Lang::En => format!("Delete failed (code {code}): {}", err.trim()),
                                    },
                                    refresh_dir: Some(parent),
                                }),
                                Err(e) => s.send(WorkerEvent::Error(match crate::i18n::current() {
                                    crate::i18n::Lang::Zh => format!("删除失败：{e}"),
                                    crate::i18n::Lang::En => format!("Delete failed: {e}"),
                                })),
                            }
                        });
                    }
                    Some(cmd @ (UiCommand::Mkdir(_)
                        | UiCommand::CreateFile(_)
                        | UiCommand::Chmod { .. }
                        | UiCommand::Rename { .. }
                        | UiCommand::WriteFile { .. })) => {
                        if let Some(sftp) = &sftp {
                            let sftp = sftp.clone();
                            let s = sink.clone();
                            let (prev_done, next_tx) = if let UiCommand::WriteFile { path, .. } = &cmd {
                                let (prev, tx) = enqueue_write_tail(&mut write_tails, path);
                                (prev, Some(tx))
                            } else {
                                (None, None)
                            };
                            tokio::spawn(async move {
                                if let Some(prev) = prev_done {
                                    let _ = prev.await;
                                }
                                handle_fs_op(&sftp, cmd, &s).await;
                                drop(next_tx);
                            });
                        } else {
                            // SFTP 未就绪：WriteFile 必须回专用失败事件，否则编辑器永久停在 saving=true。
                            if let UiCommand::WriteFile { id, path, .. } = &cmd {
                                sink.send(WorkerEvent::FileSaveFailed { id: *id, path: path.clone(), message: crate::i18n::tr("SFTP 不可用", "SFTP unavailable").into() });
                            } else {
                                sink.send(WorkerEvent::Error(crate::i18n::tr("SFTP 不可用", "SFTP unavailable").into()));
                            }
                        }
                    }
                    Some(UiCommand::InstallClaudeMonitor) => {
                        let h = handle.clone();
                        let s = sink.clone();
                        tokio::spawn(async move {
                            let (ok, message) = claude_install::install(&h).await;
                            s.send(WorkerEvent::ClaudeMonitorInstalled { ok, message });
                        });
                    }
                    Some(UiCommand::KillTmuxSession { name }) => {
                        // 必须 spawn，不能在循环里就地 await：russh 按通道把消息塞进容量 100 的队列，
                        // 循环停下来不读 shell 时，终端里持续刷屏的程序（claude）几秒就把队列塞满，
                        // russh 的收包任务随即卡住，exec 通道的回包也就永远到不了——只能等到超时。
                        // 关标签时 UI 紧接着发 Disconnect：循环退出后先丢掉 shell 再等这些任务收尾，
                        // 见循环后的 tmux_kills。
                        tmux_kills.retain(|t| !t.is_finished());
                        let h = handle.clone();
                        let s = sink.clone();
                        tmux_kills.push(tokio::spawn(async move {
                            let (ok, message) = match auth::tmux_kill_command(&name) {
                                None => (false, crate::i18n::tr("会话名不合法", "Invalid session name").to_string()),
                                Some(cmd) => match tokio::time::timeout(
                                    TMUX_KILL_TIMEOUT,
                                    exec_status(&h, &cmd),
                                )
                                .await
                                {
                                    Ok(Ok((0, _))) => (true, String::new()),
                                    Ok(Ok((_, err))) => (false, err.trim().to_string()),
                                    Ok(Err(e)) => (false, e.to_string()),
                                    Err(_) => (false, crate::i18n::tr("超时", "timed out").to_string()),
                                },
                            };
                            s.send(WorkerEvent::TmuxKilled { name, ok, message });
                        }));
                    }
                    Some(UiCommand::DeployMcpAgent) => {
                        let h = handle.clone();
                        let s = sink.clone();
                        tokio::spawn(async move {
                            let (ok, message) = mcp_deploy::deploy_mcp_agent(&h, &s).await;
                            s.send(WorkerEvent::McpAgentDeployed { ok, message });
                        });
                    }
                    Some(UiCommand::ProcDetail(pid)) => {
                        let h = handle.clone();
                        let s = sink.clone();
                        tokio::spawn(async move {
                            // cmdline（NUL 转空格）/ cwd / exe，三行返回
                            let cmd = format!(
                                "cat /proc/{pid}/cmdline 2>/dev/null | tr '\\0' ' '; echo; readlink /proc/{pid}/cwd 2>/dev/null; readlink /proc/{pid}/exe 2>/dev/null"
                            );
                            if let Ok(out) = exec_capture(&h, &cmd).await {
                                let mut it = out.split('\n');
                                let cmdline = it.next().unwrap_or("").trim().to_string();
                                let cwd = it.next().unwrap_or("").trim().to_string();
                                let exe = it.next().unwrap_or("").trim().to_string();
                                s.send(WorkerEvent::ProcDetail { pid, cmd: cmdline, cwd, exe });
                            }
                        });
                    }
                    Some(UiCommand::KillProc(pid)) => {
                        if pid == 0 {
                            sink.send(WorkerEvent::Status(
                                crate::i18n::tr("无效的进程 PID", "Invalid process PID").into(),
                            ));
                            continue;
                        }
                        let h = handle.clone();
                        let s = sink.clone();
                        tokio::spawn(async move {
                            // 先 SIGTERM（失败如 EPERM/ESRCH 立即返回非 0，不再被 `kill -0 || exit 0` 误判成功）；
                            // 短等后仍存活再 SIGKILL。
                            let msg = match exec_status(&h, &format!(
                                "sh -c 'kill -15 {pid} 2>/dev/null || exit 1; sleep 0.3; if kill -0 {pid} 2>/dev/null; then kill -9 {pid} 2>/dev/null || ! kill -0 {pid} 2>/dev/null || exit 1; fi'"
                            )).await {
                                Ok((0, _)) => match crate::i18n::current() { crate::i18n::Lang::Zh => format!("已结束进程 {pid}"), crate::i18n::Lang::En => format!("Killed {pid}") },
                                Ok((_, err)) => {
                                    let e = err.trim();
                                    match crate::i18n::current() {
                                        crate::i18n::Lang::Zh => format!("结束进程失败：{}", if e.is_empty() { "权限不足或进程不存在" } else { e }),
                                        crate::i18n::Lang::En => format!("Kill failed: {}", if e.is_empty() { "permission denied or no such process" } else { e }),
                                    }
                                }
                                Err(e) => match crate::i18n::current() { crate::i18n::Lang::Zh => format!("结束进程失败：{e}"), crate::i18n::Lang::En => format!("Kill failed: {e}") },
                            };
                            s.send(WorkerEvent::Status(msg));
                        });
                    }
                    Some(UiCommand::AddForward(spec)) => {
                        let id = spec.id;
                        let h = handle.clone();
                        let s = sink.clone();
                        let rf = remote_fwds.clone();
                        forwards.insert(id, tokio::spawn(forward::run_forward(h, rf, spec, s)));
                    }
                    Some(UiCommand::RemoveForward(id)) => {
                        if let Some(task) = forwards.remove(&id) {
                            task.abort();
                        }
                    }
                    // 远端批量复制/移动：经 shell 执行 cp -a / mv，独立任务不阻塞交互
                    Some(UiCommand::CopyMove { srcs, dest_dir, do_move, policy }) => {
                        let h = handle.clone();
                        let s = sink.clone();
                        let sftp_opt = sftp.clone();
                        tokio::spawn(async move {
                            let n_all = srcs.len();
                            // 失败时需刷新「源目录」，让前端乐观移除的项重新显示（文件其实还在源处）
                            let src_parent = srcs.first().map(|p| remote_parent(p));
                            // 「跳过 / 重命名」要先探测目标在不在，得有 SFTP。此时 SFTP 不可用
                            // 就**明确报错**，绝不退回覆盖——用户选的就是别覆盖。
                            let plan = if matches!(policy, crate::proto::ConflictPolicy::Overwrite) {
                                Ok(srcs.iter().map(|p| (p.clone(), xfer::util::CopyDest::Into)).collect::<Vec<_>>())
                            } else {
                                match &sftp_opt {
                                    Some(sftp) => xfer::util::plan_copy_move(sftp, &srcs, &dest_dir, policy).await,
                                    None => Err(anyhow::anyhow!(
                                        "{}",
                                        crate::i18n::tr(
                                            "SFTP 不可用，无法检查目标是否已存在；为避免违背「跳过/重命名」设置，本次操作已中止",
                                            "SFTP unavailable, cannot check for existing targets; aborted rather than overwrite against your Skip/Rename setting"
                                        )
                                    )),
                                }
                            };
                            let plan = match plan {
                                Ok(p) => p,
                                Err(e) => {
                                    s.send(WorkerEvent::OpDone {
                                        message: match crate::i18n::current() {
                                            crate::i18n::Lang::Zh => format!("操作失败：{e}"),
                                            crate::i18n::Lang::En => format!("Failed: {e}"),
                                        },
                                        refresh_dir: src_parent,
                                    });
                                    return;
                                }
                            };
                            let n_skip = plan.iter().filter(|(_, d)| *d == xfer::util::CopyDest::Skip).count();
                            let n = n_all - n_skip;
                            let skipped_note = |zh: bool| match (n_skip, zh) {
                                (0, _) => String::new(),
                                (k, true) => format!("，跳过 {k} 项（已存在）"),
                                (k, false) => format!(", skipped {k} (already exist)"),
                            };
                            let Some(cmd) = xfer::util::copy_move_script(&plan, &dest_dir, do_move) else {
                                // 全部跳过：一条命令都不用发。移动时刷的是**源**目录——目标那边
                                // 什么都没多，而源目录里那些项在拖拽那一刻就被前端乐观移除了，
                                // 不放回去用户看到的就是「东西没了」。
                                s.send(WorkerEvent::OpDone {
                                    message: match crate::i18n::current() {
                                        crate::i18n::Lang::Zh => format!("已跳过 {n_skip} 项（目标已存在）"),
                                        crate::i18n::Lang::En => format!("Skipped {n_skip} item(s) (already exist)"),
                                    },
                                    refresh_dir: if do_move { src_parent.clone() } else { Some(dest_dir.clone()) },
                                });
                                return;
                            };
                            let sh_cmd = format!("sh -c {}", sh_quote(&cmd));
                            match exec_status(&h, &sh_cmd).await {
                                Ok((0, _)) => {
                                    let message = match crate::i18n::current() {
                                        crate::i18n::Lang::Zh => format!("{}完成（{n} 项）{}", if do_move { "移动" } else { "复制" }, skipped_note(true)),
                                        crate::i18n::Lang::En => format!("{} done ({n}){}", if do_move { "Move" } else { "Copy" }, skipped_note(false)),
                                    };
                                    // 移动 + 有跳过项：被跳过的那几项还留在源目录，而前端在拖拽那一刻
                                    // 就已经把它们乐观移除了（见 ui/file_panel/list/table_tail.rs 的注释）。
                                    // 不补刷一次源目录，用户看到的就是「从源目录消失了、目标目录里也没有」
                                    // ——和数据丢失长得一模一样。OpDone 一次只带得动一个目录，所以多发一条；
                                    // message 相同，状态栏不会闪。
                                    if do_move && n_skip > 0 {
                                        if let Some(sp) = src_parent.clone() {
                                            s.send(WorkerEvent::OpDone {
                                                message: message.clone(),
                                                refresh_dir: Some(sp),
                                            });
                                        }
                                    }
                                    s.send(WorkerEvent::OpDone {
                                        message,
                                        refresh_dir: Some(dest_dir.clone()),
                                    });
                                }
                                Ok((code, err)) => s.send(WorkerEvent::OpDone {
                                    message: match crate::i18n::current() {
                                        crate::i18n::Lang::Zh => format!("操作失败（码 {code}）：{}", err.trim()),
                                        crate::i18n::Lang::En => format!("Failed (code {code}): {}", err.trim()),
                                    },
                                    refresh_dir: src_parent,
                                }),
                                Err(e) => s.send(WorkerEvent::OpDone {
                                    message: match crate::i18n::current() {
                                        crate::i18n::Lang::Zh => format!("操作失败：{e}"),
                                        crate::i18n::Lang::En => format!("Failed: {e}"),
                                    },
                                    refresh_dir: src_parent,
                                }),
                            }
                        });
                    }
                    Some(UiCommand::DirectTransfer(spec)) => {
                        let p = PendingXfer::Direct(spec);
                        if active_xfer < MAX_CONCURRENT_XFER {
                            start_xfer(&handle, &sink, &xfer_done_tx, &mut xfer_cancels, &key_tracker, p);
                            active_xfer += 1;
                        } else {
                            pending_xfer.push_back(p);
                        }
                    }
                    Some(UiCommand::UsageQuery {
                        id,
                        kind,
                        cancel,
                        progress,
                    }) => {
                        let is_level = matches!(kind, crate::usage::UsageKind::Level { .. });
                        let is_list = matches!(
                            kind,
                            crate::usage::UsageKind::Names { .. }
                                | crate::usage::UsageKind::Search { .. }
                        );
                        let prev = if is_level {
                            usage_level.take()
                        } else if is_list {
                            usage_list.take()
                        } else {
                            None
                        };
                        if let Some((task, flag)) = prev {
                            flag.store(true, Ordering::Relaxed);
                            task.abort();
                        }
                        let h = handle.clone();
                        let s = sink.clone();
                        let flag = cancel.clone();
                        let task = tokio::spawn(async move {
                            let result = remote_usage(&h, kind, &flag, &progress).await;
                            match result {
                                Ok(body) => {
                                    s.send(WorkerEvent::UsageReady { id, result: Ok(body) });
                                }
                                Err(e) if e.is_empty() || flag.load(Ordering::Relaxed) => {}
                                Err(e) => s.send(WorkerEvent::UsageReady { id, result: Err(e) }),
                            }
                        });
                        if is_level {
                            usage_level = Some((task, cancel));
                        } else if is_list {
                            usage_list = Some((task, cancel));
                        }
                    }
                    // 键盘交互回答仅在认证阶段由 connect() 消费；正常运行期收到则忽略
                    Some(UiCommand::KbdResponse(_)) => {}
                    Some(UiCommand::Disconnect) | None => {
                        let _ = shell.eof().await;
                        crate::connlog::note(&format!(
                            "session ended after {}: closed by user",
                            fmt_session_age(session_started.elapsed())
                        ));
                        sink.send(WorkerEvent::Disconnected(crate::i18n::tr("已断开", "Disconnected").into()));
                        break;
                    }
                }
            }
        }
    }

    // 关标签选了「结束会话并关闭」：kill 任务可能还没跑完。先丢掉 shell 通道——它的队列若被
    // 刷屏塞满，russh 收包任务会卡在往里塞消息上，kill 的回包就进不来；丢掉后那边的发送立即失败、
    // 收包恢复。每个任务自带超时，这里不会无限等。
    drop(shell);
    for t in tmux_kills {
        let _ = t.await;
    }

    for mut slot in [usage_level.take(), usage_list.take()] {
        if let Some((task, flag)) = slot.take() {
            flag.store(true, Ordering::Relaxed);
            task.abort();
        }
    }

    // 连接生命周期末尾清理本次注册的 AI/MCP 反向转发 socket 文件（`handle` 此时尚未被
    // drop，`Disconnect` 分支只 `shell.eof()` + `break`，仍可以再开一条 exec 通道）——
    // 照抄 `TmpKeyGuard`（xfer/direct.rs）"连接末尾再清理一次"的既有模式；失败/连接已经
    // 物理断开都 `let _ =` 吞掉，不阻塞退出。
    // 反向转发注册在独立任务里异步完成；若本次连接在它注册完成之前就结束，直接 take 槽位会
    // 读到 None → 漏清理，随后任务才把 socket 注册上去，就永久遗留（只能靠下次连接时的 24h
    // 兜底清理）。这里先给注册任务一个短暂收尾窗口（注册可能卡在 streamlocal_forward，故带
    // 超时、不无限等），让它有机会把 remote_path 落进槽位，再 take 清理。
    if let Some(task) = mcp_forward_task {
        // 等注册尝试落地（成功则路径已进槽位），最多 3 秒；到点或提前完成后停掉 keepalive
        // 心跳并等待任务真正退出，杜绝旧任务在 teardown 之后才写入/覆写本会话密钥。
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), reg_done_rx).await;
        task.abort();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), task).await;
    }
    // 先关闭 mcp_forward_path 拒绝新连入，再按当前 worker 的密钥精确撤销（不误伤重连后新 worker 密钥）。
    let forward_cleanup = mcp_forward_path.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(k) = mcp_session_key.lock().unwrap_or_else(|e| e.into_inner()).take() {
        crate::app::unregister_session_mcp_key(session_uid, &k);
    }
    if let Some(remote_path) = forward_cleanup {
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            mcp_session::unregister(&handle, &remote_path),
        )
        .await;
    }
    for (_, mut c) in xfer_cancels {
        c.flag.store(true, Ordering::Relaxed);
        if let Some(stop) = c.stop.take() {
            let _ = stop.send(());
        }
    }
    for (c, stop) in direct_relay_cancels {
        c.store(true, Ordering::Relaxed);
        let _ = stop.send(());
    }
    // 给被取消的传输任务一个让出调度片触发 TmpKeyGuard 清理，再仅等待本会话的临时私钥清理归零。
    tokio::task::yield_now().await;
    key_tracker.wait_zero(std::time::Duration::from_secs(6)).await;
    for (_, task) in forwards {
        task.abort();
    }
    probe_task.abort();
    // 显式断开底层 SSH 连接：避免已建立的 -L/-D 转发连接任务长期持住 Arc<Handle> 令连接与隧道残留。
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        handle.disconnect(russh::Disconnect::ByApplication, "", "en"),
    )
    .await;
}
async fn remote_usage(
    handle: &russh::client::Handle<ClientHandler>,
    kind: crate::usage::UsageKind,
    cancel: &AtomicBool,
    progress: &AtomicU64,
) -> Result<crate::usage::UsageBody, String> {
    use crate::usage::{UsageBody, UsageKind};
    // Level 的输出量由远端目录大小决定（du -a 打整棵树），必须流式解析：
    // 全量缓冲会在大树上撞 64 MiB 上限直接报错，流式则超限降级为「不完整」，
    // 且取消旗标随读随查，关掉窗口远端的 du 马上就停，不会白跑。
    if let UsageKind::Level { path } = &kind {
        crate::usage::path_ok(path)?;
        let cmd = format!("sh -c {}", sh_quote(&crate::usage::remote_level_cmd(path)));
        let mut parser = crate::usage::LevelParser::new(path);
        let end = exec_stream(
            handle,
            &cmd,
            crate::usage::LEVEL_STREAM_CAP,
            Some(cancel),
            Some("du: "),
            |line| {
                // 每行一个目录项，行数就是进度。
                progress.fetch_add(1, Ordering::Relaxed);
                parser.feed(line);
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        if end.cancelled {
            return Err(String::new());
        }
        let rep = parser.finish(end.err_lines, end.capped)?;
        return Ok(UsageBody::Level(rep));
    }
    let raw_cmd = match &kind {
        UsageKind::Mounts => crate::usage::remote_mounts_cmd().to_string(),
        UsageKind::Level { .. } => unreachable!(),
        UsageKind::Names { path } => {
            crate::usage::path_ok(path)?;
            crate::usage::remote_names_cmd(path)
        }
        UsageKind::Search { path, needle } => {
            crate::usage::path_ok(path)?;
            let needle = crate::usage::needle_ok(needle)?;
            crate::usage::remote_search_cmd(path, &needle)
        }
    };
    let cmd = format!("sh -c {}", sh_quote(&raw_cmd));
    // 用可取消的 exec_stream 执行 Search/Names/Mounts，关窗/清搜索/切目录时立刻停掉远端 find。
    let mut text = String::new();
    let end = exec_stream(
        handle,
        &cmd,
        8 * 1024 * 1024,
        Some(cancel),
        None,
        |line| {
            progress.fetch_add(1, Ordering::Relaxed);
            text.push_str(line);
            text.push('\n');
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    if end.cancelled {
        return Err(String::new());
    }
    match kind {
        UsageKind::Mounts => Ok(UsageBody::Mounts(crate::usage::parse_df(&text))),
        UsageKind::Level { .. } => unreachable!(),
        UsageKind::Names { path } => {
            // 远端 find 没有 GNU -printf（macOS/BSD/BusyBox）时命令打了标记。
            // 不查这个标记，非空目录会被误显示成「这个目录是空的」。
            if text
                .lines()
                .any(|l| l.trim() == crate::usage::NAMES_UNSUPPORTED_MARK)
            {
                return Err(crate::i18n::tr(
                    "无法列出这个目录（远端需要 GNU find）",
                    "Could not list this directory (remote needs GNU find)",
                )
                .into());
            }
            // 读不了的目录不能显示成「空目录」：命令里单独判断过，这里照实说。
            if text
                .lines()
                .any(|l| l.trim() == crate::usage::NAMES_DENIED_MARK)
            {
                return Err(crate::i18n::tr(
                    "没有权限读取这个目录",
                    "Permission denied reading this folder",
                )
                .into());
            }
            if text
                .lines()
                .any(|l| l.trim() == crate::usage::NAMES_NOTDIR_MARK)
            {
                return Err(crate::i18n::tr(
                    "这个路径不存在，或者不是目录",
                    "This path does not exist or is not a folder",
                )
                .into());
            }
            Ok(UsageBody::Names(crate::usage::parse_names(&path, &text)))
        }
        UsageKind::Search { path, needle } => {
            if text
                .lines()
                .any(|l| l.trim() == crate::usage::NAMES_UNSUPPORTED_MARK)
            {
                return Err(crate::i18n::tr(
                    "无法搜索这个目录（远端需要 GNU find）",
                    "Could not search this directory (remote needs GNU find)",
                )
                .into());
            }
            Ok(crate::usage::parse_search(&path, &needle, &text))
        }
    }
}

/// POSIX 单引号转义，用于把路径安全嵌入 shell 命令。
pub(super) fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// shell 通道是怎么结束的：决定拿不到断线原因时的兜底说法。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellEnd {
    /// 收到 Eof/Close：对端（sshd）按协议关了通道。
    Closed,
    /// 通道直接没了（`wait()` 返回 None）：底层连接已断。
    Dropped,
    /// 往通道写按键失败。
    WriteFailed,
}

/// 断线提示：有 russh 交出的真实原因就用它，否则按结束方式给原来的说法。
fn end_message(reason: Option<&str>, kind: ShellEnd) -> String {
    if let Some(r) = reason {
        return format!("{}{r}", crate::i18n::tr("连接断开：", "Disconnected: "));
    }
    match kind {
        ShellEnd::Closed => crate::i18n::tr("远程关闭了会话", "Remote closed the session"),
        ShellEnd::Dropped => crate::i18n::tr("连接中断（原因未知）", "Connection lost (unknown reason)"),
        ShellEnd::WriteFailed => crate::i18n::tr("写入通道失败", "Channel write failed"),
    }
    .to_string()
}

/// 等 russh 的 `disconnected` 回调把原因写进槽。shell 通道关闭与回调的先后没有保证
/// （russh 先关 socket 再回调，关 socket 失败时回调甚至不会发生），所以最多等 500ms，
/// 等不到就交给 [`end_message`] 的兜底说法。
async fn wait_disconnect_reason(slot: &DisconnectSlot) -> Option<String> {
    for _ in 0..10 {
        if let Some(r) = slot.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Some(r);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

/// 会话结束写一行 connect.log：存活时长 + 原因。排查「每天断几次、断在哪」全靠它。
fn note_session_end(started: std::time::Instant, reason: Option<&str>, shell_exited: bool) {
    let why = match (reason, shell_exited) {
        (Some(r), _) => r.to_string(),
        (None, true) => "shell exited".to_string(),
        (None, false) => "channel closed, no reason from ssh layer".to_string(),
    };
    crate::connlog::note(&format!(
        "session ended after {}: {why}",
        fmt_session_age(started.elapsed())
    ));
}

/// `42s` / `3m05s` / `2h07m`。
fn fmt_session_age(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, s % 3600 / 60)
    }
}

/// 通道消息来源：生产中是 shell 通道，测试里是预置队列。
trait MsgSource {
    async fn next_msg(&mut self) -> Option<ChannelMsg>;
}

impl MsgSource for russh::Channel<russh::client::Msg> {
    async fn next_msg(&mut self) -> Option<ChannelMsg> {
        self.wait().await
    }
}

/// 收到 EOF 后再等最多 `limit` 看有没有 exit-status。
///
/// SSH 协议不规定 EOF 与 exit-status 的先后；tmux 会话被结束时 sshd 实测先发 EOF。
/// 漏掉退出码会被当成断线去自动重连，`new-session -A` 又把刚结束的会话建回来。
/// 收到 Close / 通道没了 / 超时都不再等。
async fn exit_status_after_eof(src: &mut impl MsgSource, limit: Duration) -> Option<u32> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        match tokio::time::timeout_at(deadline, src.next_msg()).await {
            Ok(Some(ChannelMsg::ExitStatus { exit_status })) => return Some(exit_status),
            Ok(Some(ChannelMsg::Close)) | Ok(None) | Err(_) => return None,
            Ok(Some(_)) => {}
        }
    }
}

#[cfg(test)]
mod end_message_tests {
    use super::{end_message, ShellEnd};

    mod after_eof {
        use super::super::{exit_status_after_eof, MsgSource};
        use russh::ChannelMsg;
        use std::collections::VecDeque;
        use std::time::Duration;

        /// 预置消息；取完后 `hang=true` 表示通道一直不来消息（模拟服务端不再发），否则返回 None。
        struct Q(VecDeque<ChannelMsg>, bool);
        impl MsgSource for Q {
            async fn next_msg(&mut self) -> Option<ChannelMsg> {
                match self.0.pop_front() {
                    Some(m) => Some(m),
                    None if self.1 => std::future::pending().await,
                    None => None,
                }
            }
        }
        const LIMIT: Duration = Duration::from_millis(200);

        #[tokio::test]
        async fn exit_status_after_eof_is_caught() {
            let mut q = Q(VecDeque::from([ChannelMsg::ExitStatus { exit_status: 0 }, ChannelMsg::Close]), false);
            assert_eq!(exit_status_after_eof(&mut q, LIMIT).await, Some(0));
        }

        #[tokio::test]
        async fn close_without_exit_status() {
            let mut q = Q(VecDeque::from([ChannelMsg::Close, ChannelMsg::ExitStatus { exit_status: 3 }]), false);
            assert_eq!(exit_status_after_eof(&mut q, LIMIT).await, None);
        }

        #[tokio::test]
        async fn channel_gone() {
            let mut q = Q(VecDeque::new(), false);
            assert_eq!(exit_status_after_eof(&mut q, LIMIT).await, None);
        }

        #[tokio::test]
        async fn gives_up_after_limit() {
            let mut q = Q(VecDeque::new(), true);
            let t = std::time::Instant::now();
            assert_eq!(exit_status_after_eof(&mut q, LIMIT).await, None);
            assert!(t.elapsed() < Duration::from_secs(2));
        }

        #[tokio::test]
        async fn skips_other_messages() {
            let mut q = Q(
                VecDeque::from([ChannelMsg::WindowAdjusted { new_size: 1 }, ChannelMsg::ExitStatus { exit_status: 1 }]),
                true,
            );
            assert_eq!(exit_status_after_eof(&mut q, LIMIT).await, Some(1));
        }
    }

    #[test]
    fn reason_wins_over_fallback() {
        let s = end_message(Some("心跳超时：约 120 秒未收到服务器任何数据"), ShellEnd::Closed);
        assert_eq!(s, "连接断开：心跳超时：约 120 秒未收到服务器任何数据");
    }

    #[test]
    fn closed_without_reason_keeps_old_text() {
        assert_eq!(end_message(None, ShellEnd::Closed), "远程关闭了会话");
    }

    #[test]
    fn dropped_without_reason_is_unknown() {
        assert_eq!(end_message(None, ShellEnd::Dropped), "连接中断（原因未知）");
    }

    #[test]
    fn write_failure_without_reason() {
        assert_eq!(end_message(None, ShellEnd::WriteFailed), "写入通道失败");
    }

    #[test]
    fn fmt_session_age_compact() {
        use std::time::Duration;
        assert_eq!(super::fmt_session_age(Duration::from_secs(42)), "42s");
        assert_eq!(super::fmt_session_age(Duration::from_secs(3 * 60 + 5)), "3m05s");
        assert_eq!(super::fmt_session_age(Duration::from_secs(2 * 3600 + 7 * 60)), "2h07m");
    }
}

#[cfg(test)]
mod tests {
    use super::sh_quote;

    #[test]
    fn sh_quote_escapes_single_quotes() {
        assert_eq!(sh_quote("plain"), "'plain'");
        assert_eq!(sh_quote("a'b"), "'a'\\''b'");
        assert_eq!(sh_quote(""), "''");
    }

    #[test]
    fn pdfinfo_pages_parse() {
        let sample = "Title: x
Pages:  12
Encrypted: no
";
        let pages = sample
            .lines()
            .find_map(|l| l.strip_prefix("Pages:"))
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(0);
        assert_eq!(pages, 12);
    }

    #[test]
    fn full_event_queue_keeps_terminal_data() {
        use std::sync::mpsc;
        use std::time::Duration;

        use super::UiSink;
        use crate::proto::WorkerEvent;

        let (tx, rx) = mpsc::sync_channel::<WorkerEvent>(1);
        let (sys_tx, _sys_rx) = tokio::sync::watch::channel(None);
        let sink = UiSink::new(tx, egui::Context::default(), std::sync::Arc::new(sys_tx));

        sink.send(WorkerEvent::TerminalData(b"keep-me".to_vec()));
        // 队列已满：再发一条必须阻塞到有人取走，不能静默丢掉。
        let producer = std::thread::spawn(move || {
            sink.send(WorkerEvent::TerminalData(b"also-kept".to_vec()));
        });

        std::thread::sleep(Duration::from_millis(50));
        assert!(
            !producer.is_finished(),
            "队列满时应阻塞等待空位，而不是把终端数据丢掉后立刻返回"
        );

        let first = rx.recv_timeout(Duration::from_secs(1)).expect("第一条");
        assert!(matches!(first, WorkerEvent::TerminalData(b) if b == b"keep-me"));
        let second = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("第二条应被保留");
        assert!(matches!(second, WorkerEvent::TerminalData(b) if b == b"also-kept"));
        producer.join().expect("producer");
    }

    #[tokio::test]
    async fn write_tail_prune_drops_closed_entries_without_panicking() {
        let mut tails = std::collections::HashMap::new();
        // 写入超过 256 个不同路径并立即结束，触发清理分支
        for i in 0..300 {
            let path = format!("/tmp/file-{i}.txt");
            let (prev, tx) = super::enqueue_write_tail(&mut tails, &path);
            assert!(prev.is_none());
            drop(tx);
        }
        // 已完成的旧条目应被清理掉，不会保留已消费的 Receiver
        assert!(
            tails.len() <= 257,
            "已完成的写尾条目未被清理：len={}",
            tails.len()
        );
        // 再次写入早期路径并 await prev：若旧 Receiver 曾被错误保留且已 try_recv，这里会 panic
        for i in 0..300 {
            let path = format!("/tmp/file-{i}.txt");
            let (prev, tx) = super::enqueue_write_tail(&mut tails, &path);
            if let Some(p) = prev {
                let _ = p.await;
            }
            drop(tx);
        }
    }

    #[tokio::test]
    async fn write_tail_preserves_in_flight_fifo_order_across_prune() {
        let mut tails = std::collections::HashMap::new();
        let (p0, tx0) = super::enqueue_write_tail(&mut tails, "/tmp/hot.txt");
        assert!(p0.is_none());
        // 制造 >256 个已完成路径触发清理，但 /tmp/hot.txt 仍在途（tx0 未 drop）
        for i in 0..270 {
            let (_p, tx) = super::enqueue_write_tail(&mut tails, &format!("/tmp/other-{i}.txt"));
            drop(tx);
        }
        let (p1, tx1) = super::enqueue_write_tail(&mut tails, "/tmp/hot.txt");
        let p1 = p1.expect("在途写入的尾端必须保留");
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_c = done.clone();
        let waiter = tokio::spawn(async move {
            let _ = p1.await;
            done_c.store(true, std::sync::atomic::Ordering::SeqCst);
            drop(tx1);
        });
        tokio::task::yield_now().await;
        assert!(
            !done.load(std::sync::atomic::Ordering::SeqCst),
            "第二次写入不得抢在第一次之前开始"
        );
        drop(tx0);
        waiter.await.expect("waiter");
        assert!(done.load(std::sync::atomic::Ordering::SeqCst));
    }
}

/// 为按路径串行化的 `WriteFile` 分配本次写入的尾端信号，并返回上一笔在途写入的完成接收端。
///
/// 清理超过 256 项的历史键时，只保留仍处于 `TryRecvError::Empty`（尚在途）的条目；
/// `Err(TryRecvError::Closed)` 表示上一笔写入已结束（tx 已 drop），必须清除——
/// 若误用 `rx.try_recv().is_err()` 会把已消费的 `Closed` 接收端留在表里，下次 `prev.await` 直接 panic。
pub(crate) fn enqueue_write_tail(
    write_tails: &mut std::collections::HashMap<String, tokio::sync::oneshot::Receiver<()>>,
    path: &str,
) -> (
    Option<tokio::sync::oneshot::Receiver<()>>,
    tokio::sync::oneshot::Sender<()>,
) {
    if write_tails.len() > 256 {
        write_tails.retain(|_, rx| {
            matches!(
                rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            )
        });
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let prev = write_tails.insert(path.to_string(), rx);
    (prev, tx)
}

/// 退化成原地覆盖写成功后的提示。`⚠` 前缀让主窗口弹 toast——「保存并关闭」时标签马上关掉，
/// 编辑器状态栏上的那条提示用户看不到。
pub(crate) fn in_place_notice(path: &str) -> String {
    match crate::i18n::current() {
        crate::i18n::Lang::Zh => format!("⚠ 目录不可写，已直接覆盖写入（非原子）：{path}"),
        crate::i18n::Lang::En => {
            format!("⚠ Directory not writable — saved by overwriting in place (not atomic): {path}")
        }
    }
}
