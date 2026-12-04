use std::path::PathBuf;

use super::paths::config_dir;

/// 设置写入失败的消息队列。这些 setter 是 fire-and-forget、拿不到 UI 句柄，故把失败冒泡进一个
/// 全局队列，由 App 每帧 `take_setting_write_errors()` 取走弹顶部 toast——避免「UI 显示已切换、
/// 实际没落盘（磁盘满/只读/权限）、重启又变回旧值」这种毫无反馈的静默失败。
static WRITE_ERRORS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// 取走并清空累积的设置写入错误（App 帧循环调用，转成顶部 toast）。
pub fn take_setting_write_errors() -> Vec<String> {
    WRITE_ERRORS
        .lock()
        .map(|mut v| std::mem::take(&mut *v))
        .unwrap_or_default()
}

/// 推送一条配置/收藏落盘失败的提示消息（由 App 每帧转成顶部 toast）。
pub(super) fn push_write_error(msg: String) {
    if let Ok(mut v) = WRITE_ERRORS.lock() {
        if v.len() < 16 {
            // 兜底防无限堆积（磁盘持续满 + 用户反复点开关）
            v.push(msg);
        }
    }
}

/// 写一个设置文件（严格原子写入，失败不降级为会截断旧文件的普通写）。失败不再静默吞掉：
/// 既 `log::warn!`，也冒泡进 `WRITE_ERRORS` 让 UI 弹提示。
pub(super) fn write_setting(path: impl AsRef<std::path::Path>, data: impl AsRef<[u8]>) {
    let path = path.as_ref();
    if let Err(e) = super::paths::write_atomic_bytes(path, data.as_ref()) {
        log::warn!("写入设置失败 {}：{e}", path.display());
        let msg = match crate::i18n::current() {
            crate::i18n::Lang::Zh => format!("⚠ 设置未能保存（{}）：{e}", path.display()),
            crate::i18n::Lang::En => format!("⚠ Failed to save setting ({}): {e}", path.display()),
        };
        push_write_error(msg);
    }
}

// ---------- 默认下载目录设置 ----------

fn download_dir_path() -> Option<PathBuf> {
    Some(config_dir()?.join("download_dir"))
}

/// 读取用户设置的默认下载目录（未设置则 None）。
pub fn load_download_dir() -> Option<String> {
    let p = download_dir_path()?;
    let s = std::fs::read_to_string(p).ok()?;
    let s = s.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// 保存默认下载目录。
pub fn save_download_dir(dir: &str) {
    if let Some(p) = download_dir_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        write_setting(p, dir);
    }
}

// ---------- 语言设置 ----------

fn lang_path() -> Option<PathBuf> {
    Some(config_dir()?.join("lang"))
}

/// 读取语言代码（"zh"/"en"），未设置则 None。
pub fn load_lang() -> Option<String> {
    let p = lang_path()?;
    let s = std::fs::read_to_string(p).ok()?.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// 保存语言代码。
pub fn save_lang(code: &str) {
    if let Some(p) = lang_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        write_setting(p, code);
    }
}

// ---------- 强制 X11 后端（修复 Wayland 下输入法失效） ----------

fn force_x11_path() -> Option<PathBuf> {
    Some(config_dir()?.join("force_x11"))
}

/// 是否强制走 X11（XWayland）：Wayland 下 winit 类应用 fcitx 输入法常失效，
/// 清空 WAYLAND_DISPLAY 改走 X11 的 XIM 可修复。文件内容 "1" 为开启。
pub fn load_force_x11() -> bool {
    force_x11_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.trim() == "1")
        .unwrap_or(false)
}

/// 保存「强制 X11」开关（下次启动生效）。
pub fn save_force_x11(on: bool) {
    if let Some(p) = force_x11_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        write_setting(p, if on { "1" } else { "0" });
    }
}

fn osc7_consent_path() -> Option<PathBuf> {
    Some(config_dir()?.join("osc7_consent"))
}

/// 是否已同意「自动向 shell 注入 OSC 7 上报」（同意一次后续静默注入）。
pub fn load_osc7_consent() -> bool {
    osc7_consent_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.trim() == "1")
        .unwrap_or(false)
}

/// 保存 OSC 7 注入同意标志。
pub fn save_osc7_consent(on: bool) {
    if let Some(p) = osc7_consent_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        write_setting(p, if on { "1" } else { "0" });
    }
}

fn osc52_allow_path() -> Option<PathBuf> {
    Some(config_dir()?.join("osc52_allow"))
}

/// 是否允许终端里的程序通过 OSC 52 写本机剪贴板。默认允许——远端 nvim / tmux 的「复制」
/// 靠的就是它；不放心让远端输出碰剪贴板的可以关掉。
pub fn load_osc52_allow() -> bool {
    osc52_allow_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.trim() != "0")
        .unwrap_or(true)
}

pub fn save_osc52_allow(on: bool) {
    if let Some(p) = osc52_allow_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        write_setting(p, if on { "1" } else { "0" });
    }
}

/// AI 通知的范围。默认 `NeedsInput`——「任务完成」那类每轮都来的提醒最吵，而真正不能错过的
/// 是「AI 在等你确认」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiNotifyMode {
    /// 完全关闭
    Off,
    /// 只提醒「需要人干涉」（等待确认/等待输入）
    NeedsInput,
    /// 全部提醒（含任务完成）
    All,
}

impl AiNotifyMode {
    fn code(self) -> &'static str {
        match self {
            AiNotifyMode::Off => "off",
            AiNotifyMode::NeedsInput => "need",
            AiNotifyMode::All => "all",
        }
    }
    fn from_code(s: &str) -> Self {
        match s.trim() {
            "off" => AiNotifyMode::Off,
            "all" => AiNotifyMode::All,
            _ => AiNotifyMode::NeedsInput,
        }
    }
}

fn ai_notify_mode_path() -> Option<PathBuf> {
    Some(config_dir()?.join("ai_notify_mode"))
}

/// 进程内缓存：与 `MCP_CONSENT_CACHE` 同理——每条终端通知到达都要查一次，不该每次读盘。
/// `-1` = 还没读过盘。
static AI_NOTIFY_CACHE: std::sync::atomic::AtomicI8 = std::sync::atomic::AtomicI8::new(-1);

pub fn load_ai_notify_mode() -> AiNotifyMode {
    use std::sync::atomic::Ordering;
    match AI_NOTIFY_CACHE.load(Ordering::Relaxed) {
        0 => AiNotifyMode::Off,
        1 => AiNotifyMode::NeedsInput,
        2 => AiNotifyMode::All,
        _ => {
            let m = ai_notify_mode_path()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .map(|s| AiNotifyMode::from_code(&s))
                .unwrap_or(AiNotifyMode::NeedsInput);
            AI_NOTIFY_CACHE.store(
                match m {
                    AiNotifyMode::Off => 0,
                    AiNotifyMode::NeedsInput => 1,
                    AiNotifyMode::All => 2,
                },
                Ordering::Relaxed,
            );
            m
        }
    }
}

pub fn save_ai_notify_mode(m: AiNotifyMode) {
    AI_NOTIFY_CACHE.store(
        match m {
            AiNotifyMode::Off => 0,
            AiNotifyMode::NeedsInput => 1,
            AiNotifyMode::All => 2,
        },
        std::sync::atomic::Ordering::Relaxed,
    );
    if let Some(p) = ai_notify_mode_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        write_setting(p, m.code());
    }
}

fn ime_follow_caret_path() -> Option<PathBuf> {
    Some(config_dir()?.join("ime_follow_caret"))
}

/// 「输入法候选框跟随光标」的出厂默认值。
const IME_FOLLOW_CARET_DEFAULT: bool = true;

static IME_FOLLOW_CACHE: std::sync::atomic::AtomicI8 = std::sync::atomic::AtomicI8::new(-1);

/// 是否把光标位置上报给输入法（让候选框跟着光标走）。
///
/// # 关掉它能治什么
///
/// X11 上这个上报最终会走到 `XSetICValues`——**同步的 XIM 请求**：Xlib 把它发给输入法进程
/// 之后就 `poll(timeout=-1)` 等回复，而 **Xlib 对 XIM 没有超时**。这个调用发生在 winit 的
/// 事件循环线程上，也就是画界面的那个线程。fcitx 只要在某一次请求中途没了（崩溃、重启、
/// 远程桌面会话切换/重连），这个线程就永远停在那儿，整个界面冻住。用户实测抓到的栈正是：
///
/// ```text
/// poll → _XReadEvents → XIfEvent → _XimRead → XSetICValues
///      → winit::…::ImeContext::set_spot → eframe::run_native
/// ```
///
/// winit 只在**坐标真的变了**时才发这条请求（`ime/context.rs::set_spot` 自带去重）。
/// 所以把这个开关关掉、让 iShell 恒定上报同一个坐标，`XSetICValues` 就一次都不会再发出去,
/// 这条卡死路径直接消失。代价只是候选框不跟着光标跑（停在输入区左上角），中文照常能打。
///
/// 默认开：本机 X11/Wayland 上 fcitx 健康时跟随光标体验更好，卡死只在远程桌面这类
/// 输入法容易半路没掉的环境里出现。真卡住过一次的话，`crate::stall` 会自动把它关掉。
pub fn load_ime_follow_caret() -> bool {
    use std::sync::atomic::Ordering;
    match IME_FOLLOW_CACHE.load(Ordering::Relaxed) {
        0 => false,
        1 => true,
        _ => {
            let on = ime_follow_caret_path()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .map(|s| s.trim() == "1")
                .unwrap_or(IME_FOLLOW_CARET_DEFAULT);
            IME_FOLLOW_CACHE.store(on as i8, Ordering::Relaxed);
            on
        }
    }
}

/// 保存「输入法候选框跟随光标」开关。
///
/// **会被卡死看门狗从后台线程调用**（见 `crate::stall`），所以只碰自己的缓存和自己那个
/// 文件，不依赖任何 UI 状态。
pub fn save_ime_follow_caret(on: bool) {
    IME_FOLLOW_CACHE.store(on as i8, std::sync::atomic::Ordering::Relaxed);
    if let Some(p) = ime_follow_caret_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        write_setting(p, if on { "1" } else { "0" });
    }
}

fn mcp_consent_path() -> Option<PathBuf> {
    Some(config_dir()?.join("mcp_consent"))
}

/// 「允许 AI 通过 MCP 控制终端」的出厂默认值。
const MCP_CONSENT_DEFAULT: bool = true;

/// AI 用 `open_session` 首次拿某条已保存连接**开一个自己的新会话**时，直接放行、不弹确认框。
///
/// 0.21 起这是**内置行为、不再是用户选项**：总开关（`load_mcp_consent`）打开时恒为真。
/// 理由（0.19 起即为默认行为）：AI 干活时会连着开好几个会话，一路点「允许」点到最后
/// 也不再看内容，那道闸门既挡不住什么又把体验拖垮；真正的授权边界是总开关——不开它，
/// socket 根本不监听。
///
/// # 它**管不到**「碰别人的会话」
///
/// 那一档是硬的：AI 只能读写**自己开的**会话，用户自己打开的窗口和其它 AI 的窗口一律拒绝、
/// 没有授权弹窗，**不受本行为影响**（见 `app::mcp_bridge::session_owned_by`）。0.19 一度让这个开关
/// 从那里短路过去，用户明确否掉了：「AI 就算可以任意操作会话，也不能在不授权的情况下操作
/// 用户的会话，AI 只能操作自己开的会话」。
///
/// 它同样**不影响**多开 iShell 时的「点窗口选实例」——那不是权限闸门而是选择器，代理在只有
/// 一个实例（或只有一个 token 匹配者）时本来就直接绑定、不弹窗，只有真的多开才需要用户指认。
pub fn load_mcp_auto_approve() -> bool {
    true
}

/// 是否已开启「允许 AI 通过本地 MCP server 控制终端」。
///
/// **默认开启**（0.19 起）。此前默认关闭、要用户自己去设置里勾一次再重启，几乎每个想用这个
/// 功能的人都要先踩一次「装完发现 AI 连不上」。通道本身仍是本机 Unix socket（0600）+ SSH
/// 反向转发，没有开放任何网络端口；不想要的人在设置里取消勾选即可，取消后写的是显式的 `"0"`，
/// 下面的判定认这个值，不会被「默认开」盖过去。
///
/// AI/MCP 控制开关的进程内缓存：`-1` 未知（还没读过盘），`0`/`1` 已知值。
/// 引入缓存的原因：帧循环要每帧读一次 consent 来决定是否维持 MCP 响应性重绘节奏
///（见 `frame.rs`），而原实现每次 `load_mcp_consent()` 都同步读文件——每帧一次磁盘 I/O
/// 不可接受。开关只经本进程的 `save_mcp_consent` 变更（UI 里唯一入口），故进程内缓存与磁盘
/// 天然一致，无需担心外部改文件不被感知。
static MCP_CONSENT_CACHE: std::sync::atomic::AtomicI8 = std::sync::atomic::AtomicI8::new(-1);

pub fn load_mcp_consent() -> bool {
    use std::sync::atomic::Ordering;
    match MCP_CONSENT_CACHE.load(Ordering::Relaxed) {
        0 => false,
        1 => true,
        _ => {
            // 没有这个文件 = 用户从没表过态 → 用默认值（开）。有文件就严格按里面的值来，
            // 显式关掉的人不会因为默认值变了而被重新打开。
            let on = mcp_consent_path()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .map(|s| s.trim() == "1")
                .unwrap_or(MCP_CONSENT_DEFAULT);
            MCP_CONSENT_CACHE.store(on as i8, Ordering::Relaxed);
            on
        }
    }
}

/// 保存 AI/MCP 控制开关。
pub fn save_mcp_consent(on: bool) {
    // 先更新缓存，保证同帧内后续 `load_mcp_consent()` 立即反映新值（即便写盘失败也以用户
    // 意图为准；写盘失败会经 `write_setting` 冒泡 toast 提示）。
    MCP_CONSENT_CACHE.store(on as i8, std::sync::atomic::Ordering::Relaxed);
    if let Some(p) = mcp_consent_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        write_setting(p, if on { "1" } else { "0" });
    }
}

/// 本进程的 AI/MCP 实例标识：`<pid>-<8 位随机十六进制>`，进程内全局唯一且固定。
///
/// 为什么不是纯 pid：pid 会被系统回收。iShell 退出后若残留了 socket 文件（崩溃、或反向
/// 转发那侧还没来得及清），而后来某个新 iShell 恰好拿到同一个 pid，代理就会认为「我绑定
/// 的那个实例还在」并接着往下发命令——实际上换了一个毫不相干的实例，且不会有任何报错。
/// 随机后缀让这种撞车不可能发生。
///
/// 为什么不持久化到磁盘：绑定关系活在代理进程的内存里，随 AI 客户端一起生灭，跨 iShell
/// 重启保持稳定没有意义；反倒是持久化会让「同机多开」的两个实例共用一个 id，直接摧毁隔离。
/// 这个值只需要在本进程活着期间唯一。
pub fn mcp_instance_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        let mut buf = [0u8; 4];
        // 熵源不可用（极罕见）时退化到纳秒时间戳：仍能保证同机多开的几个实例互不相同，
        // 这正是这段后缀要解决的问题，没必要为此让 iShell 起不来。
        if getrandom::getrandom(&mut buf).is_err() {
            let ns = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            buf = ns.to_le_bytes();
        }
        let hex: String = buf.iter().map(|b| format!("{b:02x}")).collect();
        format!("{}-{}", std::process::id(), hex)
    })
}

/// 本进程独占的 AI/MCP 控制 socket 路径。文件名带上实例标识，这样同机多开的几个 iShell
/// 各自监听各自的 socket，互不覆盖（路径只是个不撞名的名字，代理不会按通配去扫描它）。
///
/// 为什么不是全实例共享一个固定文件名：新实例启动时 remove_file+bind 会顶掉旧实例已经绑定
/// 的 listener——删文件并不会让旧 listener 停止接受连接，但此后所有连到这个路径的请求都会
/// 进新实例，导致旧实例的 SSH 反向转发 MCP 通道被错误地路由到新实例、操作到旧实例都不认识
/// 的会话。每进程一个独立路径从根本上消除这个冲突，不需要任何「探测占用」之类的运行时逻辑。
///
/// 注意这个本机路径不是身份，也不被任何人扫描：本机终端会话里，iShell 把它写进那个 shell 的会话文件
/// （`local/mcp_session.rs`）；远端会话里，反向转发出去的是另一个随机路径（见 `ssh/mod.rs`）。
/// 认人只靠运行密钥（`mcp_run_key`）与握手签发的凭据（见 `src/mcp_protocol.rs`）。
pub fn mcp_socket_path() -> Option<PathBuf> {
    Some(config_dir()?.join(format!("mcp-{}.sock", mcp_instance_id())))
}

static MCP_LISTENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 本进程的 MCP 监听 socket 是否**真的**在监听（绑定成功才置位，见 `app::mcp_bridge::spawn_mcp_listener`）。
///
/// 「允许 AI 控制」开关要重启才开始监听，而反向转发/会话登记只看开关：本次启动时开关是关的、运行中才打开
/// 的话，登记出去的端点后面没有人，agent 连上去只会撞静默断开。没在监听就不登记（并让用户知道要重启）。
pub fn mcp_listening() -> bool {
    MCP_LISTENING.load(std::sync::atomic::Ordering::Acquire)
}

pub fn set_mcp_listening(on: bool) {
    MCP_LISTENING.store(on, std::sync::atomic::Ordering::Release);
}

static MCP_BIND_FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 监听 socket 绑定失败过（本次运行没有 AI 控制）。与「开关关着/运行中才打开」区分：后者是预期内、只需重启，
/// 前者是故障，登记时要让用户看见。
pub fn mcp_bind_failed() -> bool {
    MCP_BIND_FAILED.load(std::sync::atomic::Ordering::Acquire)
}

pub fn set_mcp_bind_failed(on: bool) {
    MCP_BIND_FAILED.store(on, std::sync::atomic::Ordering::Release);
}

static MCP_STARTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 监听任务已排上、但还没绑定成功（也没失败）。`spawn_mcp_listener` 同步置位，绑定成功/失败时清除。
pub fn set_mcp_starting(on: bool) {
    MCP_STARTING.store(on, std::sync::atomic::Ordering::Release);
}

/// 等本进程的 MCP 监听就绪，返回此刻是否在监听。启动时监听任务是异步的（建目录、清旧 socket 之后才
/// 绑定），启动即恢复的标签/本机终端可能比它先连上；一次性判断会把「还没好」误当「没开」，整条连接
/// 就永远不登记。只在「监听已排上」时等（最多 5 秒）；根本没排上（开关关着）立刻返回。
pub async fn await_mcp_listening() -> bool {
    for _ in 0..50 {
        if mcp_listening() {
            return true;
        }
        if !MCP_STARTING.load(std::sync::atomic::Ordering::Acquire) {
            // 清除 MCP_STARTING 之前已先置位 MCP_LISTENING，这里再读一次消除竞态窗口
            return mcp_listening();
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    mcp_listening()
}

/// 本次运行的 **MCP 运行密钥**：iShell 每次启动随机生成一个 256 位密钥，**只放内存、绝不落盘**。
///
/// 它是 iShell 与「从它的终端里启动的 AI 代理」之间唯一的共享秘密，随端点路径一起写进那个登录 shell
/// 的会话文件（`0600`，见 `ssh/mcp_session.rs`），代理沿进程祖先读到它。
/// 代理与 iShell 之间只跑 HMAC 挑战-应答（见 `mcp_protocol` 的认证层），密钥本身永不过线。
///
/// 为什么每次运行一份、且不持久化：
/// - **iShell 重启即作废**：旧进程里已经在跑的 agent 握着旧密钥，新进程认不得它，只能重开——
///   这正是要的语义（agent 的身份跟「那一次 iShell 运行」绑死）；
/// - 没有任何落盘的长期密钥可被拷走、同步、写进共享的 MCP 配置里串台（旧的每安装一份的
///   配对 token 正是这样被写进共享 `~/.claude.json` 而把所有人的 AI 路由到同一台电脑的）；
/// - B、C 两台电脑各自随机，互不相同，不存在「两台共用同一个密钥」的配置同步路径。
///
/// 熵源失败返回 `None`：**不退化成时间戳**（可预测的密钥等于没有密钥）。调用方必须把 `None`
/// 当成「本次运行不提供 MCP 控制」——不监听认证请求、不注入。
pub fn mcp_run_key() -> Option<&'static str> {
    static KEY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    KEY.get_or_init(|| crate::mcp_protocol::random_hex(32)).as_deref()
}

// ---------- 终端配色（多套主题，按索引存储） ----------

fn term_theme_path() -> Option<PathBuf> {
    Some(config_dir()?.join("term_theme"))
}

/// 终端配色索引（0=暖黑 1=暖米 2=近白 3=柔和深 4=经典浅）；未设置默认 1（暖米浅色）。
/// 兼容旧的 `term_dark` 文件（"1"→暖黑0，否则→暖米1）。
pub fn load_term_theme() -> u8 {
    if let Some(v) = term_theme_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| s.trim().parse::<u8>().ok())
    {
        return v;
    }
    if let Some(s) = config_dir()
        .map(|d| d.join("term_dark"))
        .and_then(|p| std::fs::read_to_string(p).ok())
    {
        return if s.trim() == "1" { 0 } else { 1 };
    }
    1
}

/// 保存终端配色索引。
pub fn save_term_theme(i: u8) {
    if let Some(p) = term_theme_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        write_setting(p, i.to_string());
    }
}

// ---------- 传输冲突策略 ----------

fn conflict_policy_path() -> Option<PathBuf> {
    Some(config_dir()?.join("conflict_policy"))
}

/// 读取冲突策略字符串（"overwrite"/"skip"/"rename"），未设置则 None（调用方默认覆盖）。
pub fn load_conflict_policy() -> Option<String> {
    let s = std::fs::read_to_string(conflict_policy_path()?)
        .ok()?
        .trim()
        .to_string();
    (!s.is_empty()).then_some(s)
}

/// 保存冲突策略字符串。
pub fn save_conflict_policy(policy: &str) {
    if let Some(p) = conflict_policy_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        write_setting(p, policy);
    }
}

// ---------- 界面缩放（字体大小） ----------

fn zoom_path() -> Option<PathBuf> {
    Some(config_dir()?.join("zoom"))
}

/// 读取界面缩放系数（egui zoom_factor）；未设置默认 1.0，并夹在 [0.7, 2.0]。
pub fn load_zoom() -> f32 {
    zoom_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|z| z.is_finite())
        .map(|z| z.clamp(0.7, 2.0))
        .unwrap_or(1.0)
}

/// 保存界面缩放系数。
pub fn save_zoom(zoom: f32) {
    if let Some(p) = zoom_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        write_setting(p, format!("{zoom:.2}"));
    }
}

fn editor_font_path() -> Option<PathBuf> {
    Some(config_dir()?.join("editor_font"))
}

/// 读取编辑器字号（pt）；未设置返回 None（表示沿用全局等宽字号），有值时夹在 [8, 40]。
pub fn load_editor_font() -> Option<f32> {
    editor_font_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|z| z.is_finite())
        .map(|z| z.clamp(8.0, 40.0))
}

/// 保存编辑器字号（pt）。
pub fn save_editor_font(pt: f32) {
    if let Some(p) = editor_font_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        write_setting(p, format!("{pt:.1}"));
    }
}

fn term_font_path() -> Option<PathBuf> {
    Some(config_dir()?.join("term_font"))
}

/// 读取终端字号（pt）；未设置返回 None（沿用内建默认 14）。夹在 [8, 32]（与 Ctrl+滚轮一致）。
pub fn load_term_font() -> Option<f32> {
    term_font_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|z| z.is_finite())
        .map(|z| z.clamp(8.0, 32.0))
}

/// 保存终端字号（pt）。Ctrl+滚轮调整后调用，重启后仍生效。
pub fn save_term_font(pt: f32) {
    if let Some(p) = term_font_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        write_setting(p, format!("{pt:.1}"));
    }
}

fn file_cols_path() -> Option<PathBuf> {
    Some(config_dir()?.join("file_cols"))
}

/// 读取文件面板列宽（名称/大小/修改时间/权限/所有者，空格分隔）；未设置或格式不符则 None。
pub fn load_file_cols() -> Option<[f32; 5]> {
    let s = std::fs::read_to_string(file_cols_path()?).ok()?;
    let v: Vec<f32> = s
        .split_whitespace()
        .filter_map(|t| t.parse().ok())
        .collect();
    let arr: [f32; 5] = v.try_into().ok()?;
    if !arr.iter().all(|w| w.is_finite()) {
        return None;
    }
    // 夹到合理范围，防止手改文件出现 0/负数/NaN 把列挤没
    Some(arr.map(|w| w.clamp(40.0, 800.0)))
}

/// 保存文件面板列宽。
pub fn save_file_cols(cols: &[f32; 5]) {
    if let Some(p) = file_cols_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let s = cols.map(|w| format!("{w:.0}")).join(" ");
        write_setting(p, s);
    }
}

fn cursors_path() -> Option<PathBuf> {
    Some(config_dir()?.join("cursors.json"))
}

/// 读取某文件（键 = "server|path"）上次的光标行（0 基）。
pub fn load_cursor_line(key: &str) -> Option<usize> {
    let s = std::fs::read_to_string(cursors_path()?).ok()?;
    let list: Vec<(String, usize)> = serde_json::from_str(&s).ok()?;
    list.iter().rev().find(|(k, _)| k == key).map(|(_, l)| *l)
}

/// 记录某文件的光标行；按最近使用保序，最多保留 500 条。
pub fn save_cursor_line(key: &str, line: usize) {
    let Some(p) = cursors_path() else { return };
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let mut list: Vec<(String, usize)> = std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    list.retain(|(k, _)| k != key);
    list.push((key.to_string(), line));
    if list.len() > 500 {
        let cut = list.len() - 500;
        list.drain(..cut);
    }
    if let Ok(s) = serde_json::to_string(&list) {
        write_setting(p, s);
    }
}

/// 「1」为真，其余（含空、缺失）为假。
fn parse_flag(s: &str) -> bool {
    s.trim() == "1"
}

fn files_collapsed_path() -> Option<PathBuf> {
    Some(config_dir()?.join("files_collapsed"))
}

/// 文件栏是否收起（记住用户上次的选择；默认展开）。
pub fn load_files_collapsed() -> bool {
    files_collapsed_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .is_some_and(|s| parse_flag(&s))
}

pub fn save_files_collapsed(on: bool) {
    if let Some(p) = files_collapsed_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        write_setting(p, if on { "1" } else { "0" });
    }
}

/// 侧栏收起的模块键（逗号分隔；空白与空项忽略）。
fn parse_folds(s: &str) -> std::collections::BTreeSet<String> {
    s.split([',', '\n'])
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(String::from)
        .collect()
}

fn format_folds(set: &std::collections::BTreeSet<String>) -> String {
    set.iter().map(String::as_str).collect::<Vec<_>>().join(",")
}

fn sidebar_folds_path() -> Option<PathBuf> {
    Some(config_dir()?.join("sidebar_folds"))
}

/// 侧栏里被用户收起的模块（所有主机共用一份）。
pub fn load_sidebar_folds() -> std::collections::BTreeSet<String> {
    sidebar_folds_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| parse_folds(&s))
        .unwrap_or_default()
}

pub fn save_sidebar_folds(set: &std::collections::BTreeSet<String>) {
    if let Some(p) = sidebar_folds_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        write_setting(p, format_folds(set));
    }
}

#[cfg(test)]
mod view_fold_tests {
    use super::{format_folds, parse_folds, parse_flag};

    #[test]
    fn flag_parses_only_one_as_true() {
        assert!(parse_flag("1\n"));
        assert!(!parse_flag("0"));
        assert!(!parse_flag(""));
        assert!(!parse_flag("yes"));
    }

    #[test]
    fn folds_round_trip_sorted_and_deduped() {
        let s = parse_folds("tmux, host\n\nclaude,host");
        assert_eq!(s.iter().map(String::as_str).collect::<Vec<_>>(), ["claude", "host", "tmux"]);
        assert_eq!(format_folds(&s), "claude,host,tmux");
        assert!(parse_folds("").is_empty());
    }
}
