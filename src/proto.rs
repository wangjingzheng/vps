//! 前台（egui，同步）与后台（tokio SSH worker，异步）之间的通信消息。
//!
//! - UI -> Worker：使用 `tokio::sync::mpsc`（`send` 为非阻塞同步调用，UI 线程可直接用）
//! - Worker -> UI：使用 `std::sync::mpsc`（UI 每帧 `try_recv` 排空）

/// 会话的传输类型：远程 SSH（默认）或本机 PTY。
///
/// 本机会话不连接任何主机，直接在运行 iShell 的这台机器上起一个本地 shell（PTY），
/// 与 SSH 会话共用同一套 `UiCommand`/`WorkerEvent` 协议——终端模型、会话结构、重连
/// 逻辑因此完全复用。为 `Local` 时 `ConnectConfig` 的 host/port/username/auth/jump
/// 全部无意义（仅填占位值供标签/标识使用）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Transport {
    #[default]
    Ssh,
    Local,
}

/// 一次会话连接的配置（SSH 或本机）。
#[derive(Clone, Debug)]
pub struct ConnectConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthMethod,
    /// 标签显示名（来自连接名称，空则回退为用户名）；不含 IP
    pub label: String,
    /// 可选跳板机：先连它，再经 direct-tcpip 连到目标主机
    pub jump: Option<JumpHost>,
    /// 转发本机 ssh-agent（OpenSSH 的 `-A`）：远端进程可复用本机 agent 私钥
    pub forward_agent: bool,
    /// 转发本机 X11（OpenSSH 的 `-Y` 信任式）：远端图形程序可画到本机 DISPLAY
    pub forward_x11: bool,
    /// 传输类型（默认 SSH）。为 `Local` 时忽略上面所有 SSH 专有字段，改由本机 PTY worker 处理。
    pub transport: Transport,
    /// 持久会话：登录后进 tmux（`tmux -L ishell new-session -A -D`），断线重连接回同一会话，
    /// 里面的进程（如 claude）不随连接丢失。仅 SSH 连接有效。
    pub persistent_session: bool,
    /// 本标签的 tmux 会话名。`persistent_session` 时由 `App::spawn_session` 在建标签时定下，
    /// 存在 cfg 里随重连沿用；其余时候为 None。
    pub tmux_session: Option<String>,
    /// 连上后自动建立的反向隧道（服务器 127.0.0.1:remote_port → 本机 127.0.0.1:local_port）。
    /// 仅在连接设置里勾选且是 SSH 连接时为 Some。
    pub reverse_tunnel: Option<ReverseTunnel>,
}

/// 自动反向隧道的两个端口。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReverseTunnel {
    /// 服务器上监听的端口（只监听 127.0.0.1）
    pub remote_port: u16,
    /// 连回本机的端口（本机 SSH 服务，默认 22）
    pub local_port: u16,
}

/// 是否是 [`tmux_session_name`] 生成的名字：`ishell-` 后至少一个 `[A-Za-z0-9_-]`。
/// 远端探测回来的名字要拼进 kill 命令，必须先过这道校验。
pub fn is_ishell_tmux_name(s: &str) -> bool {
    s.strip_prefix("ishell-").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    })
}

/// 持久会话的 tmux 会话名：`ishell-<连接名>-<序号>`。
///
/// 连接名里 `[A-Za-z0-9_-]` 以外的连续字符折成一个 `_`、去掉首尾 `_`；折完为空（例如全中文）
/// 则改用 `<用户名>_<主机>` 同样规整。结果只含安全字符，可直接放进单引号里交给远端 sh。
/// 序号让同一台主机的多个标签各有各的会话，重开 iShell 后第 n 个标签接回第 n 个会话。
pub fn tmux_session_name(label: &str, username: &str, host: &str, ordinal: usize) -> String {
    fn tidy(s: &str) -> String {
        let mut out = String::new();
        let mut gap = false;
        for c in s.chars() {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                if gap && !out.is_empty() {
                    out.push('_');
                }
                gap = false;
                out.push(c);
            } else {
                gap = true;
            }
        }
        out.trim_matches('_').to_string()
    }
    let mut base = tidy(label);
    if base.is_empty() {
        base = tidy(&format!("{username}_{host}"));
    }
    format!("ishell-{base}-{ordinal}")
}

impl ConnectConfig {
    /// 构造一个「本机终端」配置：不连接任何远程主机，直接在本地起一个 PTY shell。
    /// host/username 仅作占位（用于标签与会话标识），本机 worker 不会使用它们。
    pub fn local() -> Self {
        let username = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "local".into());
        Self {
            host: "localhost".into(),
            port: 0,
            username,
            auth: AuthMethod::Agent, // 占位，本机传输不使用
            label: crate::i18n::tr("本机", "Local").into(),
            jump: None,
            forward_agent: false,
            forward_x11: false,
            transport: Transport::Local,
            persistent_session: false,
            tmux_session: None,
            reverse_tunnel: None,
        }
    }

    /// 是否为本机 PTY 会话。
    pub fn is_local(&self) -> bool {
        matches!(self.transport, Transport::Local)
    }
}

/// 跳板机（堡垒机）连接信息。
#[derive(Clone, Debug)]
pub struct JumpHost {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthMethod,
}

/// 目标已存在时的冲突处理策略（全局设置，默认覆盖）。
/// 传输（下载/上传）与同机复制粘贴/拖拽移动共用这一个设置。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ConflictPolicy {
    /// 覆盖（默认）：继续传输，替换/续写目标
    #[default]
    Overwrite,
    /// 跳过：目标已存在则不传输
    Skip,
    /// 重命名：自动取不冲突的新名（如 `name (1)`）
    Rename,
}

impl ConflictPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            ConflictPolicy::Overwrite => "overwrite",
            ConflictPolicy::Skip => "skip",
            ConflictPolicy::Rename => "rename",
        }
    }
    pub fn from_str(s: &str) -> Self {
        match s {
            "skip" => ConflictPolicy::Skip,
            "rename" => ConflictPolicy::Rename,
            _ => ConflictPolicy::Overwrite,
        }
    }
}

#[derive(Clone)]
pub enum AuthMethod {
    Password(String),
    /// 私钥文件路径（可选 passphrase）
    KeyFile {
        path: String,
        passphrase: Option<String>,
    },
    /// 使用本机 ssh-agent 中的私钥（SSH_AUTH_SOCK / Windows OpenSSH 命名管道）
    Agent,
    /// 键盘交互（keyboard-interactive）：按服务器提示逐项输入，支持 OTP / 二次验证
    Interactive,
}

impl std::fmt::Debug for AuthMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Password(_) => f.write_str("Password(<redacted>)"),
            Self::KeyFile { path, passphrase } => f
                .debug_struct("KeyFile")
                .field("path", path)
                .field("passphrase", &passphrase.as_ref().map(|_| "<redacted>"))
                .finish(),
            Self::Agent => f.write_str("Agent"),
            Self::Interactive => f.write_str("Interactive"),
        }
    }
}

/// 目录列举请求的全局单调序号源。所有 `UiCommand::ListDir` 的 `gen` 都取自这里，保证
/// 「后发起的请求 gen 更大」，UI 便能用它丢弃乱序/陈旧的旧结果（见 `next_list_gen`）。
static LIST_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// 取下一个目录列举序号（单调递增，跨所有会话/目录共用一个计数器即可——只需保证同一目录
/// 的多次请求先后有序，全局单调是其充分条件）。
pub fn next_list_gen() -> u64 {
    LIST_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// 构造一条带新序号的 `ListDir` 指令：所有列目录请求都应经此发出，别手动填 `gen`，
/// 以免忘记取号导致乱序防护失效。
pub fn list_dir_cmd(path: String) -> UiCommand {
    UiCommand::ListDir {
        path,
        gen: next_list_gen(),
    }
}

/// UI -> Worker 指令。
pub enum UiCommand {
    /// 终端键盘输入（已编码为字节流）
    TerminalInput(Vec<u8>),
    /// 终端尺寸变化（字符列/行）
    Resize { cols: u16, rows: u16 },
    /// 请求列出远程目录（SFTP）。`gen` 是发起序号（全局单调，取自 `next_list_gen()`），
    /// 结果 `DirListing` 会原样带回，供 UI 丢弃乱序/陈旧的旧结果——同一目录可能有多个 List
    /// 在飞（删除后自动刷新 + 手动刷新 + 弱网超时重发），后到的旧结果不得覆盖新结果。
    ListDir { path: String, gen: u64 },
    /// 下载远程文件到本地路径
    Download {
        id: u64,
        remote: String,
        local: String,
        policy: ConflictPolicy,
    },
    /// 上传本地文件到远程目录
    Upload {
        id: u64,
        local: String,
        remote_dir: String,
        /// 远端文件名覆盖：None 时按 `local` 的 basename 取名（原有行为）；
        /// Some 时按这个名字落地，不必和本地文件名一致（AI/MCP `copy_to_remote` 改名用）。
        remote_name: Option<String>,
        policy: ConflictPolicy,
    },
    /// AI/MCP 调用方机器提供的单文件上传。`source` 是 Unix socket 上的原始字节流，
    /// 不会经过 JSON-RPC 或模型上下文；`size` 用于精确校验，防止截断流被误报成功。
    UploadFromMcp {
        id: u64,
        source: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
        size: u64,
        remote_path: String,
    },
    /// AI/MCP `copy_from_remote` 的对称方向：把远端单文件流式下载回运行 ishell-mcp 的调用方
    /// 机器。worker 探测远端路径后，经 `download_sink` 直接回一个结果：`Ok` 携带「文件大小 +
    /// 内存管道读端」交给 `mcp_bridge::handle_conn` 写响应头后转发字节；`Err`（目录/远端不可
    /// 访问）则携带错误信息，由 `handle_conn` 直接回一条普通错误响应——这条通道自带成功/
    /// 失败两种结果，不需要额外经 `WorkerEvent`/`resp_tx` 绕一圈。
    DownloadToMcp {
        id: u64,
        remote_path: String,
        download_sink: tokio::sync::oneshot::Sender<Result<DownloadStreamSource, String>>,
    },
    /// 跨会话拷贝-中转模式（源会话侧）：把远端单文件读到 `writer` 这条内存管道里，探测到
    /// 大小后先经 `WorkerEvent::RelaySourceReady` 上报，让 App 层把 size 转告目标会话；
    /// 目录/远端不可访问时直接经 `WorkerEvent::TransferDone{ok:false,..}` 报错。
    RelayReadFile {
        id: u64,
        remote_path: String,
        writer: tokio::io::DuplexStream,
    },
    /// 跨会话拷贝-中转模式（目标会话侧）：把 `reader` 管道里的字节写入远端单文件，
    /// 是 `UploadFromMcp` 的直接复用（同样的分块/精确长度校验语义）。
    RelayWriteFile {
        id: u64,
        remote_path: String,
        size: u64,
        reader: tokio::io::DuplexStream,
    },
    /// 跨会话拷贝-直连优先模式（目标会话侧）：临时把一次性公钥追加进这台主机的
    /// authorized_keys，让源主机能免密直连过来。仅在尝试直连时使用，完成后
    /// （无论直连成功与否）都会紧跟一条 `UntrustTempKey` 撤销这次临时信任。
    TrustTempKey { op_id: u64, pub_key_line: String },
    /// 撤销 `TrustTempKey` 建立的临时信任（按 marker 注释精确匹配删除那一行）。
    UntrustTempKey { op_id: u64, marker: String },
    /// 跨会话拷贝-直连优先模式（源会话侧）：把临时私钥投放到本机、直接 scp/rsync 到目标
    /// 主机，不经过运行 iShell 的机器中转。主机密钥策略固定 accept-new——这是程序化的
    /// 一次性操作，没有人工确认目标指纹的界面。`cancel` 用于 App 层判定直连尝试超时后
    /// 主动放弃（源会话仍可能已经在传输数据，这时不应该被打断，见 mcp_bridge.rs 的说明）。
    DirectRelayCopy {
        op_id: u64,
        src_path: String,
        dest_user: String,
        dest_host: String,
        dest_port: u16,
        dest_path: String,
        priv_key_pem: Vec<u8>,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
    /// 取消某个传输任务（进行中或排队中）
    CancelTransfer(u64),
    /// 新建目录
    Mkdir(String),
    /// 新建空文件
    CreateFile(String),
    /// 修改权限（八进制低 9 位）
    Chmod { path: String, mode: u32 },
    /// 批量删除文件/目录：一条 rm 处理所有路径（单通道），避免多文件并发开过多 SSH 通道被拒
    DeleteMany { paths: Vec<String> },
    /// 重命名 / 移动
    Rename { from: String, to: String },
    /// 远端批量复制 / 移动到目标目录（经 shell 执行 cp -a / mv）
    CopyMove {
        srcs: Vec<String>,
        dest_dir: String,
        do_move: bool,
        /// 目标目录里已有同名项时怎么办。与文件传输共用同一个设置（`App::conflict_policy`）：
        /// 用户在传输窗口里选的是「目标已存在时的默认处理」，同机粘贴/拖拽同样是"目标已存在"，
        /// 没有理由只在传输时守规矩、在这里闷头覆盖。
        policy: ConflictPolicy,
    },
    /// 跨主机「直传」：在源主机上直接用 rsync/scp 把 srcs 推到目标主机 dest（数据不经本地）。
    /// 仅目标为「无口令密钥」认证时可用；key_path 为本地（本进程可直接读）的 B 私钥路径，
    /// worker 会临时上传到源主机 /tmp（0600）供 ssh 使用、用完即删。失败由上层提示转中转。
    DirectTransfer(Box<DirectSpec>),
    /// 键盘交互认证：用户对服务器提示的逐项回答（顺序与 prompts 一致）
    KbdResponse(Vec<String>),
    /// 读取文本文件内容（用于编辑器打开）；force=true 时放宽大小限制。id 关联占位标签的下载进度。
    /// encoding：Some = 不探测、按指定编码解码（编辑器「按编码重新打开」）；None = 自动探测。
    ReadFile {
        id: u64,
        path: String,
        force: bool,
        encoding: Option<String>,
    },
    /// 跟随读取（tail -f）：从 offset 读到文件末尾（单次上限 512KB）。
    /// offset = u64::MAX 表示初始化——只返回当前文件大小、不读数据。
    TailFile { path: String, offset: u64 },
    /// 读取图片文件原始字节（用于看图工具打开）
    ReadImage { path: String },
    /// 查询 PDF 页数（远端 pdfinfo）。id 关联编辑器窗口的占位标签；
    /// 未装 poppler 等失败走 FileLoadFailed（移除占位 + 提示）。
    PdfInfo { id: u64, path: String },
    /// 渲染 PDF 单页为 PNG（远端 pdftoppm 输出到 stdout）
    PdfPage { path: String, page: u32, dpi: u32 },
    /// PDF 全文查找（远端 pdftotext，按换页符定位页码；不分大小写）
    PdfSearch { path: String, query: String },
    /// 读取文档原始字节（docx 查看器）。id 关联占位标签，进度复用 FileLoadProgress。
    ReadDoc { id: u64, path: String },
    /// 写回文本文件内容（保存）。content 为内部 LF 文本，worker 按 eol 还原行尾、按 encoding 编码后写入。
    /// expect_mtime≠0 且与远端当前 mtime 不一致且 !force 时，判定外部已改动、拒绝写入并回报冲突。
    /// id 关联发起方（编辑器标签的 tid，或 AI/MCP write_file 的请求 id）：回报的
    /// FileSaved/FileSaveFailed/FileSaveConflict 都带同一个 id，按 id 而不是 path 字符串
    /// 匹配——同一路径可能同时有编辑器手动保存和 AI 写入两路请求，仅按 path 匹配会串档。
    WriteFile {
        id: u64,
        path: String,
        content: String,
        encoding: String,
        eol: Eol,
        expect_mtime: u32,
        force: bool,
    },
    /// 查询进程详情（cmdline / cwd / exe）
    ProcDetail(u32),
    /// 强制结束进程（kill -9）
    KillProc(u32),
    /// 新增端口转发
    AddForward(ForwardSpec),
    /// 移除端口转发
    RemoveForward(u64),
    /// 主动断开
    Disconnect,
    /// 占用分析：只统计一层、按名称搜索，或列出磁盘。`cancel` 置位后结果作废，本地遍历会停。
    UsageQuery {
        id: u64,
        kind: crate::usage::UsageKind,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
        /// 已扫描的条目数。worker 侧随走随加，界面按帧读出来显示进度；轻量查询不用管。
        progress: std::sync::Arc<std::sync::atomic::AtomicU64>,
    },
    /// 把内嵌的 `ishell-mcp` 代理二进制部署到这台服务器（见 `crate::mcp_embed`）。
    /// 结果经 `WorkerEvent::McpAgentDeployed` 回报。
    DeployMcpAgent,
    /// 侧栏「启用 Claude 监控」：在这台服务器上装 statusline 脚本并登记进 `~/.claude/settings.json`
    /// （见 `ssh::claude_install`）。结果经 `WorkerEvent::ClaudeMonitorInstalled` 回报。
    InstallClaudeMonitor,
    /// 结束远端一个 iShell 持久会话（`tmux -L ishell kill-session`）。worker 在命令循环里**内联**
    /// 执行完才处理下一条命令，所以紧随其后的 `Disconnect` 一定在 kill 之后。结果经 `TmuxKilled` 回报。
    KillTmuxSession { name: String },
}

/// `DownloadToMcp` 探测到非目录文件后，一次性交给 `mcp_bridge::handle_conn` 的「文件大小 +
/// 内存管道读端」：handle_conn 写一行 JSON 响应头（含 size）后，直接把 reader 里的字节转发
/// 进 socket，不落地 iShell 宿主机磁盘。
pub struct DownloadStreamSource {
    pub size: u64,
    pub reader: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
    /// 字节流的**最终判定**：worker 把文件读完（或中途出错）之后经这里回一条结果。
    ///
    /// 必须有这条通道，否则 `size` 是一个无法被推翻的承诺：它取自传输**开始前**的
    /// `metadata`，而远端文件可能正在增长。读到 EOF 时 worker 就算发现「实际读出的字节数
    /// 和 size 对不上」，此刻 socket 上的字节早已发完、对端也早已按 size 收满并认定成功，
    /// worker 再 bail 也无处可说——调用方拿到的是一个「成功」的、被静默截断的文件。
    /// 有了它，`handle_conn` 会在字节流之后再写一行 trailer，对端据此决定换入还是报错。
    pub outcome: tokio::sync::oneshot::Receiver<Result<(), String>>,
}

/// 跨主机直传的目标主机参数（由 UI 据目标会话配置构造，交源会话 worker 执行）。
#[derive(Clone, Debug)]
pub struct DirectSpec {
    /// 源会话里登记的传输 id（进度/完成事件回到源会话）
    pub id: u64,
    /// 源主机上的待传绝对路径
    pub srcs: Vec<String>,
    pub dest_user: String,
    pub dest_host: String,
    pub dest_port: u16,
    /// 目标主机上的目标目录
    pub dest_dir: String,
    /// 本地 B 私钥文件路径（worker 同进程可直接读，再临时投放到源主机）
    pub key_path: String,
    /// 展示名（首个条目名 + 数量），用于传输行标题
    pub label: String,
    /// true：本机 known_hosts 已有该目标 → 远端 ssh 用 StrictHostKeyChecking=yes；
    /// false：用户已确认首次 TOFU → 用 accept-new（仅首次自动信任）。
    pub dest_host_known: bool,
    /// 本机 `~/.ssh/known_hosts` 中匹配目标主机的公钥行；投放为源机临时 `known_hosts`
    /// 以配合 `StrictHostKeyChecking=yes` 真正校验目标指纹。
    pub dest_known_hosts: Vec<String>,
    /// 目标已存在时的冲突策略。
    pub policy: ConflictPolicy,
}

/// 端口转发类型。
#[derive(Clone, Debug)]
pub enum ForwardKind {
    /// 本地转发：本地端口 -> 远端 host:port（`ssh -L`）
    Local {
        remote_host: String,
        remote_port: u16,
    },
    /// 动态转发：本地 SOCKS5 代理（`ssh -D`）
    Dynamic,
    /// 远端转发：远端监听 bind → 连回本机 local_host:local_port（`ssh -R`）
    Remote { local_host: String, local_port: u16 },
}

/// 一条端口转发配置。
#[derive(Clone, Debug)]
pub struct ForwardSpec {
    pub id: u64,
    /// 本地监听地址（默认 127.0.0.1）
    pub bind_host: String,
    pub bind_port: u16,
    pub kind: ForwardKind,
    /// 自动反向隧道：被拒且端口被占用时认旧连接、按节奏重试（见 `ssh::tunnel`）。手动转发为 false。
    pub retry_when_busy: bool,
    /// 自动反向隧道：之前持有这条隧道的连接在服务器上的进程；端口被占着时可结束它（服务器端再核对）。
    pub stale: Option<ServerProc>,
}

/// 服务器上一条 SSH 连接的进程：进程号加启动时间（`/proc/<pid>/stat` 第 22 列），
/// 进程号被系统回收再分配给别的进程时，启动时间就对不上了。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerProc {
    pub pid: u32,
    pub start: u64,
}

/// 自动反向隧道的状态（`WorkerEvent::TunnelState`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TunnelPhase {
    /// 已在服务器上监听；`server_proc` 是本连接在服务器上的进程（查不到为 None）
    Listening { server_proc: Option<ServerProc> },
    /// 端口被占用，正在清理旧连接或等待释放
    Waiting,
    /// 最终失败（不再自动重试）
    Failed,
}

/// Worker -> UI 事件。
#[derive(Debug)]
pub enum WorkerEvent {
    /// 状态文本（连接中、认证中等）
    Status(String),
    /// 连接并打开 shell 成功
    Connected,
    /// 交互 shell 进程退出（`exit N`、shell 崩溃等），携带通道上报的退出码。
    /// 排在 EOF/Disconnected 之前到达：此时排队的哨兵注定不会再打印，UI 可用这个退出码
    /// 直接给挂起的 AI 运行收尾（finished=true），而不是等断线后报一句笼统的「已断线」。
    ShellExited(i32),
    /// 连接断开（携带原因）
    Disconnected(String),
    /// 来自远程 shell 的原始字节，喂给 vt100 解析器
    TerminalData(Vec<u8>),
    /// 这条连接的 MCP 登记结果：`true` = 已在服务器上给这个登录 shell 写好会话文件（在它里面启动的
    /// AI 能连上这台 iShell）；`false` = 登记失败（原因另有一条 `Status` 以 ⚠ 开头）。
    McpBound(bool),
    /// 远端是否支持 Linux /proc 系统监控（连接后探测一次）
    MonitorSupport(bool),
    /// 目录列表结果。`gen` 原样回传自对应的 `ListDir` 请求，UI 据此丢弃乱序/陈旧结果；
    /// `req_path` 为规范化前的原始请求路径，供 UI 精确匹配软链导航而不被并发祖先列举误劫持。
    DirListing {
        req_path: Option<String>,
        path: String,
        entries: Vec<FileEntry>,
        gen: u64,
    },
    /// 目录列举失败。`retryable`=true 表示会话级错误（弱网/SFTP 通道重连中），UI 应保留
    /// loading 并稍后自动重试；=false 表示路径级错误（不存在/无权限），UI 标记该路径无效。
    DirListFailed {
        path: String,
        message: String,
        retryable: bool,
    },
    /// 未知主机请 UI 确认指纹（TOFU）；changed=true 表示主机密钥**已变更**（更危险）
    HostKeyPrompt {
        host: String,
        fingerprint: String,
        changed: bool,
    },
    /// 键盘交互认证：服务器下发一组提示，请 UI 收集回答后回 `KbdResponse`
    /// prompts 每项为 (提示文本, 是否回显)；echo=false 的项应做密码遮蔽
    KbdPrompt {
        name: String,
        instructions: String,
        prompts: Vec<(String, bool)>,
    },
    /// 文本文件已读取，填充对应占位编辑器标签（id 与 ReadFile 一致）。
    /// content 已按探测到的编码解码、行尾统一为 LF；encoding/eol 用于保存时还原；mtime 用于外部改动检测。
    FileOpened {
        id: u64,
        path: String,
        content: String,
        encoding: String,
        eol: Eol,
        mtime: u32,
        /// 文件的原始字节数（跟随模式从这里接着读）
        size: u64,
        /// 解码时有字节认不出来（已替换成 U+FFFD）：内存里的内容编不回原文件
        lossy: bool,
    },
    /// 保存成功（携带新的 mtime，编辑器据此更新，避免下次保存误判为外部改动）。
    /// id 与发起的 WriteFile 一致，按 id 匹配发起方（不止 path，避免同路径多个发起方串档）。
    /// size = 写入的字节数。
    FileSaved {
        id: u64,
        path: String,
        mtime: u32,
        size: u64,
        /// 所在目录不可写、建不了临时文件，这次是直接覆盖写原文件的（非原子）：UI 要提示
        in_place: bool,
    },
    /// 保存写入进度（驱动编辑器标签的「珊瑚→绿」保存动画，跟随实际上传速度）
    FileSaveProgress { path: String, done: u64, total: u64 },
    /// 保存时检测到文件已被外部修改（未写入）；UI 提示用户是否覆盖
    FileSaveConflict { id: u64, path: String },
    /// 保存失败（网络/权限/磁盘等）：标签保持未保存状态并提示
    FileSaveFailed {
        id: u64,
        path: String,
        message: String,
    },
    /// `DeployMcpAgent` 的结果。成功时 `message` 是远端可执行文件的绝对路径
    /// （UI 据此把注册命令打进终端）；失败时是给用户看的原因。
    McpAgentDeployed { ok: bool, message: String },
    /// `InstallClaudeMonitor` 的结果；`message` 是给用户看的说明。
    ClaudeMonitorInstalled { ok: bool, message: String },
    /// `KillTmuxSession` 的结果；`message` 是给用户看的说明。
    TmuxKilled { name: String, ok: bool, message: String },
    /// 打开时发现文件实际大小超限（列表里的旧大小已过时）：请 UI 弹「打开大文件」确认，可强制打开
    FileTooLarge { id: u64, path: String, size: u64 },
    /// 跟随读取返回：data 为新增原始字节（可能为空）；offset 为下次读取起点；
    /// truncated = 文件被截断/轮转（此时 offset 已重置为新大小）
    FileTail {
        path: String,
        /// 这次读取的起点（即请求里的 offset）。UI 只收起点与当前位置一致的回包：超时重发后
        /// 新旧两个回包都会到，不核对的话同一段内容会被追加两次。
        from: u64,
        data: Vec<u8>,
        offset: u64,
        truncated: bool,
    },
    /// PDF 页数查询成功（失败走 FileLoadFailed）。id 与占位标签对应。
    /// `path` 供 UI 校验/日志（当前按 id 关联占位标签，字段保留）。
    PdfInfo {
        id: u64,
        #[allow(dead_code)]
        path: String,
        pages: u32,
    },
    /// PDF 单页渲染结果（PNG 字节；空表示该页渲染失败）
    PdfPage {
        path: String,
        page: u32,
        data: Vec<u8>,
    },
    /// PDF 查找结果：命中 (页码, 该页首个命中行片段)；message=失败原因（如缺 pdftotext）
    PdfSearch {
        path: String,
        #[allow(dead_code)]
        query: String,
        hits: Vec<(u32, String)>,
        message: Option<String>,
    },
    /// 文档原始字节已读取（docx 查看器）。id 与占位标签对应。
    DocOpened {
        id: u64,
        #[allow(dead_code)]
        path: String,
        data: Vec<u8>,
    },
    /// 文本文件下载进度（驱动占位标签上的珊瑚色进度条）
    FileLoadProgress { id: u64, done: u64, total: u64 },
    /// 文本文件打开失败（移除占位标签 + 提示）
    FileLoadFailed { id: u64, message: String },
    /// 图片文件已读取（原始字节），打开看图工具
    ImageOpened { path: String, data: Vec<u8> },
    /// 一次文件操作成功完成（携带提示文本与需要刷新的目录）
    OpDone {
        message: String,
        refresh_dir: Option<String>,
    },
    /// 传输开始（携带总字节数与方向）
    TransferStart {
        id: u64,
        name: String,
        total: u64,
        dir: TransferDir,
        local: Option<String>,
    },
    /// 传输进度（已完成字节）
    TransferProgress { id: u64, done: u64 },
    /// 传输阶段提示（如「打包中…」「解包中…」「直传中…」）；空串表示清除提示。
    /// 在传输进行中（ok=None）于详情行替代字节读数显示，让长耗时的非传输阶段对用户可见。
    TransferNote { id: u64, note: String },
    /// 传输结束
    TransferDone {
        id: u64,
        ok: bool,
        /// 是否因冲突策略 `ConflictPolicy::Skip` 被跳过（剪切粘贴据此判断是否保留源，不依赖文案前缀）。
        skipped: bool,
        message: String,
        refresh_dir: Option<String>,
    },
    /// 跨会话拷贝-中转模式：源会话侧探测远端路径的结果。`Ok(size)` 通知 App 层可以把
    /// `size` 转告目标会话、下发 `RelayWriteFile`（目标会话在此之前不知道文件大小）；
    /// `Err(message)`（目录/远端不可访问）此时还没有 `TransferStart` 过，App 层直接据此
    /// 判定整个跨会话拷贝失败，不需要等任何 `TransferDone`。
    RelaySourceResult {
        id: u64,
        result: Result<u64, String>,
    },
    /// `TrustTempKey` 的执行结果。
    TempKeyTrusted {
        op_id: u64,
        ok: bool,
        message: String,
    },
    /// `UntrustTempKey` 已执行完（结果不影响主流程成败判定，仅供日志）。
    /// 临时公钥撤销的结果。`ok=false` 时 `message` 是原因——**必须让用户看见**：
    /// 撤销失败意味着一把带 `restrict` 的临时公钥留在了目标机的 `~/.ssh/authorized_keys` 里。
    TempKeyUntrusted {
        op_id: u64,
        ok: bool,
        message: String,
    },
    /// `DirectRelayCopy` 已经真正开始跑 scp/rsync 传输数据（SSH 连接和认证都已成功）——
    /// App 层收到后应解除直连尝试的短超时窗口，改用整个操作的总超时，避免大文件直连
    /// 一半被误杀。
    DirectRelayStarted { op_id: u64 },
    /// `DirectRelayCopy` 的最终结果。
    DirectRelayDone {
        op_id: u64,
        ok: bool,
        message: String,
    },
    /// 进程详情返回
    ProcDetail {
        pid: u32,
        cmd: String,
        cwd: String,
        exe: String,
    },
    /// 端口转发状态更新（监听中 / 失败原因）
    ForwardStatus { id: u64, ok: bool, message: String },
    /// 自动反向隧道的状态；手动转发仍用 `ForwardStatus`。
    TunnelState { id: u64, phase: TunnelPhase, message: String },
    /// 错误提示
    Error(String),
    /// 占用分析的一次结果。`id` 对不上窗口里当前那次请求的，直接丢掉。
    UsageReady {
        id: u64,
        result: Result<crate::usage::UsageBody, String>,
    },
}

/// 传输方向。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferDir {
    Upload,
    Download,
}

/// 行尾风格（编辑器内部统一用 LF，保存时按原文件还原）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Eol {
    Lf,
    Crlf,
}

/// 远程系统信息快照（由 worker 解析远程命令输出得到）。
#[derive(Clone, Debug, Default)]
pub struct SysInfo {
    pub hostname: String,
    pub ip: String,
    pub os: String,
    pub uptime: String,
    pub load: [f32; 3],
    /// 总体 CPU 使用率 0..100
    pub cpu_percent: f32,
    /// 每核心使用率 0..100
    pub cpu_cores: Vec<f32>,
    /// 内存（KB）
    pub mem_total_kb: u64,
    pub mem_used_kb: u64,
    pub swap_total_kb: u64,
    pub swap_used_kb: u64,
    /// 网络瞬时速率（字节/秒）—— 所有网卡之和（默认「全部」）
    pub net_rx_bps: f64,
    pub net_tx_bps: f64,
    /// 各网卡的瞬时速率
    pub nets: Vec<NetIface>,
    pub disks: Vec<DiskInfo>,
    pub procs: Vec<ProcInfo>,
    /// GPU 列表（无 NVIDIA GPU 或无 nvidia-smi 时为空）
    pub gpus: Vec<GpuInfo>,
    /// 远端的 Claude Code 概况。None = 远端没有 `~/.claude/sessions`（没装 Claude），侧栏不显示该区域。
    pub claude: Option<ClaudeInfo>,
    /// 远端 `tmux -L ishell` 上的持久会话（见 `ssh::tmux_probe`）。空 = 没有或没装 tmux，侧栏不显示该区域。
    pub tmux: Vec<TmuxSessionInfo>,
}

/// 侧栏「tmux 会话」区域的一行。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TmuxSessionInfo {
    pub name: String,
    /// 当前连着这个会话的客户端数；0 = 闲置
    pub attached: u32,
    /// 最后活动时间（纪元秒）
    pub activity: u64,
    /// 当前窗格在运行的程序（如 `bash`、`claude`）
    pub command: String,
}

/// 侧栏「Claude」区域的数据（见 `ssh::claude_probe`）。
#[derive(Clone, Debug, Default)]
pub struct ClaudeInfo {
    /// iShell 的 statusline 脚本是否已装在这台服务器上。
    pub installed: bool,
    /// 账号额度：所有会话共用，取最近一次 statusline 刷新的那份。还没有任何刷新时为 None。
    pub limits: Option<ClaudeLimits>,
    /// 这台服务器上正在运行的每个 claude 进程。
    pub sessions: Vec<ClaudeSession>,
}

#[derive(Clone, Debug, Default)]
pub struct ClaudeLimits {
    /// 5 小时会话窗口
    pub five_hour: Option<ClaudeWindow>,
    /// 7 天窗口
    pub seven_day: Option<ClaudeWindow>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaudeWindow {
    /// 已用百分比 0..100
    pub used_percent: f32,
    /// 重置时刻（UTC 纪元秒）。已过的窗口由显示层标成「已重置」，这里原样保留。
    pub resets_at: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct ClaudeSession {
    pub name: String,
    /// Claude 会话文件里的原始状态：`busy` / `idle` / `waiting` …
    pub status: String,
    /// 模型显示名（如 `Opus 5.5`）；这个会话还没刷新过 statusline 时为 None。
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// 单块 GPU 信息（来自 nvidia-smi）。
#[derive(Clone, Debug)]
pub struct GpuInfo {
    pub index: u32,
    pub name: String,
    /// 使用率 0..100
    pub util: f32,
    pub mem_used_mb: u64,
    pub mem_total_mb: u64,
}

#[derive(Clone, Debug)]
pub struct NetIface {
    pub name: String,
    pub rx_bps: f64,
    pub tx_bps: f64,
}

#[derive(Clone, Debug)]
pub struct DiskInfo {
    pub mount: String,
    pub total_kb: u64,
    /// df 报告的「真实可用」（已扣除 root 保留块），并非 total-used
    pub avail_kb: u64,
    pub percent: f32,
}

#[derive(Clone, Debug)]
pub struct ProcInfo {
    pub pid: u32,
    pub name: String,
    pub cpu: f32,
    pub mem: f32,
}

/// SFTP 目录条目。
#[derive(Clone, Debug)]
pub struct FileEntry {
    pub name: String,
    pub is_dir: bool,
    pub is_link: bool,
    pub size: u64,
    /// 修改时间（unix 秒），0 表示未知
    pub mtime: u64,
    /// 权限位（八进制低位），用于展示 rwx 字符串
    pub perm: u32,
    pub owner: String,
    /// 符号链接跟随解析出的「规范目标绝对路径」。仅 `is_link` 时尝试填充：
    /// 解析成功（目标存在）为 `Some`，断链 / 未解析为 `None`。
    pub link_target: Option<String>,
    /// 该符号链接最终指向一个目录（用于「跟随进入」判定与图标着色）。
    pub link_dir: bool,
}

#[cfg(test)]
mod conflict_policy_tests {
    use super::ConflictPolicy;

    /// 这个枚举是**持久化**的（`store::save_conflict_policy` 写字符串、启动时读回），
    /// 而且自这一轮起它不只管传输，还管同机粘贴/拖拽移动——写进去读不回来，用户的选择就
    /// 静默变回「覆盖」，而「覆盖」恰恰是破坏性最大的那个。三行测试，守的是这个。
    #[test]
    fn as_str_and_from_str_round_trip() {
        for p in [
            ConflictPolicy::Overwrite,
            ConflictPolicy::Skip,
            ConflictPolicy::Rename,
        ] {
            assert_eq!(
                ConflictPolicy::from_str(p.as_str()),
                p,
                "{p:?} 存成 {:?} 之后读不回来",
                p.as_str()
            );
        }
    }

    /// 认不出来的值（配置文件被手改坏、或将来新增了本版本不认识的策略）必须落到
    /// **默认值**上，而不是 panic 或落到某个随机分支。
    #[test]
    fn unknown_values_fall_back_to_the_default() {
        for s in ["", "OVERWRITE", "skip ", "什么", "0"] {
            assert_eq!(
                ConflictPolicy::from_str(s),
                ConflictPolicy::Overwrite,
                "输入 {s:?}"
            );
        }
    }

    /// `Default` 必须和 `from_str` 的兜底一致——两处各写各的，迟早会分叉。
    #[test]
    fn default_matches_the_from_str_fallback() {
        assert_eq!(
            ConflictPolicy::default(),
            ConflictPolicy::from_str("说不出的东西")
        );
    }
}

#[cfg(test)]
mod tmux_name_tests {
    use super::{is_ishell_tmux_name, tmux_session_name};

    #[test]
    fn ishell_tmux_name_check() {
        assert!(is_ishell_tmux_name("ishell-a-1"));
        assert!(is_ishell_tmux_name("ishell-wjz_139_84_174_96-2"));
        for bad in ["ishell-", "ishell-a'b", "foo-1", "", "ishell-a b", "ishell-a;rm"] {
            assert!(!is_ishell_tmux_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn tmux_name_ascii() {
        assert_eq!(tmux_session_name("印度 VPS", "wjz", "1.2.3.4", 1), "ishell-VPS-1");
    }

    #[test]
    fn tmux_name_empty_label() {
        assert_eq!(tmux_session_name("", "wjz", "1.2.3.4", 2), "ishell-wjz_1_2_3_4-2");
    }

    #[test]
    fn tmux_name_quotes() {
        assert_eq!(tmux_session_name("a'b\"c;d", "u", "h", 1), "ishell-a_b_c_d-1");
    }

    #[test]
    fn tmux_name_all_non_ascii_falls_back() {
        assert_eq!(tmux_session_name("印度", "wjz", "vps.example", 1), "ishell-wjz_vps_example-1");
    }
}
