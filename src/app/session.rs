use tokio::sync::mpsc::UnboundedSender;

use super::{lock_mutex, pending, App, ForwardEntry, KbdPrompt, Transfer};
use crate::proto::{ConnectConfig, UiCommand, WorkerEvent};
use crate::ssh::{self, UiSink};
use crate::terminal::Terminal;
use crate::ui::file_panel::FilePanelState;
use crate::ui::sidebar::NetHistory;

/// 单个 SSH 会话的前台状态。
pub(super) struct Session {
    /// 稳定唯一 id（用于标签滑动动画在重排后仍追踪同一标签）
    pub(super) uid: u64,
    pub(super) title: String,
    /// 悬停提示（user@host，用于标签去掉 IP 后的消歧）
    pub(super) tip: String,
    pub(super) cmd_tx: UnboundedSender<UiCommand>,
    pub(super) evt_rx: std::sync::mpsc::Receiver<WorkerEvent>,
    /// 系统信息快照（独立 watch 通道，只保留最新一份，见 `UiSink::send_sysinfo`）
    pub(super) sysinfo_rx: tokio::sync::watch::Receiver<Option<crate::proto::SysInfo>>,
    pub(super) connected: bool,
    pub(super) status: String,
    pub(super) terminal: Terminal,
    pub(super) sysinfo: Option<crate::proto::SysInfo>,
    pub(super) net_hist: NetHistory,
    pub(super) files: FilePanelState,
    pub(super) last_size: (u16, u16),
    pub(super) initialized: bool,
    pub(super) transfers: Vec<Transfer>,
    pub(super) next_xfer: u64,
    /// 侧栏网络监控选中的网卡（空 = 全部）
    pub(super) selected_nic: String,
    /// 进程列表是否按内存排序（false = 按 CPU）
    pub(super) proc_sort_mem: bool,
    /// worker 事件缓冲（打开/保存/PDF/图片等），由 App 帧循环 drain
    pub(super) pending: pending::SessionPending,
    /// 向 worker 回复"是否信任未知主机"
    pub(super) hostkey_tx: UnboundedSender<bool>,
    /// 待确认的主机（host, 指纹, 是否为密钥变更）
    pub(super) pending_hostkey: Option<(String, String, bool)>,
    /// 待回答的键盘交互认证提示（None = 无）
    pub(super) kbd_prompt: Option<KbdPrompt>,
    /// 端口转发列表
    pub(super) forwards: Vec<ForwardEntry>,
    pub(super) next_forward: u64,
    /// 进程详情返回（pid, cmd, cwd, exe），由 App 取用后清空
    pub(super) proc_detail: Option<(u32, String, String, String)>,
    /// 连接配置（用于断线重连）
    pub(super) cfg: ConnectConfig,
    /// 是否曾成功连接（仅对掉线的会话自动重连，避免错误配置死循环）
    pub(super) was_connected: bool,
    /// 计划在此刻自动重连
    pub(super) reconnect_at: Option<std::time::Instant>,
    /// 已自动重连次数
    pub(super) reconnect_tries: u32,
    /// 远端/本机 shell 已发过 `ShellExited`（用户敲 `exit` 等）。随后的 Disconnected
    /// 不得触发自动重连——否则关不掉会话（最多 5 次、~60s）。
    pub(super) shell_exited: bool,
    /// 断线且不会再自动重连（敲了 exit、自动重连用完、从没连上过）。自动隧道据此改派持有者。
    pub(super) stopped: bool,
    /// 由 OSC 7 记录的终端工作目录（断线重连后用于 cd 恢复）
    pub(super) last_cwd: String,
    /// 重连后待恢复 cwd
    pub(super) restore_cwd: bool,
    /// 「等 shell 闲下来再 cd 回去」的截止时刻。到点还没等到闲置窗口就放弃——不能让这个
    /// 意图无限期挂着，几分钟后突然往用户的 shell 里敲一行 `cd`。见 `cwd_restore_decision`。
    pub(super) restore_cwd_until: Option<std::time::Instant>,
    /// 待弹出「注入 OSC 7」确认框（右键功能在无 cwd 时触发）
    pub(super) osc7_confirm: bool,
    /// 已注入、等下个提示符上报 cwd 后把文件区跳过去
    pub(super) osc7_pending_reveal: bool,
    /// 「在终端打开当前目录」忙碌拦截的强制窗口：首次点击若终端疑似在跑任务则 toast 拦截，
    /// 在此刻之前再次点击视为用户确认、强制注入 cd（应对任务已停但判定信号未消失的误拦）
    pub(super) cd_force_until: Option<std::time::Instant>,
    /// 这个会话的登录 shell 是否已登记为「属于这台 iShell」（服务器/本机上有它的会话文件，见
    /// `ssh/mcp_session.rs`）。重连换 worker 时复位，等新 worker 重新登记。
    pub(super) mcp_bound: bool,
    /// AI 专用会话是否已注入 `ai_session_snippet`（OSC 7 cwd 上报 + shell 集成 OSC 133）。
    /// 用户会话的 OSC 7 走 consent 弹窗、不经此标记。没注入的后果有两条：list_sessions 的
    /// cwd 恒为 null（AI 只能跑 pwd 猜目录），且命令完成检测只能退回脆弱的哨兵办法
    /// （见 `terminal::CaptureMode`）。断线重连后远端是新 shell，Connected 时复位以便重注。
    pub(super) osc7_injected: bool,
    /// 远端是否支持 /proc 系统监控（None=尚未探测；false 时侧栏提示并跳过杀进程等）
    pub(super) monitor_ok: Option<bool>,
    /// AI/MCP 控制通道正在等待完成的一次命令运行（同一会话同一时刻只允许一条）
    pub(super) pending_ai_run: Option<super::PendingAiRun>,
    /// 「粘贴图片」正在上传的传输 id → 传完要打进终端的**远端路径**。
    /// 见 [`Session::paste_image`]。
    pub(super) pending_paste_image: std::collections::HashMap<u64, String>,
    /// 是否由 AI 通过 `open_session` 新开（只读：用户键盘输入不会发给这个会话，只能看不能敲）
    pub(super) ai_owned: bool,
    /// 开启它的 AI 的**进程标识**（请求里的 `actor`，代理进程启动时生成的随机串）：落实
    /// 「窗口归开它的那个 AI 专用」——写入类请求的 actor 与这里不符，就按「动别人/用户的
    /// 会话」走弹窗授权。旧代理开的窗口为 `None`（旧版共享池行为，任何 AI 都能写）。
    pub(super) ai_owner: Option<String>,
    /// 开启它的 AI 的可读来源标签（请求里的 `origin` 快照，如 `e5-1 (ishell-mcp pid 42)`），
    /// 标签页 hover 提示用。`ai_owned=false` 时为 `None`。
    pub(super) ai_owner_label: Option<String>,
    /// 拉起这次 `open_session` 的那个终端会话。有值时这个会话不单独占标签，折进父会话的标签里。
    /// 父会话自己也可能是 AI 开的，标签条显示时再往上走到用户的那个标签。
    pub(super) parent_uid: Option<u64>,
    /// 用户右键这个标签选的颜色。只挂在这张标签上：断线重连还在，关掉就没了。
    /// 折进去的 AI 窗口没有自己的标签，颜色记在根会话上。
    pub(super) tab_color: Option<super::tab_color::TabColor>,
    /// AI/MCP 控制通道正在等待完成的文件读写（write_file/read_file/copy_to_remote/
    /// copy_from_remote/copy_between_sessions）。允许同一会话同时挂多个——SFTP 天然支持
    /// 并发，worker 侧也已有 `MAX_CONCURRENT_XFER` 并发+排队，所以这里放成一个列表让 AI
    /// 能一次并行发起多文件传输；用 `op_id` 区分各条，上限见 `MAX_CONCURRENT_FILE_OPS`。
    pub(super) pending_file_ops: Vec<super::PendingAiFileOp>,
    /// 最近因超时被清理的文件操作 id（"墓碑"）：worker 侧的 SFTP 操作本身没法取消，超时后
    /// 姗姗来迟的真实完成事件如果落到这里，必须直接丢弃——不能因为 pending_file_op 已经是
    /// None 就被误当成"普通编辑器操作"路由过去（可能凭空建一个用户没开过的编辑器标签，
    /// 或者把无关标签的保存状态搅乱）。有界环形缓冲，避免无限增长。
    pub(super) file_op_tombstones: std::collections::VecDeque<u64>,
}

/// 传输的重发规格（断线重连/手动重试时据此重新发起，底层自动续传）。
#[derive(Clone)]
pub(super) enum XferSpec {
    Download {
        remote: String,
        local: String,
        policy: crate::proto::ConflictPolicy,
    },
    Upload {
        local: String,
        remote_dir: String,
        /// `TransferStart` 收到冲突消解后的最终远端名时锁定，重连/重试直接续传到同一目标
        remote_name: Option<String>,
        policy: crate::proto::ConflictPolicy,
    },
}

/// 把一个路径变成可以直接打进 shell 的一个词。**不需要引号时原样返回**——绝大多数远端路径
/// 都是干净的，无谓加引号只会让用户看着别扭。
///
/// `windows_style`：目标 shell 是 cmd/PowerShell（只有「本机」会话且 iShell 跑在 Windows 上
/// 才成立）。那两个 shell 不认 POSIX 的单引号转义，用双引号；而 Windows 路径里不可能出现
/// `"`（文件名非法字符），所以双引号里不需要再转义什么。
pub(super) fn quote_shell_arg(path: &str, windows_style: bool) -> String {
    let safe_extra = if windows_style {
        "/._-:\\~+=,@"
    } else {
        "/._-:+=,@"
    };
    let needs = path.is_empty()
        || (!windows_style && path.starts_with('~'))
        || path
            .chars()
            .any(|c| !(c.is_alphanumeric() || safe_extra.contains(c)));
    if !needs {
        return path.to_string();
    }
    if windows_style {
        format!("\"{}\"", path.replace('"', ""))
    } else {
        // POSIX：单引号里除了单引号本身什么都不用转义
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

/// 部署 MCP 代理成功后打进终端、等用户回车的注册命令。路径必须经过 [`quote_shell_arg`]：
/// `deploy_mcp_agent` 只拒绝含单引号的家目录，含空格/`$`/反引号的 home 不引就会被截断或注入。
pub(super) fn mcp_register_cmd(path: &str) -> String {
    format!(
        "claude mcp add ishell -s user -- {}",
        quote_shell_arg(path, false)
    )
}

/// 恢复工作目录这一步该怎么走。
///
/// 抽成纯函数是因为这里唯一容易写错的是**放弃的条件**：意图挂着不放，就会在几分钟后突然
/// 往用户的 shell 里敲一行 `cd`。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum CwdRestore {
    /// 还没等到安全窗口，下一帧再看。
    Wait,
    /// 现在可以注入。
    Inject,
    /// 放弃：用户已经自己动手了，或者等太久了。
    GiveUp,
}

/// - `never_typed`：本次连接以来用户一个键都没敲过。敲过就说明他已经在用这个 shell 了，
///   此时替他 `cd` 只会打断他——直接放弃，别再等。
/// - `idle`：终端不忙、远端输出与用户输入都静止了一段时间（与其它「替用户敲键盘」的注入同一套判据）。
/// - `expired`：等过了截止时刻。
///
/// **`expired` 判在 `idle` 前面，过期一律放弃。** 求值由 `App::advance_auto_injections` 每帧
/// 驱动（与标签页无关），正常情况下到点那一帧就会看见「已过期」。但空闲窗口是按需重绘的，
/// 「每帧」并不等于「一定有帧」——真漏掉一段之后再恰好闲下来，就成了十分钟后往用户的
/// shell 里补一行 `cd`，正是加截止时刻要防的事。所以这里按过期优先判，不依赖调用方的节奏。
pub(super) fn cwd_restore_decision(never_typed: bool, idle: bool, expired: bool) -> CwdRestore {
    if !never_typed {
        return CwdRestore::GiveUp;
    }
    if expired {
        return CwdRestore::GiveUp;
    }
    if idle {
        return CwdRestore::Inject;
    }
    CwdRestore::Wait
}

/// 「恢复 cwd 的意图是否已过期」。
///
/// 抽出来是因为这里有个**反直觉的边界**：`until` 为 `None` 表示截止时刻**还没武装**，
/// 不是「已经过期」。`do_reconnect` 先置 `restore_cwd = true` 而把 `restore_cwd_until`
/// 留在 `None`，要到 `WorkerEvent::Connected` 才武装它——用 `is_none_or` 写这一句，
/// 重连窗口里的每一帧都会算出「已过期」，意图当场就被丢掉，功能一次都不会触发。
pub(super) fn cwd_restore_expired(
    until: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    until.is_some_and(|t| now >= t)
}

/// 断线后是否安排自动重连。抽成纯函数便于钉死「exit 抑制重连」等边界。
pub(super) fn should_auto_reconnect(
    was_connected: bool,
    is_local: bool,
    shell_exited: bool,
    reconnect_tries: u32,
) -> bool {
    const MAX_TRIES: u32 = 5;
    was_connected && !is_local && !shell_exited && reconnect_tries < MAX_TRIES
}

/// 「现在往这个 shell 里替用户敲一行东西安全吗」——「提示符几乎确定闲着」的那套判据。
///
/// **抽成自由函数是为了它能被测。** `Session` 在测试里造不出来（要 worker 线程、若干通道、
/// 一份连接配置），而这道闸门最容易写错的恰恰是它在**初始状态**下的取值——见
/// `injection_gate_tests`。
///
/// `ai_busy`：本会话有挂起的 AI 命令，或终端正武装着哨兵捕获。此时注入会用 `expect_echo`
/// 覆盖掉哨兵的吞除状态，打断正在进行的 `run_command`。
/// 终端侧的静止判据（不含「用户敲没敲过键」）：不 busy、输出/输入/我们自己上一次注入
/// 都静止满 `quiet`。`injection_allowed` 与「跳过原因诊断」共用这一套，判据只此一份。
fn terminal_idle(t: &Terminal, quiet: std::time::Duration) -> bool {
    !t.appears_busy()
        && t.output_idle_for(quiet)
        && t.input_idle_for(quiet)
        // 距我们自己上一次替用户敲键盘也要满 quiet：两次注入挨太近，提示符上一片注入
        // 痕迹（覆写问题本身已由吞除队列的排队语义解决，这里隔开的是观感与注入节奏）。
        // 见 `Terminal::injection_idle_for`。
        && t.injection_idle_for(quiet)
}

fn injection_allowed(
    connected: bool,
    ai_owned: bool,
    ai_busy: bool,
    t: &Terminal,
    quiet: std::time::Duration,
) -> bool {
    connected
        && !ai_owned
        && !ai_busy
        && terminal_idle(t, quiet)
        // **本次连接以来用户一个键都没敲过。** 这是安全边界而非优化：其余信号分不清
        // 「shell 闲在提示符上」和「某个程序正阻塞在 stdin」，而 sudo/ssh 的密码提示符
        // 恰好也是安静不动的。详见 `Terminal::never_typed`。
        //
        // 它此前不在这道闸门里，而是抄在每个调用点上——**而本函数的注释同时在警告「判据
        // 分成两份迟早会漂移」**。也就是说它当时已经是两份了，只是还没漂。收进来。
        && t.never_typed()
}

/// AI 专用会话的注入闸门——`frame.rs` 的 OSC 7 cwd 上报片段自动注入用。抽成自由函数
/// 的理由与 `injection_allowed` 相同：`Session` 在测试里造不出来。
///
/// 与 `injection_allowed` 的两处刻意差别：
///
/// - **不排斥 `ai_owned`**：这道闸门存在的目的就是往 AI 会话里注入；
/// - **不要求 `never_typed`**：AI 会话的键盘输入虽不转发（`layout_body` 丢弃字节），
///   但 `collect_input` 依旧会记 `last_input_at`——用户随手按一个键，never_typed 就在
///   本次连接内永久为假，注入永远轮不到。而「有人正对着密码提示符打字」这条安全边界对
///   AI 会话不成立：字节根本不送达远端，被吃掉的不是任何人的输入。
///
/// 保留的判据：`connected`（断线不注）、`ai_busy`（有挂起的 AI 命令/哨兵捕获时不注——
/// 注入行会打进正在运行的命令的终端：污染它的捕获输出、或被前台程序当输入吃掉）、
/// `terminal_idle`（没见过提示符 / 还在动 / 我们自己刚注过，都不注）。
///
/// 残余风险（可接受，写在这里防漂移）：AI 用 send_input 起过 sudo/ssh 这类阻塞在 stdin
/// 的程序时，静止判据分不清「shell 闲在提示符上」和「密码提示符」——注入行会被当密码
/// 吃掉、注入标记却已置位。注入每连接只做一次（`osc7_injected`），且通常发生在会话刚
/// 连上、AI 还没来得及做交互操作的空档；真撞上重新连接即可重注。
fn ai_injection_allowed(
    connected: bool,
    ai_busy: bool,
    t: &Terminal,
    quiet: std::time::Duration,
) -> bool {
    connected && !ai_busy && terminal_idle(t, quiet)
}

impl Session {
    /// 见 [`injection_allowed`]。与其它「替用户敲键盘」的自动注入共用同一道闸门**是有意的**：
    /// 两处干的是同一件事（程序替用户敲键盘），判据分成两份迟早会漂移，而漂移的后果是
    /// 往某个正在等输入的程序（sudo/ssh 的密码提示符）里打字。
    pub(super) fn shell_idle_for_injection(&self) -> bool {
        const QUIET: std::time::Duration = std::time::Duration::from_secs(2);
        injection_allowed(
            self.connected,
            self.ai_owned,
            self.pending_ai_run.is_some() || self.terminal.ai_capture_pending(),
            &self.terminal,
            QUIET,
        )
    }

    /// 见 [`ai_injection_allowed`]。供 `frame.rs` 的 AI 会话 OSC 7 自动注入使用——
    /// **不要改用 `shell_idle_for_injection`**：那道闸门的 `!ai_owned` 与 `never_typed`
    /// 是为用户 shell 设计的，对 AI 会话恒假，注入会永远不发生（回归测试钉在
    /// `injection_gate_tests::ai_gate_opens_for_idle_ai_sessions`）。
    pub(super) fn ai_shell_idle_for_injection(&self) -> bool {
        const QUIET: std::time::Duration = std::time::Duration::from_secs(2);
        ai_injection_allowed(
            self.connected,
            self.pending_ai_run.is_some() || self.terminal.ai_capture_pending(),
            &self.terminal,
            QUIET,
        )
    }

    /// 用户往终端里粘了一张图（Ctrl+V / 右键粘贴，剪贴板里是图片而不是文本）。
    ///
    /// 终端协议里没有「贴一张图」这回事，字节流塞不进去。能落地的做法只有一条：把图片
    /// **变成一个文件**，再把**路径**打进终端——Claude Code / Codex 这类 AI CLI 认路径，
    /// 会自己去读那个文件。
    ///
    /// 为什么必须走「上传」而不能只给本机路径：用户的 AI CLI 常常跑在**远端**服务器上
    /// （经 iShell 的 SSH 会话），远端进程既读不到本机的 `/tmp`，也读不到本机剪贴板——
    /// 这正是「Ctrl+V 贴图在 iShell 里没反应」的深层原因，光把按键透传过去也解决不了。
    /// 落到远端 `/tmp` 而不是家目录或当前目录：`/tmp` 一定存在、一定可写，不用先 mkdir，
    /// 也不会往用户正在干活的目录里丢文件。
    pub(super) fn paste_image(&mut self, png: Vec<u8>) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let name = format!("ishell-paste-{stamp}.png");
        let local = std::env::temp_dir().join(&name);
        // 截图很可能带敏感内容，别让同机的其他账号顺手看到（默认 umask 通常是 644）。
        if let Err(e) = std::fs::write(&local, &png).and_then(|()| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o600))?;
            }
            Ok(())
        }) {
            self.status = match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!("粘贴的图片写入本地临时文件失败：{e}"),
                crate::i18n::Lang::En => format!("Could not save the pasted image locally: {e}"),
            };
            return;
        }
        let local = local.to_string_lossy().into_owned();
        // 本机会话：进程就在这台机器上，直接给本地路径，不用上传。
        if self.cfg.is_local() {
            self.type_pasted_path(&local);
            return;
        }
        let remote = format!("/tmp/{name}");
        let id = self.next_xfer;
        self.next_xfer += 1;
        self.transfers.push(Transfer::new(
            id,
            name.clone(),
            crate::proto::TransferDir::Upload,
            png.len() as u64,
            Some(local.clone()),
            // 不给 spec：断线重连时不该自动重传一张早已过期的剪贴板临时图。
            None,
        ));
        let _ = self.cmd_tx.send(crate::proto::UiCommand::Upload {
            id,
            local,
            remote_dir: "/tmp".into(),
            remote_name: Some(name),
            policy: crate::proto::ConflictPolicy::Overwrite,
        });
        self.pending_paste_image.insert(id, remote);
        self.status = crate::i18n::tr("正在上传粘贴的图片 …", "Uploading pasted image …").into();
    }

    /// 把图片路径打进终端（末尾补一个空格，方便接着往下写提示词）。不回车。
    pub(super) fn type_pasted_path(&mut self, path: &str) {
        // 需要时加引号。远端那条路径是我们自己拼的 `/tmp/ishell-paste-<毫秒>.png`，不含特殊
        // 字符；**本机**那条来自 `std::env::temp_dir()`，Windows 上常见
        // `C:\Users\Some Name\AppData\Local\Temp\…`——带空格，原样打进 shell 会被拆成两个词，
        // AI 拿到的是半截路径。Linux 上 `$TMPDIR` 同样可以是任何东西。
        //
        // 引号风格按**会话类型**而不是本机平台选：远端会话一律是 POSIX shell（哪怕 iShell
        // 跑在 Windows 上），只有「本机」会话在 Windows 上才是 cmd/PowerShell。
        let quoted = quote_shell_arg(path, self.cfg.is_local() && cfg!(windows));
        let _ = self.cmd_tx.send(crate::proto::UiCommand::TerminalInput(
            format!("{quoted} ").into_bytes(),
        ));
        self.terminal.push_input_line(&quoted);
        self.status = match crate::i18n::current() {
            crate::i18n::Lang::Zh => format!("已粘贴图片：{path}"),
            crate::i18n::Lang::En => format!("Pasted image: {path}"),
        };
    }

    pub(super) fn refresh_dir(&mut self, dir: Option<String>) {
        if let Some(dir) = dir {
            self.files.loading.insert(dir.clone());
            let _ = self.cmd_tx.send(crate::proto::list_dir_cmd(dir));
        }
    }

    /// 连接成功后初始化文件树：根 "/"，并定位到家目录。
    pub(super) fn init_files(&mut self) {
        self.files.root = "/".into();
        self.files.expanded.insert("/".into());
        // 只请求 "."（服务端解析为家目录）作为 cwd；树的其余层级由 sync_tree 自动补全。
        // 不预先请求 "/"，避免它先返回把 cwd 设成根目录。
        let _ = self.cmd_tx.send(crate::proto::list_dir_cmd(".".into()));
    }
}

impl App {
    /// 根据配置建立一个新会话（spawn worker）。
    /// 分配一个唯一的编辑器 TextEdit Id。
    pub(super) fn alloc_editor_id(&mut self) -> egui::Id {
        let id = egui::Id::new(("ed_txt", self.next_editor_id));
        self.next_editor_id += 1;
        id
    }

    /// 创建通道并在运行时启动一个 worker，返回 (cmd_tx, evt_rx, hostkey_tx)。
    fn spawn_worker(
        &self,
        cfg: ConnectConfig,
        session_uid: u64,
    ) -> (
        UnboundedSender<UiCommand>,
        std::sync::mpsc::Receiver<WorkerEvent>,
        tokio::sync::watch::Receiver<Option<crate::proto::SysInfo>>,
        UnboundedSender<bool>,
    ) {
        if self.demo_offline {
            return offline_channels();
        }
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (evt_tx, evt_rx) = std::sync::mpsc::sync_channel(ssh::WORKER_EVT_CAP);
        let (sysinfo_tx, sysinfo_rx) = tokio::sync::watch::channel(None);
        let (hostkey_tx, hostkey_rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = UiSink::new(evt_tx, self.ctx.clone(), std::sync::Arc::new(sysinfo_tx));
        // 按传输类型分叉：本机会话跑本地 PTY worker（不连任何主机），其余走 SSH worker。
        // 本机 worker 不需要 hostkey_rx（无 TOFU 主机密钥确认），忽略即可。
        //
        // panic 监视：裸 spawn 时 worker panic → sink drop → 通道断开，而 drain_events 曾把
        // Disconnected 当「无事件」，会话永久僵尸、「已连接」但输入全哑。clone 一份 sink，
        // JoinError::is_panic 时显式发 Disconnected。
        let panic_sink = sink.clone();
        let worker = if cfg.is_local() {
            self.runtime
                .spawn(crate::local::run(cfg, cmd_rx, sink, session_uid))
        } else {
            self.runtime
                .spawn(ssh::run(cfg, cmd_rx, sink, hostkey_rx, session_uid))
        };
        self.runtime.spawn(async move {
            if let Err(e) = worker.await {
                if e.is_panic() {
                    panic_sink.send(WorkerEvent::Disconnected(
                        crate::i18n::tr(
                            "会话内部错误（已断开）",
                            "Session internal error (disconnected)",
                        )
                        .into(),
                    ));
                }
            }
        });
        (cmd_tx, evt_rx, sysinfo_rx, hostkey_tx)
    }

    pub(super) fn spawn_session(&mut self, mut cfg: ConnectConfig) {
        self.show_close_confirm = false; // 新建会话则取消退出提示
        // 持久会话的 tmux 名字在建标签时定下、存进 cfg，重连（`reconnect_session` 用 s.cfg）沿用。
        let taken: Vec<&str> = self
            .sessions
            .iter()
            .filter_map(|s| s.cfg.tmux_session.as_deref())
            .collect();
        cfg.tmux_session = pick_tmux_name(&cfg, &taken);
        self.next_uid += 1;
        let uid = self.next_uid;
        // uid 要先于 worker 定下来：本机登记和 SSH 桥都用它把 agent 对回这个会话。
        let (cmd_tx, evt_rx, sysinfo_rx, hostkey_tx) = self.spawn_worker(cfg.clone(), uid);

        self.sessions.push(Session {
            uid,
            title: if cfg.label.trim().is_empty() {
                cfg.username.clone()
            } else {
                cfg.label.trim().to_string()
            },
            // 本机会话的 host/port 只是占位（见 ConnectConfig::local），不拿去拼 user@host:port
            // 这种毫无意义的悬停提示；给一个明确的「本机」标识。
            tip: if cfg.is_local() {
                format!(
                    "{} · {}",
                    crate::i18n::tr("本机", "Local machine"),
                    cfg.username
                )
            } else {
                format!("{}@{}:{}", cfg.username, cfg.host, cfg.port)
            },
            cmd_tx,
            evt_rx,
            sysinfo_rx,
            connected: false,
            status: crate::i18n::tr("连接中 …", "Connecting …").into(),
            terminal: Terminal::new(),
            sysinfo: None,
            net_hist: NetHistory::default(),
            files: {
                // 收藏夹/文件面板的持久化键：本机会话用一个稳定的合成键（host/port 无意义），
                // 避免和某台真实主机的 "user@host:port" 撞键。
                let key = if cfg.is_local() {
                    format!("local:{}", cfg.username)
                } else {
                    format!("{}@{}:{}", cfg.username, cfg.host, cfg.port)
                };
                FilePanelState {
                    favorites: crate::store::load_favorites(&key),
                    server_key: key,
                    ..Default::default()
                }
            },
            last_size: (0, 0),
            initialized: false,
            transfers: Vec::new(),
            next_xfer: 1,
            selected_nic: String::new(),
            proc_sort_mem: false,
            pending: pending::SessionPending::default(),
            hostkey_tx,
            pending_hostkey: None,
            kbd_prompt: None,
            forwards: Vec::new(),
            next_forward: 1,
            proc_detail: None,
            cfg,
            was_connected: false,
            reconnect_at: None,
            reconnect_tries: 0,
            shell_exited: false,
            stopped: false,
            last_cwd: String::new(),
            restore_cwd: false,
            restore_cwd_until: None,
            osc7_confirm: false,
            osc7_pending_reveal: false,
            cd_force_until: None,
            mcp_bound: false,
            monitor_ok: None,
            pending_ai_run: None,
            pending_paste_image: std::collections::HashMap::new(),
            ai_owned: false,
            ai_owner: None,
            ai_owner_label: None,
            parent_uid: None,
            tab_color: None,
            osc7_injected: false,
            pending_file_ops: Vec::new(),
            file_op_tombstones: std::collections::VecDeque::new(),
        });
        self.active = Some(self.sessions.len() - 1);
        self.tabbar.scroll_to_active = true; // 新建标签后滚动到可视区
    }

    /// 重连指定会话：用原配置重启 worker，重置连接相关状态，保留标签/目录等。
    pub(super) fn reconnect_session(&mut self, idx: usize) {
        let Some(s) = self.sessions.get(idx) else {
            return;
        };
        let cfg = s.cfg.clone();
        let uid = s.uid;
        let (cmd_tx, evt_rx, sysinfo_rx, hostkey_tx) = self.spawn_worker(cfg, uid);
        let Some(s) = self.sessions.get_mut(idx) else {
            return;
        };
        s.cmd_tx = cmd_tx.clone();
        s.evt_rx = evt_rx;
        s.sysinfo_rx = sysinfo_rx;
        s.hostkey_tx = hostkey_tx;
        s.connected = false;
        s.initialized = false;
        s.last_size = (0, 0); // 新 worker 尚未收到窗口尺寸：强制下一帧立即发 Resize，避免卡等 1.5s 退回 80x24
        s.terminal = Terminal::new();
        s.sysinfo = None;
        s.monitor_ok = None;
        s.mcp_bound = false; // 新 worker 会重新登记
        // worker 已重启：明确回复等待中的 AI 命令与文件操作，避免直接丢弃 oneshot 让对端误报「iShell 可能已关闭」
        s.discard_pending_ai_run("会话正在重连，命令等待已中断");
        s.cancel_pending_file_op();
                                    // M3：保留端口转发（不再 clear），标记「重连中」；Connected 事件里用新 worker 重建
        for f in &mut s.forwards {
            f.ok = true;
            f.status = crate::i18n::tr("重连中 …", "Reconnecting …").into();
        }
        s.pending_hostkey = None;
        s.kbd_prompt = None;
        s.reconnect_at = None;
        s.shell_exited = false;
        s.stopped = false;
        s.restore_cwd = wants_cwd_restore(&s.cfg); // 重连成功后尝试 cd 回 last_cwd（保留不清空）
                              // 截止时刻属于**上一轮**连接，必须一并清掉：连接抖动（刚连上又断）时它可能已经
                              // 过期，留着会让这一轮新置下的意图被 `expire_cwd_restore_intents` 当场清掉。
                              // 新的 15s 由下一次 `WorkerEvent::Connected` 武装。
        s.restore_cwd_until = None;
        s.status = crate::i18n::tr("重连中 …", "Reconnecting …").into();
        // M1：刷新该会话已打开编辑器标签的 cmd_tx——旧句柄随 worker 失效，否则重连后保存静默丢失。
        {
            let mut es = lock_mutex(&self.editor_state);
            for t in es.tabs.iter_mut().filter(|t| t.uid == uid) {
                t.cmd_tx = cmd_tx.clone();
            }
        }
    }

    /// 拖动排序：把会话从 `from` 移动到放置目标 `to` 处。
    pub(super) fn reorder_session(&mut self, from: usize, to: usize) {
        let len = self.sessions.len();
        if from >= len || to >= len || from == to {
            return;
        }
        let moved = self.sessions.remove(from);
        // 让被拖动标签落在放置目标的原始位置 `to`（双向一致，避免相邻正向拖动变成空操作）
        let dest = to.min(self.sessions.len());
        self.sessions.insert(dest, moved);
        // 重算当前激活索引
        self.active = self.active.map(|a| {
            if a == from {
                dest
            } else {
                let mut x = a;
                if a > from {
                    x -= 1;
                }
                if x >= dest {
                    x += 1;
                }
                x
            }
        });
    }

    pub(super) fn close_session(&mut self, idx: usize) {
        if idx >= self.sessions.len() {
            return;
        }
        // 关之前记下它所在标签的根：关的若是 AI 窗口，落点优先回到开它的那个用户窗口。
        let parent_root = {
            let u = self.sessions[idx].uid;
            let r = tab_root_uid(&self.sessions, u);
            (r != u).then_some(r)
        };
        let mut s = self.sessions.remove(idx);
        let uid = s.uid;
        // 主动通知仍在等待的 AI 运行 / 文件操作，避免对端拿到模糊的“iShell 可能已关闭”并丢失已有输出。
        s.cancel_pending_ai_run("会话已关闭");
        s.cancel_pending_file_op();
        if closing_leaves_tmux(s.cfg.tmux_session.is_some(), s.connected) {
            // 会话已移除，它自己的 pending 跟着没了：直接弹 App 级 toast
            self.toast = Some((
                crate::i18n::tr(
                    "tmux 会话已保留，可在侧栏「tmux 会话」中清理",
                    "The tmux session was kept; you can end it from the sidebar's tmux sessions",
                )
                .into(),
                self.ctx.input(|i| i.time),
            ));
        }
        let _ = s.cmd_tx.send(UiCommand::Disconnect);
        self.ai_notices.retain(|n| n.session_uid != uid);
        super::frame::os_notify_close(uid);
        // 会话没了，它打开的编辑器标签也不该挂着：保存只会 30s 超时失败且提示误导。
        {
            let mut es = lock_mutex(&self.editor_state);
            es.drop_tabs_for_session(uid);
        }
        if self.sessions.is_empty() {
            self.active = None;
        } else {
            // 据「关闭项」与「当前 active」的相对位置正确调整，避免关闭非激活标签时误切会话：
            // 关在 active 左侧 → active 左移一位；关在右侧 → 不变；关的正是 active（或无 active）→ 落到邻近项。
            let new_len = self.sessions.len();
            self.active = Some(match self.active {
                Some(a) if a > idx => a - 1,
                Some(a) if a < idx => a,
                // 关的正是正在看的窗口：邻近项按下标取，可能是别的标签里折着的 AI 窗口，
                // 用户会莫名其妙落进 AI 的窗口，所以要换算成可见的用户窗口。
                _ => {
                    let entries: Vec<(u64, Option<u64>)> =
                        self.sessions.iter().map(|s| (s.uid, s.parent_uid)).collect();
                    landing_after_close(&entries, idx.min(new_len - 1), parent_root)
                }
            });
        }
    }

    /// 关掉一个标签以及折进它里面的全部 AI 窗口。下标从大到小关，避免边关边错位。
    pub(super) fn close_session_group(&mut self, root_uid: u64) {
        let mut idxs = group_member_indices(&self.sessions, root_uid);
        idxs.sort_unstable_by(|a, b| b.cmp(a));
        for i in idxs {
            self.close_session(i);
        }
    }

    /// 切换会话标签（delta=+1 下一个 / -1 上一个，循环）。
    /// 只在可见标签之间移动：折进别的标签的 AI 窗口不占一格，切过去时先看到用户自己的那个窗口。
    pub(super) fn switch_tab(&mut self, delta: i32) {
        let roots = tab_root_indices(&self.sessions);
        let n = roots.len();
        if n == 0 {
            return;
        }
        let cur_root = self
            .active
            .and_then(|a| self.sessions.get(a))
            .map(|s| tab_root_uid(&self.sessions, s.uid));
        let pos = roots
            .iter()
            .position(|&i| Some(self.sessions[i].uid) == cur_root)
            .unwrap_or(0);
        let next = roots[(pos as i32 + delta).rem_euclid(n as i32) as usize];
        self.active = Some(next);
        self.tabbar.scroll_to_active = true; // 切换后滚动到可视区
        if let Some(s) = self.sessions.get_mut(next) {
            s.terminal.request_focus();
        }
    }

    pub(super) fn session_idx_by_uid(&self, uid: u64) -> Option<usize> {
        self.sessions.iter().position(|s| s.uid == uid)
    }

    /// 与指定会话「同一台服务器」（同为本机，或 host:port 与跳板机均相同）的所有会话下标，活动会话排在最前。
    /// 用于把多个标签页对同一服务器的传输任务汇总到同一个传输列表里。
    pub(super) fn same_server_idxs(&self, idx: usize) -> Vec<usize> {
        let Some(base) = self.sessions.get(idx) else {
            return Vec::new();
        };
        let base_local = base.cfg.is_local();
        let (host, port) = (base.cfg.host.as_str(), base.cfg.port);
        let jump = base.cfg.jump.as_ref().map(|j| (j.host.as_str(), j.port));
        let mut out = vec![idx];
        for (i, s) in self.sessions.iter().enumerate() {
            if i == idx {
                continue;
            }
            let same = if base_local {
                s.cfg.is_local()
            } else {
                !s.cfg.is_local()
                    && s.cfg.host == host
                    && s.cfg.port == port
                    && s.cfg.jump.as_ref().map(|j| (j.host.as_str(), j.port)) == jump
            };
            if same {
                out.push(i);
            }
        }
        out
    }
}

/// 关掉正在看的窗口后落到哪。`entries` 是移除之后的 `(uid, parent_uid)`，`neighbor` 是
/// 原位置的邻近下标，`parent_root` 是被关窗口所在标签的根（它自己就是根时为 None）。
/// 落点只会是标签条上看得见的用户窗口：优先回到开它的那个窗口，否则是邻近项所在标签的根。
fn landing_after_close(
    entries: &[(u64, Option<u64>)],
    neighbor: usize,
    parent_root: Option<u64>,
) -> usize {
    let position = |uid: u64| entries.iter().position(|e| e.0 == uid);
    if let Some(i) = parent_root.and_then(position) {
        return i;
    }
    let root = crate::mcp_parent::root_of(entries[neighbor].0, |u| {
        let p = entries.iter().find(|e| e.0 == u)?.1?;
        entries.iter().any(|e| e.0 == p).then_some(p)
    });
    position(root).unwrap_or(neighbor)
}

/// 这个会话的父会话还在的话返回它的 uid。父已经关掉时当作没有父，自己重新占一个标签。
fn live_parent(sessions: &[Session], uid: u64) -> Option<u64> {
    let s = sessions.iter().find(|s| s.uid == uid)?;
    let p = s.parent_uid?;
    sessions.iter().any(|s| s.uid == p).then_some(p)
}

/// 标签条上代表 `uid` 的那个用户标签。AI 窗口沿 `parent_uid` 往上折，直到用户自己开的窗口。
pub(super) fn tab_root_uid(sessions: &[Session], uid: u64) -> u64 {
    crate::mcp_parent::root_of(uid, |u| live_parent(sessions, u))
}

/// 会单独占一个标签的会话下标（用户开的，以及没能对上父窗口的 AI 窗口）。
pub(super) fn tab_root_indices(sessions: &[Session]) -> Vec<usize> {
    (0..sessions.len())
        .filter(|&i| tab_root_uid(sessions, sessions[i].uid) == sessions[i].uid)
        .collect()
}

/// 一个标签底下的全部会话：根自己在最前，其余按打开顺序。
pub(super) fn group_member_indices(sessions: &[Session], root_uid: u64) -> Vec<usize> {
    let mut idxs: Vec<usize> = (0..sessions.len())
        .filter(|&i| tab_root_uid(sessions, sessions[i].uid) == root_uid)
        .collect();
    idxs.sort_by_key(|&i| (sessions[i].uid != root_uid, i));
    idxs
}

/// 关会话标签前要不要先问：仍连接、AI 正在用、或者它名下有没保存的编辑器标签。
/// 最后一条与连接状态无关——断线的会话存不了盘，但关掉它会连同未保存的修改一起扔掉，
/// 用户至少该有机会取消、去把内容复制出来。
pub(super) fn session_close_needs_confirm(
    connected: bool,
    ai_owned: bool,
    dirty_tabs: usize,
) -> bool {
    connected || ai_owned || dirty_tabs > 0
}

/// 关闭确认框的样式：`AskTmux` = 三按钮（结束 tmux 会话并关闭 / 保留会话 / 取消）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CloseKind {
    Plain,
    AskTmux,
}

/// `members` 是要关的每个窗口的 (是持久会话, 已连接)。只要有一个持久会话还连着——还能经它结束
/// 远端 tmux——就问；都断着的结不掉，不问。网络断开不走关闭流程，不会到这里。
pub(super) fn close_dialog_kind(members: &[(bool, bool)]) -> CloseKind {
    if members.iter().any(|&(p, c)| p && c) {
        CloseKind::AskTmux
    } else {
        CloseKind::Plain
    }
}

/// 关一个已断线的持久会话窗口：远端 tmux 会话结不掉、会留着，关后提示去侧栏清理。
pub(super) fn closing_leaves_tmux(persistent: bool, connected: bool) -> bool {
    persistent && !connected
}

/// 跟随（tail -f）该不该发下一次读取请求。`since` = 距上次发请求的秒数。
///
/// 正常节奏是「上一个请求回来了、且过了 1 秒」。但回包可能永远不来——断线重连时旧 worker
/// 连同在途请求一起没了、或 SFTP 还没就绪时请求被直接丢弃——所以等待中的请求过了 10 秒
/// 就当它丢了、重新发。不设这个兜底的话，状态栏一直显示「跟随」，内容却再也不动。
pub(super) fn tail_poll_due(pending: bool, since: f64) -> bool {
    since > if pending { 10.0 } else { 1.0 }
}

/// 重连后恢复目录要替用户敲的命令。目录里有控制字符就不恢复（返回 None）。
///
/// 单引号转义挡得住 shell 元字符，挡不住**行编辑器**：`^U` 清行、回车提交，都在引号
/// 生效之前就被 readline 处理了。目录的来源（OSC 7）已经拒收这类值，这里是第二道——
/// 「替用户敲键盘」的入口不该依赖上游某处记得过滤。
pub(super) fn cwd_restore_command(cwd: &str) -> Option<String> {
    if cwd.is_empty() || cwd.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(format!("cd '{}'", cwd.replace('\'', "'\\''")))
}

/// 重连后要不要自动 `cd` 回原目录。持久会话不要：重连回到的是 tmux 里还在跑的程序
/// （如 claude），这条命令会被当成用户输入敲进它的输入框。
fn wants_cwd_restore(cfg: &ConnectConfig) -> bool {
    !cfg.persistent_session
}

/// AI 专用会话要不要自动注入 shell 集成片段（OSC 7 + OSC 133）。持久会话一律不注入：
/// 接回的可能是 tmux 里正在跑的程序——重连如此，重开 iShell 后首次连接接回旧会话也如此——
/// 片段会被当成输入敲进去。代价：持久会话里的 AI 命令完成检测退回哨兵行方案。
pub(super) fn needs_ai_snippet(
    cfg: &ConnectConfig,
    ai_owned: bool,
    connected: bool,
    injected: bool,
) -> bool {
    ai_owned && connected && !injected && !cfg.persistent_session
}

/// 给持久会话标签挑 tmux 会话名：序号取最小的、没被已开标签占用的那个。
/// 非持久会话或本机会话返回 None。
fn pick_tmux_name(cfg: &ConnectConfig, taken: &[&str]) -> Option<String> {
    if !cfg.persistent_session || cfg.is_local() {
        return None;
    }
    (1..)
        .map(|n| crate::proto::tmux_session_name(&cfg.label, &cfg.username, &cfg.host, n))
        .find(|name| !taken.contains(&name.as_str()))
}

/// 帮助截图用的会话通道：不起 worker，也就不连任何主机。另一头全部故意泄漏而不是丢弃——
/// 丢掉事件发送端，界面会把「通道断开」当成连接失败；截完图进程就退出，泄漏无妨。
fn offline_channels() -> (
    UnboundedSender<UiCommand>,
    std::sync::mpsc::Receiver<WorkerEvent>,
    tokio::sync::watch::Receiver<Option<crate::proto::SysInfo>>,
    UnboundedSender<bool>,
) {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<UiCommand>();
    let (evt_tx, evt_rx) = std::sync::mpsc::sync_channel::<WorkerEvent>(1);
    let (sysinfo_tx, sysinfo_rx) = tokio::sync::watch::channel(None);
    let (hostkey_tx, hostkey_rx) = tokio::sync::mpsc::unbounded_channel::<bool>();
    std::mem::forget((cmd_rx, evt_tx, sysinfo_tx, hostkey_rx));
    (cmd_tx, evt_rx, sysinfo_rx, hostkey_tx)
}

#[cfg(test)]
mod tmux_pick_tests {
    use super::{needs_ai_snippet, pick_tmux_name, wants_cwd_restore};

    #[test]
    fn persistent_session_never_gets_ai_snippet() {
        // 持久会话接回的可能是旧 tmux 里正在跑的程序（重开 iShell 后首次连接也一样），
        // 自动注入的 shell 集成片段会被敲进它的输入框
        assert!(!needs_ai_snippet(&cfg(true, false), true, true, false));
        assert!(needs_ai_snippet(&cfg(false, false), true, true, false));
        assert!(!needs_ai_snippet(&cfg(false, false), false, true, false), "非 AI 会话不注入");
        assert!(!needs_ai_snippet(&cfg(false, false), true, false, false), "未连接不注入");
        assert!(!needs_ai_snippet(&cfg(false, false), true, true, true), "已注入不再注入");
    }

    #[test]
    fn reconnect_persistent_skips_cwd_restore() {
        // 持久会话重连回到的是 tmux 里正在跑的程序（如 claude），自动 `cd` 会被当成输入敲进去
        assert!(!wants_cwd_restore(&cfg(true, false)));
        assert!(wants_cwd_restore(&cfg(false, false)));
    }
    use crate::proto::ConnectConfig;

    fn cfg(persistent: bool, local: bool) -> ConnectConfig {
        let mut c = ConnectConfig::local();
        if !local {
            c.transport = crate::proto::Transport::Ssh;
            c.host = "1.2.3.4".into();
            c.username = "wjz".into();
            c.label = "vps".into();
        }
        c.persistent_session = persistent;
        c
    }

    #[test]
    fn first_tab_gets_one() {
        assert_eq!(pick_tmux_name(&cfg(true, false), &[]).as_deref(), Some("ishell-vps-1"));
    }

    #[test]
    fn takes_lowest_free_ordinal() {
        let taken = ["ishell-vps-1", "ishell-vps-3"];
        assert_eq!(pick_tmux_name(&cfg(true, false), &taken).as_deref(), Some("ishell-vps-2"));
    }

    #[test]
    fn off_or_local_gets_none() {
        assert_eq!(pick_tmux_name(&cfg(false, false), &[]), None);
        assert_eq!(pick_tmux_name(&cfg(true, true), &[]), None);
    }
}

#[cfg(test)]
mod close_and_restore_tests {
    use super::{cwd_restore_command, session_close_needs_confirm as need, tail_poll_due};

    #[test]
    fn a_lost_tail_reply_does_not_stall_follow_forever() {
        assert!(!tail_poll_due(false, 0.5));
        assert!(tail_poll_due(false, 1.5));
        assert!(!tail_poll_due(true, 5.0), "请求还在途，不重复发");
        assert!(tail_poll_due(true, 11.0), "等了 10 秒没回音：当它丢了");
    }

    /// 断开的普通会话原先直接关、不问——连同它名下没保存的编辑器标签一起。
    #[test]
    fn unsaved_editor_tabs_force_a_confirmation_even_when_disconnected() {
        assert!(!need(false, false, 0));
        assert!(need(false, false, 1));
        assert!(need(true, false, 0));
        assert!(need(false, true, 0));
    }

    #[test]
    fn quotes_are_escaped_and_control_characters_refuse() {
        assert_eq!(
            cwd_restore_command("/tmp/a b").as_deref(),
            Some("cd '/tmp/a b'")
        );
        assert_eq!(
            cwd_restore_command("/tmp/it's").as_deref(),
            Some("cd '/tmp/it'\\''s'")
        );
        for evil in [
            "/tmp\u{15}rm -rf ~\r",
            "/tmp\nid",
            "/tmp\u{3}",
            "/tmp\u{1b}[2J",
            "",
        ] {
            assert_eq!(cwd_restore_command(evil), None, "{evil:?}");
        }
    }
}

#[cfg(test)]
mod paste_path_tests {
    use super::quote_shell_arg;

    /// 干净路径不加引号——远端那条 `/tmp/ishell-paste-<毫秒>.png` 是最常见的形状。
    #[test]
    fn a_clean_path_is_left_alone() {
        assert_eq!(
            quote_shell_arg("/tmp/ishell-paste-1788000000000.png", false),
            "/tmp/ishell-paste-1788000000000.png"
        );
        assert_eq!(quote_shell_arg("C:\\Temp\\a.png", true), "C:\\Temp\\a.png");
    }

    /// **带空格必须引起来。** Windows 的临时目录几乎一定含空格
    /// （`C:\Users\Some Name\AppData\Local\Temp`），不引的话打进 shell 就被拆成两个词，
    /// AI 拿到的是半截路径、读不到那张图。
    #[test]
    fn a_path_with_spaces_is_quoted() {
        assert_eq!(
            quote_shell_arg("/tmp/my pics/a.png", false),
            "'/tmp/my pics/a.png'"
        );
        assert_eq!(
            quote_shell_arg("C:\\Users\\Some Name\\AppData\\Local\\Temp\\a.png", true),
            "\"C:\\Users\\Some Name\\AppData\\Local\\Temp\\a.png\""
        );
    }

    /// 单引号、`$`、反引号这些在 POSIX shell 里有含义的字符也必须被关住——路径里出现它们
    /// 时不引就等于让文件名参与命令解析。
    #[test]
    fn shell_metacharacters_cannot_escape_the_quotes() {
        assert_eq!(quote_shell_arg("/tmp/a'b.png", false), "'/tmp/a'\\''b.png'");
        assert_eq!(quote_shell_arg("/tmp/$(id).png", false), "'/tmp/$(id).png'");
        assert_eq!(quote_shell_arg("/tmp/a`id`.png", false), "'/tmp/a`id`.png'");
        assert_eq!(quote_shell_arg("", false), "''");
    }

    #[test]
    fn mcp_register_cmd_quotes_metacharacters_in_the_agent_path() {
        use super::mcp_register_cmd;
        assert_eq!(
            mcp_register_cmd("/home/u/.ishell-mcp/bin/ishell-mcp"),
            "claude mcp add ishell -s user -- /home/u/.ishell-mcp/bin/ishell-mcp"
        );
        assert_eq!(
            mcp_register_cmd("/home/u name/.ishell-mcp/bin/ishell-mcp"),
            "claude mcp add ishell -s user -- '/home/u name/.ishell-mcp/bin/ishell-mcp'"
        );
        assert_eq!(
            mcp_register_cmd("/home/u$(id)/.ishell-mcp/bin/ishell-mcp"),
            "claude mcp add ishell -s user -- '/home/u$(id)/.ishell-mcp/bin/ishell-mcp'"
        );
    }
}

#[cfg(test)]
mod reconnect_gate_tests {
    use super::should_auto_reconnect;

    /// 远端敲 exit → ShellExited 先于 Disconnected：绝不能自动重连。
    /// 反向对照：去掉 `!shell_exited`，这条挂。
    #[test]
    fn shell_exit_suppresses_auto_reconnect() {
        assert!(should_auto_reconnect(true, false, false, 0));
        assert!(
            !should_auto_reconnect(true, false, true, 0),
            "用户敲 exit 后不应自动重连"
        );
        assert!(!should_auto_reconnect(true, true, false, 0), "本机不重连");
        assert!(
            !should_auto_reconnect(false, false, false, 0),
            "从未连上不重连"
        );
        assert!(!should_auto_reconnect(true, false, false, 5), "满 5 次停");
    }
}

#[cfg(test)]
mod cwd_restore_tests {
    use super::{cwd_restore_decision, cwd_restore_expired, CwdRestore};

    /// shell 闲下来了才注入。`Connected` 那一刻远端多半正在吐 MOTD/banner，甚至可能停在
    /// 某个登录脚本起的程序上——此前是在那一刻直接打一行 `cd …\r` 过去。
    #[test]
    fn injects_only_once_the_shell_is_actually_idle() {
        assert_eq!(cwd_restore_decision(true, false, false), CwdRestore::Wait);
        assert_eq!(cwd_restore_decision(true, true, false), CwdRestore::Inject);
    }

    /// **用户一动手就放弃。** 他已经在用这个 shell 了（可能正对着某个提示符输密码），
    /// 此时替他 `cd` 只会打断他，而且那一行可能被别的程序吃掉。
    #[test]
    fn gives_up_as_soon_as_the_user_starts_typing() {
        assert_eq!(cwd_restore_decision(false, true, false), CwdRestore::GiveUp);
        assert_eq!(
            cwd_restore_decision(false, false, false),
            CwdRestore::GiveUp
        );
    }

    /// 等太久也放弃：意图不能无限期挂着，否则几分钟后突然往用户的 shell 里敲一行 `cd`。
    #[test]
    fn gives_up_after_the_deadline() {
        assert_eq!(cwd_restore_decision(true, false, true), CwdRestore::GiveUp);
        // **过期优先于闲置。** 这一帧恰好闲下来也不注入：判据只在渲染该会话时被采样，
        // 那个「闲着」很可能就是用户十分钟后切回这个标签页的第一帧——此时补一行 `cd`
        // 正是加截止时刻要防的事。反向对照：把 `idle` 判回 `expired` 前面，这条当场挂。
        assert_eq!(cwd_restore_decision(true, true, true), CwdRestore::GiveUp);
    }

    /// **截止时刻没武装 ≠ 已过期。** `do_reconnect` 置下意图时 `restore_cwd_until` 还是
    /// `None`（要到 `Connected` 才武装），若把它读成「已过期」，重连窗口里的第一帧就把
    /// 意图丢掉——功能一次都不触发。反向对照：改回 `is_none_or`，这条当场挂。
    #[test]
    fn an_unarmed_deadline_is_not_expired() {
        let now = std::time::Instant::now();
        assert!(!cwd_restore_expired(None, now));
        assert!(!cwd_restore_expired(
            Some(now + std::time::Duration::from_secs(15)),
            now
        ));
        assert!(cwd_restore_expired(
            now.checked_sub(std::time::Duration::from_secs(1)),
            now
        ));
        // 恰好到点也算过期（`>=`）
        assert!(cwd_restore_expired(Some(now), now));
    }
}

#[cfg(test)]
mod injection_gate_tests {
    use super::{ai_injection_allowed, injection_allowed};
    use crate::terminal::Terminal;

    const QUIET: std::time::Duration = std::time::Duration::from_secs(1);

    /// **刚 Connected 的那一帧，闸门必须是关的。**
    ///
    /// 这条测试补的是一整类缺陷，而不是某一个 bug：`c957902` → `323d9cc` → `a535c67`
    /// 三个提交里，被抽出来的判据每次都有单测、每次都绿，而缺陷每次都在「这套判据在
    /// **初始状态**下取什么值」——`do_reconnect` 会 `Terminal::new()`（所有时刻戳归零），
    /// `WorkerEvent::Connected` 又在同一帧被排空，于是「输出静止 2s」「用户停笔 2s」
    /// 在远端还没开口说过一个字的那一刻全部恒真，闸门在信息最少的时候全开。
    ///
    /// 反向对照：把 `Terminal::output_idle_for` 改回 `is_none_or`，这条当场挂。
    #[test]
    fn a_just_connected_session_is_never_safe_to_inject_into() {
        let t = Terminal::new();
        assert!(
            !injection_allowed(true, false, false, &t, QUIET),
            "一个字节都没收到过——我们还没见过这个 shell 的提示符，不能替用户敲键盘"
        );
    }

    /// 正向对照：防止上面那条被「闸门恒假」这种退化实现骗过。顺带钉住三个会话级前提。
    #[test]
    fn the_gate_opens_only_after_the_shell_has_spoken_and_gone_quiet() {
        let mut t = Terminal::new();
        let fed = std::time::Instant::now();
        t.feed(b"user@host:~$ ");
        // 只在「确实是刚喂完」时断言：并行跑测试时本线程可能在这两句之间被调度出去，
        // 若真被挤掉超过 QUIET，「还没静止」就不再成立——那是调度噪声，不是回归。
        // 门禁宁可少断言一次，也不能偶发挂。
        if fed.elapsed() < QUIET / 4 {
            assert!(
                !injection_allowed(true, false, false, &t, QUIET),
                "banner 刚到，还没静止"
            );
        }
        // `Terminal::appears_busy` 的窗口是硬编码的 1s，这里必须真等过去
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(
            injection_allowed(true, false, false, &t, QUIET),
            "收到输出、又静止够久了：这才是可以注入的那一帧"
        );
        assert!(
            !injection_allowed(false, false, false, &t, QUIET),
            "断线期间永远不注入"
        );
        assert!(
            !injection_allowed(true, true, false, &t, QUIET),
            "ai_owned 是 AI 专用的只读会话，不注入"
        );
        assert!(
            !injection_allowed(true, false, true, &t, QUIET),
            "有挂起的 AI 命令/哨兵捕获时不注入——expect_echo 会覆盖它的吞除状态"
        );
    }

    /// **用户一动手，闸门就永远关死。** 这是这套判据里唯一的安全边界：上面几条信号分不清
    /// 「shell 闲在提示符上」和「某个程序正阻塞在 stdin」，而 sudo/ssh 的密码提示符恰好也是
    /// 安静不动的——真往那儿注入，密码提示符会把整行吃掉，`expect_echo` 还会把回显吞了。
    ///
    /// 这一条此前抄在每个调用点上、不在闸门里，本次收进 `injection_allowed`。
    /// 反向对照：把 `&& t.never_typed()` 从闸门里去掉，这条当场挂。
    #[test]
    fn a_user_who_has_touched_the_keyboard_closes_the_gate_for_good() {
        let mut t = Terminal::new();
        t.feed(b"user@host:~$ ");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(injection_allowed(true, false, false, &t, QUIET));
        t.note_user_input_for_test();
        assert!(
            !injection_allowed(true, false, false, &t, QUIET),
            "用户已经在用这个 shell 了——他可能正对着某个提示符输密码"
        );
        // 停笔再久也不放行：这道边界按「本次连接以来敲过没有」算，不是按「最近敲过没有」
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(
            !injection_allowed(true, false, false, &t, QUIET),
            "停笔久了也不行——never_typed 是整段连接的性质，不是一个静止窗口"
        );
    }

    /// 我们自己刚敲过一行，闸门也要关着：两条注入挨太近，提示符上一片注入痕迹（吞除
    /// 队列按序各吞各的，冲掉不再发生——这里隔开的是观感与注入节奏）。
    #[test]
    fn our_own_last_injection_also_closes_the_gate() {
        let mut t = Terminal::new();
        t.feed(b"user@host:~$ ");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(injection_allowed(true, false, false, &t, QUIET));
        let armed = std::time::Instant::now();
        t.expect_echo("cd '/tmp'");
        if armed.elapsed() < QUIET / 4 {
            assert!(
                !injection_allowed(true, false, false, &t, QUIET),
                "刚替用户敲过一行，下一条注入必须等"
            );
        }
    }

    /// AI 专用闸门的正向对照：OSC 7 注入等的就是「连上 + 闲够」这一帧。
    /// 反向对照：`frame.rs` 的 OSC 7 注入曾错用 `injection_allowed`，AI 会话被
    /// `!ai_owned` 恒拒、整条注入路径成为死代码——本测试钉住 AI 闸门自己的取值。
    #[test]
    fn ai_gate_opens_for_idle_ai_sessions() {
        let mut t = Terminal::new();
        t.feed(b"user@host:~$ ");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(
            ai_injection_allowed(true, false, &t, QUIET),
            "收到输出、又静止够久了：OSC 7 注入该发生的一帧"
        );
        assert!(
            !ai_injection_allowed(false, false, &t, QUIET),
            "断线期间不注入"
        );
        assert!(
            !ai_injection_allowed(true, true, &t, QUIET),
            "有挂起的 AI 命令/哨兵捕获时不注入——expect_echo 会覆盖它的吞除状态"
        );
    }

    /// AI 会话的只读键盘依旧会被 `collect_input` 记进 `last_input_at`（字节只是不转发，
    /// 见 `layout_body`），所以 AI 闸门刻意不看 never_typed：用户随手按一个键，不该把
    /// 本次连接的 OSC 7 注入永久封死——停笔够久后闸门照常开放。
    /// 反向对照：把 never_typed 加回 AI 闸门，这条当场挂。
    #[test]
    fn ai_gate_ignores_stray_user_keypresses() {
        let mut t = Terminal::new();
        t.feed(b"user@host:~$ ");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        t.note_user_input_for_test();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(
            ai_injection_allowed(true, false, &t, QUIET),
            "按键不送达远端、停笔也够久了：对 AI 会话不构成「有人正对着提示符打字」"
        );
        assert!(
            !injection_allowed(true, false, false, &t, QUIET),
            "同一帧上用户闸门依旧关死——never_typed 是整段连接的性质，两道闸门必须不同"
        );
    }
}

#[cfg(test)]
mod landing_tests {
    use super::landing_after_close;

    /// R1 带两个 AI 窗口，R2 在最后。关掉 R2（正在看）后，旧写法按下标落到 AI 的最后一个窗口。
    #[test]
    fn closing_the_last_tab_lands_on_a_user_window_not_the_previous_tabs_agent() {
        // 移除 R2 之后：[R1, C1a, C1b]；原下标 3 → 邻近 min(3, 2) = 2 正是 C1b
        let after = [(1, None), (11, Some(1)), (12, Some(1))];
        assert_eq!(landing_after_close(&after, 2, None), 0);
    }

    #[test]
    fn closing_an_agent_window_returns_to_the_user_window_that_opened_it() {
        // [R1, C1a, R2]，关掉 C1a 前它在下标 1；移除后邻近是 R2，但应回到 R1
        let after = [(1, None), (2, None)];
        assert_eq!(landing_after_close(&after, 1, Some(1)), 0);
    }

    #[test]
    fn a_neighbour_that_is_a_root_is_kept() {
        let after = [(1, None), (2, None), (3, None)];
        assert_eq!(landing_after_close(&after, 1, None), 1);
    }

    #[test]
    fn an_orphaned_agent_window_counts_as_its_own_tab() {
        // 父窗口已经不在：它自己占标签，邻近项就是它
        let after = [(1, None), (12, Some(99))];
        assert_eq!(landing_after_close(&after, 1, None), 1);
    }
}

#[cfg(test)]
mod tmux_close_tests {
    use super::{close_dialog_kind, closing_leaves_tmux, CloseKind};

    #[test]
    fn asks_only_when_a_persistent_member_is_connected() {
        assert_eq!(close_dialog_kind(&[(false, true)]), CloseKind::Plain);
        assert_eq!(close_dialog_kind(&[(true, true)]), CloseKind::AskTmux);
        assert_eq!(close_dialog_kind(&[(true, false)]), CloseKind::Plain);
        assert_eq!(close_dialog_kind(&[(false, true), (true, true)]), CloseKind::AskTmux);
    }

    #[test]
    fn disconnected_persistent_close_leaves_tmux() {
        assert!(closing_leaves_tmux(true, false));
        assert!(!closing_leaves_tmux(true, true));
        assert!(!closing_leaves_tmux(false, false));
    }
}

#[cfg(test)]
mod offline_demo_tests {
    use super::offline_channels;

    /// 帮助截图里的「首次连接」弹窗背后要是一个安安静静的「正在连接」会话：
    /// 没有 worker、不连网，也不能因为通道断开被当成「连接失败」。
    #[test]
    fn offline_session_channels_stay_quiet() {
        let (cmd_tx, evt_rx, sysinfo_rx, hostkey_tx) = offline_channels();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(matches!(
            evt_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        assert!(sysinfo_rx.borrow().is_none());
        assert!(!cmd_tx.is_closed());
        assert!(!hostkey_tx.is_closed());
    }
}
