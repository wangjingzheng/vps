//! iShell 的 AI/MCP 控制通道代理：Claude Code 等 AI 客户端按 stdio 方式 spawn 的独立小进程。
//! 只是把工具调用转发到**启动它的那个终端所属的 iShell**（经 Unix domain socket，一次连接一问
//! 一答），iShell 再落到它已经持有的 SSH 会话上执行。
//!
//! 连哪台 iShell 只取决于「我是哪个登录 shell 的后代」：iShell 在服务器上给每个终端的登录 shell 登记
//! 会话文件，代理沿进程祖先找到它。**没有发现、没有候选、没有降级**：找不到祖先登记就拒绝，握手
//! 不过就失败，iShell 重启后旧 agent 的密钥作废、只能重开。见下面「连接层」一节与
//! `src/mcp_protocol.rs` 的「认证层」。
//! 与主二进制共享同一份线协议类型（见 src/mcp_protocol.rs），这里用 #[path] 直接纳入，
//! 避免为共享几个 struct 拆出独立的 lib crate。

// 这一份是「代理侧」的编译产物：同一个文件也被主二进制编一遍，两边用到的子集不同——
// 会话归属门禁（`session_target_uids`）和认证握手的服务端一半都只在 GUI 那侧执行，
// 代理这边只用到线协议类型本身。故只在这个 crate 上整模块 allow(dead_code)，否则每加一个
// 「只有 GUI 用得到」的协议方法就要多一条假警告；主二进制那侧不 allow，真正的死代码照样抓得到。
#[allow(dead_code)]
#[path = "../mcp_protocol.rs"]
mod mcp_protocol;

use std::sync::atomic::{AtomicU64, Ordering};

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::*;
use rmcp::{
    schemars, tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler, ServiceExt,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream;

use mcp_protocol::{McpReqKind, McpReqResult, McpRequest, McpResponse};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

// ───────────────────────── 连接层：祖先是谁，就连谁 ─────────────────────────
//
// 这个代理**只**操作启动它的那个终端所属的 iShell。依据是进程祖先：iShell 连上后在服务器上给这条
// 连接的登录 shell 登记一个会话文件（`~/.ishell-mcp/sess/<主机名>/<shell pid>`，端点 + 本次运行的随机密钥 +
// shell 的 pid/启动时间），代理沿父进程一路往上找，第一个有合法会话文件的祖先就是它的主人。
// 不靠环境变量：agent 过滤环境（Codex）、注入时机、shell 历史留痕这几类问题一并不存在。
// **这里没有任何兜底**：
//   · 不列目录、不探测、没有候选，所以不存在「选哪个」；
//   · 祖先里找不到登记过的登录 shell 就拒绝（比如 agent 跑在 Codex 的共享后台服务里、tmux 里、
//     或根本不是从 iShell 终端启动的），不退到别的办法；
//   · 握手失败就是失败，不重试别的端点；iShell 重启后旧 agent 的密钥作废，只能重开；
//   · 没有「改绑」：端点连不上就是连不上。
// 线协议见 `src/mcp_protocol.rs` 的「认证层」一节。

/// 找到的连接信息。
#[cfg(unix)]
#[derive(Clone)]
struct Launch {
    endpoint: std::path::PathBuf,
    key: String,
}

#[cfg(unix)]
impl std::fmt::Debug for Launch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Launch")
            .field("endpoint", &self.endpoint)
            .field("key", &"[REDACTED]")
            .finish()
    }
}

/// 当前用户的家目录：先看 `$HOME`，没有（agent 过滤了环境）或无效就问系统的用户数据库。
#[cfg(unix)]
fn home_dir() -> Option<std::path::PathBuf> {
    if let Some(h) = std::env::var_os("HOME")
        .filter(|h| !h.is_empty() && std::path::Path::new(h).is_absolute())
    {
        return Some(h.into());
    }
    let mut buf = vec![0u8; 4096];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            &mut pwd,
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            &mut out,
        )
    };
    if rc != 0 || out.is_null() || pwd.pw_dir.is_null() {
        return None;
    }
    let dir = unsafe { std::ffi::CStr::from_ptr(pwd.pw_dir) }.to_str().ok()?;
    Some(dir.into())
}

/// 读一个会话文件，并检查它**确实是本人写的、别人写不了**：普通文件（不是符号链接）、属主是当前用户、
/// 组与其它人都没有任何权限位、大小有界。同一个账号下别的进程本来就能读到，这里挡的是「别的用户
/// 在共享目录里放个文件冒充」和「权限被改宽后被别人换了内容」。
#[cfg(unix)]
fn load_session_file(path: &std::path::Path) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // 单次 O_NOFOLLOW | O_NONBLOCK 打开后在 fd 上 fstat，消除 symlink_metadata → read_to_string 的 TOCTOU
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return None;
    }
    if meta.len() > 4096 {
        return None;
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    f.take(4097).read_to_end(&mut buf).ok()?;
    if buf.len() > 4096 {
        return None;
    }
    String::from_utf8(buf).ok()
}

/// 登记晚于 agent 启动的最长等待。iShell 连上后要探测 HOME、注册反向转发、跑登记脚本（正常几百毫秒，慢链路上可达数秒；iShell 侧最多重试约 6 秒、单次执行上限 15 秒），
/// 「刚连上就启动 AI 并马上调工具」会先于登记落盘。等的是**同一条祖先链**上的同一个登记，规则不变：
/// 等到了就连，等不到照旧拒绝——这不是降级，只是不把「还没写完」误判成「不存在」。
#[cfg(unix)]
const REGISTRATION_GRACE: std::time::Duration = std::time::Duration::from_secs(10);
#[cfg(unix)]
const REGISTRATION_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// 从本进程起沿祖先找会话文件；找不到时在宽限期内每 500ms 重查（见 [`REGISTRATION_GRACE`]；整个进程只有一份宽限）。
#[cfg(unix)]
fn resolve_launch() -> Result<Launch, String> {
    // 宽限期从本进程**第一次**查找起算、整个进程只有这一份：之后的每次工具调用不再重复等，
    // 否则不受支持的启动方式（tmux/IDE/systemd）每调一次工具就白等 10 秒。
    static FIRST_LOOKUP: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let deadline = *FIRST_LOOKUP.get_or_init(std::time::Instant::now) + REGISTRATION_GRACE;
    loop {
        match resolve_launch_once() {
            Ok(l) => return Ok(l),
            Err(e) => {
                // 被 Codex 共享后台服务拉起的进程永远不会有登记，不必等。
                if std::time::Instant::now() >= deadline || e.hopeless {
                    return Err(e.into_message());
                }
                std::thread::sleep(REGISTRATION_POLL);
            }
        }
    }
}

#[cfg(unix)]
struct NoSession {
    chain: Vec<u32>,
    dir: Option<std::path::PathBuf>,
    /// 祖先里有 `app-server` 或无家目录：再等也不会有登记。
    hopeless: bool,
}

#[cfg(unix)]
impl NoSession {
    /// 仅在真正放弃等待、要返回错误时才构造完整诊断文案（避免宽限期内每 500ms 读目录和多次调 `ps`）。
    fn into_message(self) -> String {
        let Some(dir) = self.dir else {
            return no_session_message(&[], "（找不到家目录）");
        };
        let sess_state = match std::fs::read_dir(&dir).map(|rd| rd.count()) {
            Err(_) => "会话目录不存在（这台机器上没有任何 iShell 登记过）",
            Ok(0) => "会话目录是空的",
            Ok(_) => "会话目录里有别的终端的登记，但没有一个属于你的祖先进程",
        };
        no_session_message(&self.chain, sess_state)
    }
}

#[cfg(unix)]
fn resolve_launch_once() -> Result<Launch, NoSession> {
    let Some(home) = home_dir() else {
        return Err(NoSession {
            chain: Vec::new(),
            dir: None,
            hopeless: true,
        });
    };
    let dir = mcp_protocol::session_dir(&home);
    let info = |pid: u32| mcp_protocol::proc_info(pid).map(|i| (i.ppid, i.start));
    match mcp_protocol::find_session_record(std::process::id(), &dir, &info, &load_session_file) {
        Ok(rec) => Ok(Launch {
            endpoint: rec.endpoint.into(),
            key: rec.key,
        }),
        Err(chain) => {
            let hopeless = chain.iter().any(|&p| cmdline_has_word(p, "app-server"));
            Err(NoSession {
                chain,
                dir: Some(dir),
                hopeless,
            })
        }
    }
}

/// 找不到会话时给 agent 和用户看的话：规则、该做什么，外加「祖先链长什么样」的诊断——
/// 「刚才还能用、后来不行」这类问题，光看「找不到」分不清是 agent 换了个进程树重新拉起了代理，
/// 还是 iShell 那边没登记上，这条链就是用来分辨的。
#[cfg(unix)]
fn no_session_message(chain: &[u32], sess_state: &str) -> String {
    let names: Vec<String> = chain
        .iter()
        .map(|&p| format!("{}({p})", proc_comm(p)))
        .collect();
    let codex = if chain.iter().any(|&p| cmdline_has_word(p, "app-server")) {
        "\n你是被 Codex 的共享后台服务（codex app-server）拉起的：它不在任何终端的进程树里，iShell 无从知道\
         你属于哪个终端。请让用户用 `codex --no-daemon` 启动 Codex。"
    } else {
        ""
    };
    format!(
        "没有找到这个进程所属的 iShell 终端：沿父进程往上，没有任何一个祖先是 iShell 登记过的登录 shell。\
         ishell-mcp 只在**从某台 iShell 终端里启动的 AI** 里可用：iShell 连上服务器后会给这个终端的登录 \
         shell 登记会话，在它里面启动的 AI 只会连到那一台 iShell；其它启动方式（IDE、systemd 服务、tmux/\
         screen、别人的终端）一律拒绝，也不会去连别的 iShell。请停止重试，并告诉用户：在他自己的 iShell \
         终端里直接（重新）启动 AI；若刚连上就启动，注意看会话状态栏有没有「MCP 登记失败」的提示。\
         另一个常见原因：这台电脑上的 iShell 版本早于本代理（0.26.x 及以前不登记会话），升级 iShell 即可。{codex}\n\
         诊断：{sess_state}；本进程的祖先链：{}。",
        if names.is_empty() {
            "（读不到）".to_string()
        } else {
            names.join(" ← ")
        }
    )
}

/// 进程名（`comm`）。取不到给占位——诊断用，不影响逻辑。
#[cfg(unix)]
fn proc_comm(pid: u32) -> String {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "?".into())
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::process::Command::new("ps")
            .args(["-o", "comm=", "-p", &pid.to_string()])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .and_then(|s| s.rsplit('/').next().map(str::to_string))
            .unwrap_or_else(|| "?".into())
    }
}

/// 进程命令行里有没有这一个词（只在本地判断，**不**把命令行带出去：里面常有提示词、路径、令牌）。
#[cfg(unix)]
fn cmdline_has_word(pid: u32, word: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read(format!("/proc/{pid}/cmdline"))
            .map(|raw| raw.split(|&b| b == 0).any(|a| a == word.as_bytes()))
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::process::Command::new("ps")
            .args(["-o", "command=", "-p", &pid.to_string()])
            .output()
            .ok()
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().any(|a| a == word))
    }
}

/// 缺会话的诊断也落一份本地文件（尽力而为）：agent 的报错会被它自己的界面折叠、截断，事后想查
/// 「它到底是怎么被拉起的」时有处可看。只存这一类事件，超过 64KB 就从头重写。
#[cfg(unix)]
fn write_diag(line: &str) {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    let Some(home) = home_dir() else {
        return;
    };
    let dir = home.join(".ishell-mcp");
    // 目录、文件都只给本人读写（iShell 登记会话时建这个目录也是 0700）
    let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir);
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    let path = dir.join("diag.log");
    let too_big = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() > 64 * 1024);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(!too_big)
        .truncate(too_big)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path);
    if let Ok(mut f) = file {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{secs}] pid={} {line}", std::process::id());
    }
}

/// 本进程的连接信息，找到才缓存（找不到每次调用都重找——iShell 那边的登记可能晚到几秒，
/// 刚连上就启动 agent 的人不该因此永久失败）。**成功之后**祖先不会变，不必重找。
#[cfg(unix)]
async fn launch() -> Result<&'static Launch, String> {
    static LAUNCH: std::sync::OnceLock<Launch> = std::sync::OnceLock::new();
    if let Some(l) = LAUNCH.get() {
        return Ok(l);
    }
    // 宽限期里要 sleep 轮询，放到阻塞线程上，别占着异步运行时。
    let resolved = tokio::task::spawn_blocking(resolve_launch)
        .await
        .map_err(|e| format!("查找 iShell 会话时内部出错：{e}"))
        .and_then(|r| r);
    match resolved {
        Ok(l) => Ok(LAUNCH.get_or_init(|| l)),
        Err(msg) => {
            write_diag(&msg.replace('\n', " | "));
            Err(msg)
        }
    }
}

/// 带超时的 connect。同机 Unix socket 上 connect 基本瞬时，这个护栏平时轮不到触发；但反向
/// 转发的 socket 背后是一条 SSH 通道，对端成了网络黑洞时 connect 会一直挂着，谁都不该无限等。
#[cfg(unix)]
async fn connect_endpoint(l: &Launch) -> Result<UnixStream, String> {
    match tokio::time::timeout(CONNECT_WRITE_TIMEOUT, UnixStream::connect(&l.endpoint)).await {
        Ok(Ok(s)) => Ok(s),
        Ok(Err(e)) => Err(format!(
            "连不上 iShell 端点 {}（{e}）。可能原因：iShell 已退出或重启（旧 agent 的密钥随之作废）、\
             它到这台服务器的 SSH 断了或重连过（端点每次连接都换，会话文件随之换新）、设置里关掉了 AI 控制。\
             不会去连别的 iShell。请在 iShell 终端里重新启动 AI。",
            l.endpoint.display()
        )),
        Err(_) => Err(format!(
            "连接 iShell 端点 {} 超时（对端 SSH 连接可能已成黑洞）。请检查 iShell 到这台服务器的 \
             SSH 是否还活着，必要时在 iShell 终端里重新启动 AI。",
            l.endpoint.display()
        )),
    }
}

/// 握手成功后得到的东西。
#[cfg(unix)]
#[derive(Clone)]
struct Granted {
    ticket: String,
    peer: mcp_protocol::Peer,
}

#[cfg(unix)]
impl std::fmt::Debug for Granted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Granted")
            .field("ticket", &"[REDACTED]")
            .field("peer", &self.peer)
            .finish()
    }
}

/// 本进程的连接凭据：握手一次、之后每条请求都带。**只有「还没握手」和「握手成功」两种状态**；
/// 握手失败不缓存（下次调用重新握手同一个端点、同一个密钥），但绝不换端点、换密钥。
#[cfg(unix)]
static GRANTED: tokio::sync::Mutex<Option<Granted>> = tokio::sync::Mutex::const_new(None);

/// 在一条**新连接**上跑完认证握手（理由与线格式见 `mcp_protocol` 的「认证层」）。
///
/// 失败一律是 `Err(给人看的话)`，每种失败说的是**不同的事**：对端不应答（密钥不符 / 不是这台
/// iShell）、对端证明不了自己（不是你的 iShell）、版本对不上（要重新部署）——合并成一句
/// 「握手失败」就没法照着去处理。
#[cfg(unix)]
async fn handshake(l: &Launch) -> Result<Granted, String> {
    use mcp_protocol as p;
    let stream = connect_endpoint(l).await?;
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let timeout = CONNECT_WRITE_TIMEOUT;
    let cn = p::auth_nonce().ok_or("本机熵源不可用，无法完成握手")?;

    // 1. hello：证明我知道密钥。
    let hello = serde_json::to_string(&p::HelloFrame {
        hello: p::Hello {
            auth: p::AUTH_VERSION,
            cn: cn.clone(),
            mac: p::auth_mac(&l.key, p::AuthStep::Hello, &cn, ""),
        },
    })
    .map_err(|e| e.to_string())?;
    send_line(&mut w, &hello, timeout).await?;

    // 2. 对端的证明。EOF = 它一个字节都没回就断开了：这是 iShell 对「持有的密钥不是它的」的
    //    唯一回应（见 `handle_hello`）。
    let silent = || {
        format!(
            "iShell 端点 {} 没有应答就断开了连接。最常见的原因：会话文件里的密钥不是那台 iShell 本次运行的\
             密钥（iShell 重启过——旧 agent 必须重开；或会话文件是别的 iShell 留下的陈旧残留）；也可能是那台 \
             iShell 启动时关着 AI 控制、正忙于处理大量连接、或本机熵源不可用。不会改连别的 iShell。请在**你\
             自己的 iShell 终端**里重新启动 AI；仍不行就看那台 iShell 的日志。",
            l.endpoint.display()
        )
    };
    let Some(line) = read_line(&mut reader, timeout).await? else {
        return Err(silent());
    };
    let ok: p::HelloOkFrame = serde_json::from_str(line.trim()).map_err(|e| {
        format!("iShell 的认证应答无法解析（{e}）：对面不是配套版本的 iShell，请升级 iShell 并重新部署 ishell-mcp")
    })?;
    let ok = ok.hello_ok;
    // **验过才证明自己**：对面必须也持有密钥，否则就是别人的 socket，不能把自己的证明交给它。
    // （形状不对的 `sn` 同样当冒充者处理，理由见 `is_hex64`。）
    if !p::is_hex64(&ok.sn) || !p::auth_mac_matches(&l.key, p::AuthStep::Server, &cn, &ok.sn, &ok.smac) {
        return Err(format!(
            "端点 {} 后面的对端无法证明它持有这份密钥——它不是启动你的那台 iShell。已放弃，\
             没有向它出示任何证明。",
            l.endpoint.display()
        ));
    }
    let Some(app) = p::negotiate_app(p::MCP_APP_MIN, p::MCP_APP_MAX, ok.app_min, ok.app_max)
    else {
        return Err(version_msg(ok.app_min, ok.app_max));
    };

    // 3. prove：证明我知道密钥，并声明我是谁（actor）。
    let prove = serde_json::to_string(&p::ProveFrame {
        prove: p::Prove {
            cmac: p::auth_mac(&l.key, p::AuthStep::Client, &cn, &ok.sn),
            actor: current_actor(),
            app,
        },
    })
    .map_err(|e| e.to_string())?;
    send_line(&mut w, &prove, timeout).await?;
    let Some(line) = read_line(&mut reader, timeout).await? else {
        return Err(silent());
    };
    if let Ok(t) = serde_json::from_str::<p::TicketFrame>(line.trim()) {
        return Ok(Granted {
            ticket: t.ticket.ticket,
            peer: ok.peer,
        });
    }
    // 认证已通过之后 iShell 才会开口说话：这时的错误是人话，原样带回去。
    match serde_json::from_str::<McpResponse>(line.trim()) {
        Ok(McpResponse { result: Err(msg), .. }) => Err(msg),
        _ => Err("iShell 在握手最后一步给出了无法理解的应答".into()),
    }
}

#[cfg(unix)]
fn version_msg(peer_min: u32, peer_max: u32) -> String {
    format!(
        "iShell 与 ishell-mcp 的业务协议版本对不上（iShell 支持 v{peer_min}–v{peer_max}，本代理支持 v{}–v{}）。\
         请用与当前 iShell 配套的 ishell-mcp 重新部署（终端右键「安装 AI 控制代理到这台服务器…」），\
         然后在 iShell 终端里重新启动 AI。",
        mcp_protocol::MCP_APP_MIN,
        mcp_protocol::MCP_APP_MAX
    )
}

#[cfg(unix)]
async fn send_line(
    w: &mut tokio::net::unix::OwnedWriteHalf,
    line: &str,
    timeout: std::time::Duration,
) -> Result<(), String> {
    let mut buf = line.to_string();
    buf.push('\n');
    tokio::time::timeout(timeout, w.write_all(buf.as_bytes()))
        .await
        .map_err(|_| "发送请求给 iShell 超时".to_string())?
        .map_err(|e| e.to_string())
}

/// 读一行（握手阶段）；`Ok(None)` = 对端在换行前关闭了连接、或行超长（> [`mcp_protocol::REPLY_LINE_MAX`]）。
/// **有界**：对端此刻还没证明过自己，不能让它靠不发换行把本进程的内存灌满。
#[cfg(unix)]
async fn read_line(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    timeout: std::time::Duration,
) -> Result<Option<String>, String> {
    tokio::time::timeout(
        timeout,
        mcp_protocol::read_line_bounded(reader, mcp_protocol::REPLY_LINE_MAX),
    )
    .await
    .map_err(|_| "等待 iShell 应答超时".to_string())
}

/// 拿一条连向**启动本代理的那台 iShell** 的连接，外加要填进请求的连接凭据。
///
/// 第一次调用时握手；握手成功的凭据缓存起来给之后每条请求用。没有「凭据被拒就重新握手」、
/// 没有「连不上就按实例 id 去找」：凭据只会因为 iShell 重启而失效，而那时端点早就连不上了，
/// 该做的是让用户重开 agent，不是替他猜。
#[cfg(unix)]
async fn connect_bound() -> Result<(UnixStream, String), String> {
    connect_with(launch().await?, &GRANTED).await
}

/// [`connect_bound`] 的本体：连接信息与凭据槽由调用方给，测试可以各自用一份。
#[cfg(unix)]
async fn connect_with(
    l: &Launch,
    slot: &tokio::sync::Mutex<Option<Granted>>,
) -> Result<(UnixStream, String), String> {
    let mut connected_banner: Option<String> = None;
    let ticket = {
        let mut g = slot.lock().await;
        if g.is_none() {
            let granted = handshake(l).await?;
            connected_banner = Some(format!(
                "ishell-mcp: 已连接 iShell（主机 {}，运行 {}）",
                granted.peer.host, granted.peer.run
            ));
            *g = Some(granted);
        }
        g.as_ref().map(|g| g.ticket.clone()).unwrap_or_default()
    };
    if let Some(banner) = connected_banner {
        // 释放 GRANTED 锁后再写 stderr，避免阻塞管道拖住其它并发请求；不用 `eprintln!`（stderr 关闭会 panic）。
        log_stderr(&banner);
    }
    let stream = connect_endpoint(l).await?;
    Ok((stream, ticket))
}

/// 对端 iShell 的自我介绍（握手通过后才有）：「现在连的是哪台电脑的 iShell」。附在列表类工具的
/// 返回里，让 agent 和用户一眼看出连对了没有，不必等到命令落错机器才发现。
#[cfg(unix)]
async fn peer_note() -> Option<String> {
    let g = GRANTED.lock().await;
    g.as_ref().map(|g| {
        format!(
            "已连接的 iShell：主机 {}（本次运行 {}）。你只能操作这一台。",
            g.peer.host, g.peer.run
        )
    })
}

#[cfg(not(unix))]
async fn peer_note() -> Option<String> {
    None
}

/// 业务连接要发的前两行（不含末尾换行）：`{"bearer":<凭据>}` + 请求 JSON。凭据单独成行，
/// iShell 核对通过之后才去读后面那行（见 `mcp_protocol` 的「认证层」）。
#[cfg(unix)]
fn request_lines(id: u64, ticket: &str, kind: McpReqKind) -> Result<String, String> {
    let bearer = serde_json::to_string(&mcp_protocol::BearerFrame {
        bearer: ticket.to_string(),
    })
    .map_err(|e| e.to_string())?;
    let request = serde_json::to_string(&McpRequest {
        id,
        origin: Some(caller_origin()),
        actor: None, // 不上线（`#[serde(skip)]`）
        kind,
    })
    .map_err(|e| e.to_string())?;
    Ok(format!("{bearer}\n{request}"))
}

/// 单条业务响应行的上限（128 MiB，远高于 GUI 文本返回上限 200 KB，防异常对端无界灌内存）。
#[cfg(unix)]
const MAX_RESP_LINE_BYTES: usize = 128 * 1024 * 1024;

#[cfg(unix)]
enum ExchangeErr {
    /// GUI 正常回包但业务层面失败（凭据有效，不应清空凭据也不应重试）。
    App(String),
    /// 对端未回任何响应行就断开（凭据可能被淘汰或隧道瞬间抖动）。
    SilentDisconnect(String),
    /// 写入/超时/解析等传输错误。
    Transport(String),
}

#[cfg(all(test, unix))]
impl ExchangeErr {
    fn into_message(self) -> String {
        match self {
            Self::App(m) | Self::SilentDisconnect(m) | Self::Transport(m) => m,
        }
    }
}

/// 在一条已建立的连接上完成一问一答：写凭据行 + 请求行，读一行响应 JSON。
///
/// `origin`（可读来源）仅供 iShell 在会话旁标注「谁开的」，不是身份；身份只来自 `ticket`
/// （绑定了握手时声明的 actor，iShell 以它为准）。
#[cfg(unix)]
async fn exchange_inner(
    stream: UnixStream,
    ticket: String,
    kind: McpReqKind,
    response_timeout: std::time::Duration,
) -> Result<McpReqResult, ExchangeErr> {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (r, mut w) = stream.into_split();
    let mut line = request_lines(id, &ticket, kind).map_err(ExchangeErr::Transport)?;
    line.push('\n');
    // 大请求（如多 MB 的 write_file）经跨网 SSH 反向隧道发送时不能用固定短超时，按载荷大小线性放宽。
    let write_timeout = CONNECT_WRITE_TIMEOUT.max(
        std::time::Duration::from_secs(30)
            + std::time::Duration::from_secs((line.len() as u64) / (256 * 1024)),
    );
    tokio::time::timeout(write_timeout, w.write_all(line.as_bytes()))
        .await
        .map_err(|_| ExchangeErr::Transport("发送请求给 iShell 超时".to_string()))?
        .map_err(|e| ExchangeErr::Transport(e.to_string()))?;
    let mut reader = BufReader::new(r);
    let resp_line = tokio::time::timeout(
        response_timeout,
        mcp_protocol::read_line_bounded(&mut reader, MAX_RESP_LINE_BYTES),
    )
    .await
    .map_err(|_| {
        ExchangeErr::Transport(
            "等待 iShell 响应超时（远超请求本身的 timeout_ms，可能是 GUI 卡死或连接异常）"
                .to_string(),
        )
    })?;
    let Some(resp_line) = resp_line else {
        return Err(ExchangeErr::SilentDisconnect(
            "iShell 没有应答就断开了连接：连接凭据无效（通常是 iShell 重启过）或反向隧道中断。\
             若为有副作用的操作，无法确认是否已执行，请勿盲目重试，先用只读工具核实状态；\
             若 iShell 已重启请在 iShell 终端里重新启动 AI。"
                .into(),
        ));
    };
    let resp: McpResponse = serde_json::from_str(resp_line.trim())
        .map_err(|e| ExchangeErr::Transport(e.to_string()))?;
    resp.result.map_err(ExchangeErr::App)
}

#[cfg(all(test, unix))]
async fn exchange(
    stream: UnixStream,
    ticket: String,
    kind: McpReqKind,
    response_timeout: std::time::Duration,
) -> Result<McpReqResult, String> {
    exchange_inner(stream, ticket, kind, response_timeout)
        .await
        .map_err(ExchangeErr::into_message)
}

/// socket connect / 认证握手每一步的超时：同机 Unix socket 几乎瞬时，但反向转发的 socket
/// 背后是跨广域网且与终端/SFTP 复用的 SSH 通道，与服务端 `AUTH_LINE_TIMEOUT_REMOTE`（15s）对齐。
const CONNECT_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// 等 GUI 写出传输判定的上限。必须 **长于** GUI 侧 `VERDICT_TIMEOUT`（30s）：判定本身
/// 只在字节流发完后才产生，慢主机上 worker 收尾可能超过 connect 超时，agent 会误报
/// 「等待 iShell 的传输判定超时」而 GUI 其实还在 30s 窗口内。
const VERDICT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
/// 等响应的超时：某些调用（run_command/poll_run/write_file/read_file）自带 timeout_ms，
/// GUI 侧已经把它 clamp 到最长 24 小时——这里给一个比那个上限稍宽松的兜底，只用来防
/// "GUI 卡死/半关闭连接导致这次工具调用永远挂起"，不应该在正常使用中被触发。
const RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25 * 60 * 60);

/// 是否是严格只读幂等请求：仅这类请求在遇到瞬时隧道断连/凭据淘汰时允许自动重试一次。
#[cfg(unix)]
fn is_idempotent_read(kind: &McpReqKind) -> bool {
    matches!(
        kind,
        McpReqKind::ListSessions
            | McpReqKind::ListSavedConnections
            | McpReqKind::ReadScreen { .. }
            | McpReqKind::ReadHistory { .. }
    )
}

/// 连接 iShell 主进程的本地 socket，发一条请求、等一行 JSON 响应（一次连接=一问一答）。
/// 整套本地 IPC 建立在 Unix domain socket 上（tokio 的 UnixListener/UnixStream 只在 unix
/// 平台提供），Windows 上没有等价实现——不是漏掉了 cfg 门，而是这个特性眼下确实不支持
/// Windows；这里给出清晰的运行时报错而不是让编译直接失败，其余工具定义/MCP server 骨架
/// 在所有平台上都能正常编译。
#[cfg(unix)]
async fn call(kind: McpReqKind) -> Result<McpReqResult, String> {
    let retryable = is_idempotent_read(&kind);
    let max_attempts = if retryable { 2 } else { 1 };
    let mut pending_kind = Some(kind);
    let mut last_err = String::new();
    for attempt in 0..max_attempts {
        let req_kind = if attempt + 1 < max_attempts {
            pending_kind.as_ref().expect("kind available").clone()
        } else {
            pending_kind.take().expect("kind available")
        };
        let (stream, ticket) = match connect_bound().await {
            Ok(pair) => pair,
            Err(e) => {
                last_err = e;
                if attempt + 1 < max_attempts {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    continue;
                }
                return Err(last_err);
            }
        };
        match exchange_inner(stream, ticket, req_kind, RESPONSE_TIMEOUT).await {
            Ok(res) => return Ok(res),
            Err(ExchangeErr::App(msg)) => return Err(msg),
            Err(ExchangeErr::SilentDisconnect(msg)) => {
                // 既定规则：不清空凭据、不重握手（见 `connect_bound` 文档）。
                // 仅严格只读调用在短暂隧道抖动时用同一缓存凭据重试一次；有副作用调用绝不重试。
                last_err = if retryable {
                    "iShell 没有应答就断开了连接：连接凭据无效（通常是 iShell 重启过）或反向隧道中断；\
                     若 iShell 已重启请在 iShell 终端里重新启动 AI。"
                        .into()
                } else {
                    msg
                };
                if attempt + 1 < max_attempts {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    continue;
                }
                return Err(last_err);
            }
            Err(ExchangeErr::Transport(msg)) => {
                last_err = msg;
                if attempt + 1 < max_attempts {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    continue;
                }
                return Err(last_err);
            }
        }
    }
    Err(last_err)
}

/// 校验一个调用方本机路径：必须绝对、不含 `.`/`..` 路径段。跟 GUI 侧
/// `mcp_bridge.rs::validate_local_path` 是同一套规则（包括"按原始字符串拆分而不是
/// `Path::components()`"这个细节——后者会把非开头的 "." 直接规整掉，导致
/// "/tmp/./notes.txt" 这类路径检测不到）——那一份校验的是"GUI 所在机器"的路径，
/// 这里校验的是"ishell-mcp 代理进程所在机器"的路径，两者解析点不同、代码没法共享，
/// 但规则本身应该保持一致。
#[cfg_attr(not(unix), allow(dead_code))]
fn validate_caller_path(path_str: &str, field: &str) -> Result<(), String> {
    if path_str.contains(['\0', '\n', '\r']) {
        return Err(format!("{field} 不能包含控制字符（NUL / 换行）"));
    }
    let path = std::path::Path::new(path_str);
    if !path.is_absolute() {
        return Err(format!(
            "{field} 必须是运行 ishell-mcp 的调用方机器上的绝对路径"
        ));
    }
    if path_str.ends_with('/') || (cfg!(windows) && path_str.ends_with('\\')) {
        return Err(format!("{field} 必须是文件路径，不能以路径分隔符结尾"));
    }
    let has_dot = if cfg!(windows) {
        path_str.split(['/', '\\']).any(|seg| seg == "." || seg == "..")
    } else {
        path_str.split('/').any(|seg| seg == "." || seg == "..")
    };
    if has_dot {
        return Err(format!("{field} 不能包含 \".\" 或 \"..\" 路径段"));
    }
    if path.file_name().is_none() {
        return Err(format!("{field} 缺少有效的文件名"));
    }
    Ok(())
}

/// 从运行 MCP client 的机器读取一个文件，并把原始字节紧随内部 JSON 请求写入 iShell。
/// 该函数只在代理进程本地打开 `local_path`；iShell GUI 从未解析该路径，因此跨主机使用时
/// 不会再把工作机路径错误地当成桌面机路径。
#[cfg(unix)]
async fn copy_to_remote_from_caller(
    session_uid: u64,
    local_path: String,
    remote_path: String,
    timeout_ms: u64,
) -> Result<McpReqResult, String> {
    use tokio::io::AsyncReadExt;

    validate_caller_path(&local_path, "local_path")?;
    let path = std::path::PathBuf::from(&local_path);
    // 先打开文件再 fstat，消除 metadata → open 的 TOCTOU 窗口，并在传输时严格按 file_size 截断。
    let source = tokio::fs::File::open(&path)
        .await
        .map_err(|error| format!("无法打开调用方文件 {local_path}: {error}"))?;
    let metadata = source
        .metadata()
        .await
        .map_err(|error| format!("无法读取调用方文件 {local_path}: {error}"))?;
    if !metadata.is_file() {
        return Err(
            "调用方流式上传当前只支持单个普通文件；目录请使用 git/rsync，或逐文件上传".into(),
        );
    }
    let file_size = metadata.len();

    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (stream, ticket) = connect_bound().await?;
    let (read_half, mut write_half) = stream.into_split();
    let mut header = request_lines(
        id,
        &ticket,
        McpReqKind::CopyToRemoteFromCaller {
            session_uid,
            remote_path,
            size: file_size,
            timeout_ms,
        },
    )?;
    header.push('\n');
    tokio::time::timeout(
        CONNECT_WRITE_TIMEOUT,
        write_half.write_all(header.as_bytes()),
    )
    .await
    .map_err(|_| "发送上传请求给 iShell 超时".to_string())?
    .map_err(|error| error.to_string())?;

    // 边推文件体、边读响应。把读响应的 future 固定（pin）并持有所有权：无论 select 哪个分支先结束，
    // 都继续 await 同一个 read_fut，彻底避免读半行被取消丢失前缀；使用有界行读取防止无界缓冲。
    let read_fut = async move {
        let mut reader = BufReader::new(read_half);
        mcp_protocol::read_line_bounded(&mut reader, MAX_RESP_LINE_BYTES).await
    };
    tokio::pin!(read_fut);
    let mut bounded_source = source.take(file_size);
    enum BodyErr {
        Local(String),
        Wire(std::io::Error),
    }
    let body = async {
        let mut buf = vec![0u8; 64 * 1024];
        let mut copied = 0u64;
        loop {
            let n = bounded_source
                .read(&mut buf)
                .await
                .map_err(|e| BodyErr::Local(format!("读取调用方源文件失败：{e}")))?;
            if n == 0 {
                break;
            }
            write_half
                .write_all(&buf[..n])
                .await
                .map_err(BodyErr::Wire)?;
            copied += n as u64;
        }
        if copied != file_size {
            return Err(BodyErr::Local(format!(
                "源文件在传输期间被截断（声明 {file_size} 字节，仅读到 {copied} 字节）"
            )));
        }
        write_half.shutdown().await.map_err(BodyErr::Wire)?;
        Ok::<(), BodyErr>(())
    };
    tokio::pin!(body);
    let early = tokio::select! {
        biased;
        line = &mut read_fut => Some(line),
        r = tokio::time::timeout(RESPONSE_TIMEOUT, &mut body) => match r {
            Ok(Ok(())) => None,
            Ok(Err(BodyErr::Local(msg))) => {
                // 本地源文件读错/被截断：与连接凭据无关，立刻返回清晰错误，不等 2s 也不清 GRANTED。
                return Err(msg);
            }
            Ok(Err(BodyErr::Wire(error))) => {
                // 典型场景：GUI 已回错并关连接，写撞上 EPIPE；短超时续等同一个 read_fut 取回完整错误行。
                if let Ok(Some(late)) = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    &mut read_fut,
                )
                .await
                {
                    if !late.trim().is_empty() {
                        return serde_json::from_str::<McpResponse>(late.trim())
                            .map_err(|e| e.to_string())?
                            .result;
                    }
                }
                return Err(format!(
                    "发送调用方文件流失败: {error}（iShell 没有应答就断开了连接：可能连接凭据已失效\
                     或反向隧道中断；请先核实远端文件状态，若 iShell 已重启请在 iShell 终端里重新启动 AI）"
                ));
            }
            Err(_) => {
                return Err("发送调用方文件流超时（SSH 隧道或连接可能已卡死）".to_string());
            }
        },
    };
    let response = match early {
        Some(line) => line,
        None => tokio::time::timeout(RESPONSE_TIMEOUT, &mut read_fut)
            .await
            .map_err(|_| "等待 iShell 上传响应超时（可能是 GUI、SFTP 或连接异常）".to_string())?,
    };
    let Some(response) = response else {
        return Err(
            "iShell 未返回上传结果就关闭了连接（请先核实远端文件状态，若 iShell 已重启请在终端里重新启动 AI）"
                .into(),
        );
    };
    serde_json::from_str::<McpResponse>(response.trim())
        .map_err(|error| error.to_string())?
        .result
}

#[cfg(not(unix))]
async fn copy_to_remote_from_caller(
    _session_uid: u64,
    _local_path: String,
    _remote_path: String,
    _timeout_ms: u64,
) -> Result<McpReqResult, String> {
    Err("ishell-mcp 目前仅支持 Unix（Linux/macOS）系统的本地 IPC，暂不支持 Windows".into())
}

/// 把远端单文件流式下载到运行 MCP client 的机器，原始字节紧随 iShell 回的响应头之后收取。
/// 对称 `copy_to_remote_from_caller`：这个函数在代理进程本地打开/写 `local_path`，
/// iShell GUI 从未解析该路径——避免 `copy_from_remote` 和 `copy_to_remote` 的"本地"分别落在
/// 两台不同机器上这个此前存在的不一致 bug（GUI 侧只负责探测远端路径、把字节流回本连接）。
#[cfg(unix)]
async fn copy_from_remote_to_caller(
    session_uid: u64,
    remote_path: String,
    local_path: String,
    timeout_ms: u64,
) -> Result<McpReqResult, String> {
    validate_caller_path(&local_path, "local_path")?;
    let path = std::path::PathBuf::from(&local_path);

    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (stream, ticket) = connect_bound().await?;
    let (read_half, mut write_half) = stream.into_split();
    let mut header = request_lines(
        id,
        &ticket,
        McpReqKind::CopyFromRemoteToCaller {
            session_uid,
            remote_path,
            timeout_ms,
        },
    )?;
    header.push('\n');
    tokio::time::timeout(
        CONNECT_WRITE_TIMEOUT,
        write_half.write_all(header.as_bytes()),
    )
    .await
    .map_err(|_| "发送下载请求给 iShell 超时".to_string())?
    .map_err(|error| error.to_string())?;

    let mut reader = BufReader::new(read_half);
    let header_line = tokio::time::timeout(
        RESPONSE_TIMEOUT,
        mcp_protocol::read_line_bounded(&mut reader, MAX_RESP_LINE_BYTES),
    )
    .await
    .map_err(|_| "等待 iShell 下载响应超时（可能是 GUI、SFTP 或连接异常）".to_string())?;
    let Some(header_line) = header_line else {
        return Err("iShell 未返回下载结果就关闭了连接".into());
    };
    let resp: McpResponse =
        serde_json::from_str(header_line.trim()).map_err(|error| error.to_string())?;
    let size = match resp.result? {
        McpReqResult::CopyStreamHeader { size, .. } => size,
        _ => return Err("iShell 返回了意料之外的下载响应".into()),
    };

    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| format!("无法创建调用方目标目录 {}: {error}", parent.display()))?;
    }
    // 事务写：先写同目录短名临时文件（避免长文件名触发 ENAMETOOLONG），字节数校验通过后再原子改名换入。
    // 同时挂上 Drop 守卫：即使 MCP 客户端中途取消（drop future）也会清理残留临时文件。
    struct TempFileGuard {
        path: Option<std::path::PathBuf>,
    }
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            if let Some(p) = self.path.take() {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    let rand = mcp_protocol::random_hex(6)
        .unwrap_or_else(|| format!("{:x}", std::process::id()));
    let tmp_dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let tmp_path = tmp_dir.join(format!(
        ".ishell-part-{}-{}-{rand}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let mut tmp_guard = TempFileGuard {
        path: Some(tmp_path.clone()),
    };
    let outcome: Result<(), String> = async {
        let mut opts = tokio::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            opts.mode(0o600);
        }
        let mut dest = opts
            .open(&tmp_path)
            .await
            .map_err(|error| format!("无法创建临时下载文件 {}: {error}", tmp_path.display()))?;
        // 分块收（线格式与理由见 mcp_protocol::read_framed_stream_capped），按 header 声明的 size 硬限流。
        let received = tokio::time::timeout(
            RESPONSE_TIMEOUT,
            mcp_protocol::read_framed_stream_capped(&mut reader, &mut dest, Some(size)),
        )
        .await
        .map_err(|_| "等待 iShell 发送文件数据超时".to_string())??;
        // 判定：iShell 读完源文件后给出的最终结论，拿到它才敢换入。字节数对得上**不等于**
        // 这次传输是对的——size 取自传输开始前的 metadata，远端文件在传输期间长大的话，
        // 光看字节数是发现不了的（那正是这条判定要解决的问题）。
        let verdict_line = tokio::time::timeout(
            VERDICT_READ_TIMEOUT,
            mcp_protocol::read_line_bounded(&mut reader, MAX_RESP_LINE_BYTES),
        )
        .await
        .map_err(|_| "等待 iShell 的传输判定超时".to_string())?
        .ok_or_else(|| "iShell 在返回传输判定前关闭了连接".to_string())?;
        let verdict: McpResponse = serde_json::from_str(verdict_line.trim())
            .map_err(|error| format!("iShell 的传输判定无法解析（{error}）：{verdict_line}"))?;
        verdict.result?;
        // 判定说成功，就该恰好是 header 里承诺的那个数。对不上说明两侧对协议的理解有分歧，
        // 属于程序错误而非传输故障——宁可报错也不能把一个来路不明的文件换入。
        if received != size {
            return Err(format!(
                "iShell 判定传输成功，但字节数与它自己声明的不符：应为 {size}，实收 {received}"
            ));
        }
        dest.flush()
            .await
            .map_err(|error| format!("落盘调用方文件失败: {error}"))?;
        let _ = dest.sync_all().await; // 尽力 fsync，换入前确保字节真正落盘
        drop(dest);
        // 原子换入：同目录改名，替换调用方已有的同名文件（Unix rename 原子且直接覆盖）
        tokio::fs::rename(&tmp_path, &path)
            .await
            .map_err(|error| format!("换入下载文件失败 {local_path}: {error}"))
    }
    .await;
    outcome?;
    tmp_guard.path = None;
    Ok(McpReqResult::Copied { path: local_path })
}

#[cfg(not(unix))]
async fn copy_from_remote_to_caller(
    _session_uid: u64,
    _remote_path: String,
    _local_path: String,
    _timeout_ms: u64,
) -> Result<McpReqResult, String> {
    Err("ishell-mcp 目前仅支持 Unix（Linux/macOS）系统的本地 IPC，暂不支持 Windows".into())
}

#[cfg(not(unix))]
async fn call(_kind: McpReqKind) -> Result<McpReqResult, String> {
    Err("ishell-mcp 目前仅支持 Unix（Linux/macOS）系统的本地 IPC，暂不支持 Windows".into())
}

/// 等一条会话连上（最多 `max`）：`open_session` 刚返回时 connected=false，此刻 run_command
/// 会原样报错，逼着调用方「先 list_sessions 确认、再 run_command」，每个新会话固定多一轮
/// 往返。这里代它等：每 300ms 问一次 GUI，连上即返回。超时或会话不存在也返回——把报错
/// 留给真正的命令调用（会话不存在时那条报错自带可用会话列表，比这里干等更有用）。
async fn wait_connected(session_uid: u64, max: std::time::Duration) {
    let start = std::time::Instant::now();
    let mut consecutive_errs = 0u32;
    loop {
        match call(McpReqKind::ListSessions).await {
            Ok(McpReqResult::Sessions(list)) => {
                consecutive_errs = 0;
                match list.iter().find(|s| s.uid == session_uid) {
                    Some(s) if s.connected => return,
                    Some(_) => {}   // 还在连接/认证中，继续等
                    None => return, // 没这个会话：留给后续调用报错
                }
            }
            _ => {
                // 容忍偶发瞬时查询失败（最多连续 3 次），彻底不可用时再把报错留给后续调用
                consecutive_errs += 1;
                if consecutive_errs >= 3 {
                    return;
                }
            }
        }
        if start.elapsed() >= max {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(450)).await;
    }
}

fn text_result(body: Result<McpReqResult, String>) -> Result<CallToolResult, McpError> {
    let text = match body {
        Ok(r) => serde_json::to_string_pretty(&r).unwrap_or_else(|e| e.to_string()),
        Err(e) => format!("error: {e}"),
    };
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

/// 同 [`text_result`]，并在后面附一行「现在连的是哪台电脑的 iShell」（握手回报的，已认证）。
/// 只给列表类工具用：不改任何既有返回的形状，只多一个文本块。
async fn text_result_with_peer(body: Result<McpReqResult, String>) -> Result<CallToolResult, McpError> {
    let mut result = text_result(body)?;
    if let Some(peer) = peer_note().await {
        result.content.push(ContentBlock::text(peer));
    }
    Ok(result)
}

#[derive(Debug, Clone)]
pub struct IshellMcp;

fn default_timeout_ms() -> u64 {
    15_000
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RunCommandArgs {
    /// 会话 uid：`list_sessions` 返回的整数，原样传入，别猜
    pub session_uid: u64,
    /// 要在该终端里执行的 shell 命令（会像用户手动输入一样实时显示在终端里）
    pub command: String,
    /// 等待命令结束的超时毫秒数；超时仍未结束会返回 finished=false + run_id，可用 poll_run 续等
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ListSessionsArgs {
    /// 可选过滤子串：只返回标题或主机名包含它（不区分大小写）的会话。会话多时用它省上下文
    pub filter: Option<String>,
}

/// `start_command` 的参数：复用 `run_command` 的完成检测与 `poll_run` 状态机，只是把等待窗口固定为
/// 协议允许的最小值，免得被 MCP 客户端的空闲超时占住。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct StartCommandArgs {
    /// 会话 uid：`list_sessions` 返回的整数，原样传入，别猜
    pub session_uid: u64,
    pub command: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct PollRunArgs {
    /// 会话 uid：`list_sessions` 返回的整数，原样传入，别猜
    pub session_uid: u64,
    /// 可省略：同一会话同一时刻只有一条挂起的运行，省略即续等它；传了会校验是否对得上，
    /// 防止误续等一条不相关的旧运行。
    #[serde(default)]
    pub run_id: Option<u64>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SessionArgs {
    /// 会话 uid：`list_sessions` 返回的整数，原样传入，别猜
    pub session_uid: u64,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct OpenSessionArgs {
    /// 已保存连接的名称（iShell 侧栏里显示的那个名字，不是主机地址）
    pub name: String,
}

fn default_max_lines() -> u64 {
    200
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ReadHistoryArgs {
    /// 会话 uid：`list_sessions` 返回的整数，原样传入，别猜
    pub session_uid: u64,
    /// 只要最后这么多行（默认 200，够用再加大）；传 0 表示不限制（回滚很长时可能很大）
    #[serde(default = "default_max_lines")]
    pub max_lines: u64,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SendInputArgs {
    /// 会话 uid：`list_sessions` 返回的整数，原样传入，别猜
    pub session_uid: u64,
    /// 要发送的文本/按键，不自动加回车。默认逐字节原样发送（"\r" 是两个字符，不是回车）；
    /// 发控制键（回车/Ctrl-D/Esc 等）须设 escapes=true；真实控制字节也会原样通过
    pub text: String,
    /// 默认 false。true 时把 text 里的 \r \n \t \\ 与 \xHH（00-7F）解析成真实按键；
    /// 写错（未定义转义、\x 后不足两位十六进制）直接报错、不发送
    #[serde(default)]
    pub escapes: bool,
}

fn default_file_timeout_ms() -> u64 {
    20_000
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct WriteFileArgs {
    /// 会话 uid：`list_sessions` 返回的整数，原样传入，别猜
    pub session_uid: u64,
    /// 远端绝对路径，已存在会被直接覆盖
    pub path: String,
    /// 文本内容（UTF-8），按 LF 换行写入
    pub content: String,
    #[serde(default = "default_file_timeout_ms")]
    pub timeout_ms: u64,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ReadFileArgs {
    /// 会话 uid：`list_sessions` 返回的整数，原样传入，别猜
    pub session_uid: u64,
    pub path: String,
    /// 默认 false：遵守 20MB 软上限、二进制直接报错。true：放宽到 128MB 并把二进制也当文本
    /// 硬解码——只在确需读大文件、且确定是文本时才传，否则得到乱码。
    #[serde(default)]
    pub force: bool,
    #[serde(default = "default_file_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_copy_timeout_ms() -> u64 {
    300_000
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CopyToRemoteArgs {
    /// 会话 uid：`list_sessions` 返回的整数，原样传入，别猜
    pub session_uid: u64,
    /// 运行 ishell-mcp 的调用方机器上的单个文件绝对路径
    pub local_path: String,
    /// 远端目标绝对路径，文件名可以和 local_path 不同
    pub remote_path: String,
    #[serde(default = "default_copy_timeout_ms")]
    pub timeout_ms: u64,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CopyFromRemoteArgs {
    /// 会话 uid：`list_sessions` 返回的整数，原样传入，别猜
    pub session_uid: u64,
    /// 远端绝对路径（仅单个文件；目录请逐文件拉取或用 tar/rsync）
    pub remote_path: String,
    /// 运行 ishell-mcp 的调用方机器上的目标绝对路径；所在目录不存在会自动创建
    pub local_path: String,
    #[serde(default = "default_copy_timeout_ms")]
    pub timeout_ms: u64,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CopyBetweenSessionsArgs {
    /// 源会话 uid（list_sessions 返回），文件从它的远端主机读出
    pub src_session_uid: u64,
    /// 源会话远端主机上的绝对路径（当前仅支持单个文件，目录会报错）
    pub src_remote_path: String,
    /// 目标会话 uid，文件写入它的远端主机
    pub dest_session_uid: u64,
    /// 目标会话远端主机上的绝对路径，可以和源文件名不同；所在目录不存在会自动创建
    pub dest_remote_path: String,
    #[serde(default = "default_copy_timeout_ms")]
    pub timeout_ms: u64,
}

#[tool_router]
impl IshellMcp {
    pub fn new() -> Self {
        Self
    }

    #[tool(
        description = "列出你自己用 open_session 开的会话。用户自己开的窗口、其它 AI 开的窗口不可见，也不能读写（硬规则）。每个会话返回：\
                        uid（后续所有工具的 session_uid 原样复制它）、title、host、connected、cwd（远端工作目录，上报片段注入后才有值，\
                        刚连上时可能为 null）、bound（该会话的登录 shell 是否已登记为属于这台 iShell；false 时在其中启动的 AI \
                        连不上 iShell，原因见会话状态栏的 ⚠ 提示），以及兼容字段 ai_owned/ai_owner/mine（可忽略）。同名会话凭 \
                        uid 和 host 区分；filter 按标题/主机名过滤，省上下文。列表为空：list_saved_connections \
                        查连接名 → open_session。"
    )]
    async fn list_sessions(
        &self,
        Parameters(ListSessionsArgs { filter }): Parameters<ListSessionsArgs>,
    ) -> Result<CallToolResult, McpError> {
        match call(McpReqKind::ListSessions).await {
            Ok(McpReqResult::Sessions(mut list)) => {
                let norm_filter = filter
                    .as_deref()
                    .map(|f| f.trim().to_lowercase())
                    .filter(|f| !f.is_empty());
                let had_filter = norm_filter.is_some();
                if let Some(f) = norm_filter {
                    list.retain(|s| {
                        s.title.to_lowercase().contains(&f) || s.host.to_lowercase().contains(&f)
                    });
                }
                if list.is_empty() {
                    let note = if had_filter {
                        "没有匹配该 filter 的会话（list_sessions 只列你自己用 open_session 开的会话）。\
                         放宽或去掉 filter，或 list_saved_connections → open_session 开新会话。"
                    } else {
                        "列表为空：你只能看到自己用 open_session 开的会话，用户自己开的窗口不会出现在这里。\
                         要操作某台机器请 list_saved_connections → open_session。\
                         你连的是启动你的那个终端所属的 iShell，不是用户正在看的那个窗口。"
                    };
                    let mut blocks = vec![
                        ContentBlock::text("[]"),
                        ContentBlock::text(note.to_string()),
                    ];
                    if let Some(peer) = peer_note().await {
                        blocks.push(ContentBlock::text(peer));
                    }
                    return Ok(CallToolResult::success(blocks));
                }
                text_result_with_peer(Ok(McpReqResult::Sessions(list))).await
            }
            other => text_result(other),
        }
    }

    #[tool(
        description = "在指定会话里运行一条命令，等它结束（或超时）后返回输出与退出码；命令与输出实时显示在终端标签里，等同用户亲自输入。会话还在连接中时自动等它连上（最多约 \
                        20 秒）。这是往真实交互 shell 打字+回车，不是独立执行通道：\n\
                        · command 必须是单行非空命令（换行等于 Enter；含换行/heredoc 或为空会被拒绝并附改写建议）。多步用 `;\
                        `/`&&` 连接，长脚本先 write_file 再执行。\n\
                        · 前台若是 vim/top/REPL/sudo 密码提示等非 shell 程序，或上一条命令有未结束的续行/引号/heredoc，\
                        命令文本会被当成它们的输入吃掉——完成检测可能永远等不到，还可能改动程序里的数据。拿不准先 read_screen；交互场景用 \
                        send_input。\n\
                        · 以 `#` 注释结尾、引号未闭合、或以反斜杠续行结尾的命令会吞掉完成哨兵：反复超时、输出却在增长。此时 interrupt，\
                        用 read_screen/read_history 核实，改写成完整单行重试，别反复 poll_run 干等。\n\
                        · 等待会被 MCP 客户端的空闲超时切断；预计很久的命令改用 start_command + poll_run。\n\
                        · 交互式命令（cat/REPL/ssh）在 AI 专用会话里能正常收尾（那里的 shell 装了完成上报 OSC 133）：start_command \
                        → send_input 逐键交互 → read_screen → 程序自己退出（如给 cat 发 EOF）即得 finished=true \
                        与退出码。没装上该上报的会话（刚连上、片段未注入时的头一条命令，或 fish/csh）退回哨兵办法：读 stdin 的程序会吃掉哨兵、\
                        运行永远 finished=false——interrupt 释放，read_screen 确认提示符干净、没有残留的 printf \
                        'AI_DONE_…' 行，再发新命令。\n\
                        · output 末尾常带 shell 提示符残留（如 `(venv) user@host:~$`），刻意不剥（PS1 为空时剥离会误删真实输出）\
                        ，自行忽略。超时返回 finished=false 加这一轮已有的部分输出（可能为空，不代表没打印）→ poll_run 续等或 \
                        read_screen。\n\
                        · 最后一段是 `exit [n]`（如 `exit 42`、`make || exit 1`）时自动改在子 shell 执行：\
                        退出码照拿，登录 shell 不受影响；exit 后面还接命令会被拒绝（守卫会失效），请改成 `cond && rm …`。logout \
                        一律拒绝；关会话用 close_session。"
    )]
    async fn run_command(
        &self,
        Parameters(RunCommandArgs {
            session_uid,
            command,
            timeout_ms,
        }): Parameters<RunCommandArgs>,
    ) -> Result<CallToolResult, McpError> {
        wait_connected(session_uid, std::time::Duration::from_secs(20)).await;
        text_result(
            call(McpReqKind::RunCommand {
                session_uid,
                command,
                timeout_ms,
            })
            .await,
        )
    }

    #[tool(
        description = "启动一条可能很长的命令，开始运行后至多 100ms 返回（会话还在连接中时先等，最多约 20 秒）。返回 finished=false \
                        时保存 run_id，之后用 poll_run 以较短 timeout_ms 查询；命令很快结束则直接 finished=true。\
                        预计超过 MCP 客户端空闲超时（几十秒到几分钟）的命令优先用本工具：run_command 的等待会被客户端空闲超时切断，本工具不会。\n\
                        command 的要求与完成检测都和 run_command 完全相同（单行非空；会吞掉哨兵的写法同样永远等不到结束，处理办法见 \
                        run_command）。"
    )]
    async fn start_command(
        &self,
        Parameters(StartCommandArgs {
            session_uid,
            command,
        }): Parameters<StartCommandArgs>,
    ) -> Result<CallToolResult, McpError> {
        wait_connected(session_uid, std::time::Duration::from_secs(20)).await;
        text_result(
            call(McpReqKind::RunCommand {
                session_uid,
                command,
                timeout_ms: 100,
            })
            .await,
        )
    }

    #[tool(
        description = "继续等待一次因超时而未完成的 run_command，不会重发命令，可反复调用直到 finished=true。run_id 可省略：\
                        同一会话同一时刻只有一条挂起的运行，省略即续等它。"
    )]
    async fn poll_run(
        &self,
        Parameters(PollRunArgs {
            session_uid,
            run_id,
            timeout_ms,
        }): Parameters<PollRunArgs>,
    ) -> Result<CallToolResult, McpError> {
        text_result(
            call(McpReqKind::PollRun {
                session_uid,
                run_id,
                timeout_ms,
            })
            .await,
        )
    }

    #[tool(
        description = "读取指定会话当前可见屏幕的纯文本（类似 tmux capture-pane），用于查看正在运行的交互程序（vim/top/未结束的长任务）\
                        而不必等它退出。"
    )]
    async fn read_screen(
        &self,
        Parameters(SessionArgs { session_uid }): Parameters<SessionArgs>,
    ) -> Result<CallToolResult, McpError> {
        text_result(call(McpReqKind::ReadScreen { session_uid }).await)
    }

    #[tool(
        description = "向指定会话发送 Ctrl+C，中断卡住或不需要的命令。同一会话同一时刻只允许一条挂起的运行：新 run_command 被「已有一条 \
                        AI 命令正在执行」拒绝时，调一次 interrupt 会立即清空这条挂起的运行，之后马上能发新命令——代价是被中断命令的结果彻底丢失（执行到哪、\
                        有无副作用都无法再确认，只能拿已知的部分输出参考）。poll_run 的单等待者限制在上一个等待者的连接断开后会自动解除，不需要靠 \
                        interrupt。\n\
                        AI 专用会话里完成上报会把被中断的命令报成 exit 130，无需补救。走哨兵回退的会话（见 run_command）另有两点：\
                        ① 被中断的 raw 模式程序（vim 等）不冲刷输入队列，排队的完成哨兵可能以自擦除的 printf 'AI_DONE_…' \
                        泄漏为可见行——无害，但会混进后续输出；② 读 stdin 的程序会吃掉哨兵、运行永远 finished=false——程序退出后调一次 \
                        interrupt 释放（在提示符上按 Ctrl-C 无害）。"
    )]
    async fn interrupt(
        &self,
        Parameters(SessionArgs { session_uid }): Parameters<SessionArgs>,
    ) -> Result<CallToolResult, McpError> {
        text_result(call(McpReqKind::Interrupt { session_uid }).await)
    }

    #[tool(
        description = "你已开着合适的会话时优先复用（见 list_sessions），别为同一台机器重复开——新会话是全新登录，没有现成的 cwd/venv/登录态。\
                        确需新登录时，用已保存连接的名字新开一个标签，等价于在 iShell 侧栏双击它。name 是已保存连接的名字（不是主机地址，也不是会话标题）\
                        ，拿不准先 list_saved_connections。\n\
                        返回新会话的 uid；此时通常还没连上（connected=false），直接用即可：run_command/start_command/read_file/write_file/copy_* \
                        都会自动等它连上（最多约 20 秒）；只有 send_input/interrupt 不等（遇到「会话尚未连接」等它变 true \
                        再试）。"
    )]
    async fn open_session(
        &self,
        Parameters(OpenSessionArgs { name }): Parameters<OpenSessionArgs>,
    ) -> Result<CallToolResult, McpError> {
        text_result(call(McpReqKind::OpenSession { name }).await)
    }

    #[tool(
        description = "关闭一个会话/标签，只能关你自己用 open_session 开的。不再需要时主动关掉，免得一直占着连接。"
    )]
    async fn close_session(
        &self,
        Parameters(SessionArgs { session_uid }): Parameters<SessionArgs>,
    ) -> Result<CallToolResult, McpError> {
        text_result(call(McpReqKind::CloseSession { session_uid }).await)
    }

    #[tool(
        description = "读取指定会话的完整历史（回滚缓冲区 + 当前可见屏，从最早到最新），不止 read_screen 的当前一屏。max_lines \
                        只要最后这么多行（默认 200）。"
    )]
    async fn read_history(
        &self,
        Parameters(ReadHistoryArgs {
            session_uid,
            max_lines,
        }): Parameters<ReadHistoryArgs>,
    ) -> Result<CallToolResult, McpError> {
        text_result(
            call(McpReqKind::ReadHistory {
                session_uid,
                max_lines,
            })
            .await,
        )
    }

    #[tool(
        description = "列出已保存的连接（名称/主机/用户名/端口，不含凭据），用于 open_session 前核对名字。"
    )]
    async fn list_saved_connections(&self) -> Result<CallToolResult, McpError> {
        text_result_with_peer(call(McpReqKind::ListSavedConnections).await).await
    }

    #[tool(
        description = "往指定会话直接发送原始文本/按键，不等待、不做完成检测、不自动加回车；用于 run_command 覆盖不到的交互场景（sudo \
                        密码提示、vim/REPL 里继续输入），发完用 read_screen 看效果。\n\
                        默认 text 逐字节原样发送：反斜杠就是反斜杠，写成 \"\\r\" 收到的是反斜杠+r 两个字符，不是回车。要发控制键（回车、\
                        Ctrl-D、Esc 等）必须设 escapes=true：此时 text 里的 \\r \\n \\t \\\\（字面反斜杠）\
                        与 \\xHH（两位十六进制、00-7F，如 \\x04=Ctrl-D、\\x1b=Esc）被解析成真实按键，写错直接报错、不发送；\
                        真实控制字节原样通过。例：提交一行 \"ls -l\\r\"，给 cat 发 EOF \"\\x04\"，vim 保存退出 \"\\x1b:\
                        wq\\r\"。escapes=true 时正文里原有的反斜杠必须写成 \\\\，含代码/密码的长文本不要开；混合场景分两次调用：\
                        先 escapes=true 发控制键，再用默认模式发正文。"
    )]
    async fn send_input(
        &self,
        Parameters(SendInputArgs {
            session_uid,
            text,
            escapes,
        }): Parameters<SendInputArgs>,
    ) -> Result<CallToolResult, McpError> {
        // 转义在代理侧解析、线协议不变：GUI 永远原样发送收到的 text，新旧版本任意组合行为一致。
        let text = if escapes {
            match mcp_protocol::unescape_key_text(&text) {
                Ok(t) => t,
                Err(e) => return text_result(Err(e)),
            }
        } else {
            text
        };
        text_result(call(McpReqKind::SendInput { session_uid, text }).await)
    }

    #[tool(
        description = "把文本写入远端指定路径（已存在则直接覆盖，不做外部改动冲突检测）。走 iShell 编辑器的 SFTP 写入通路，不必另走 scp。\
                        content 必须是合法 UTF-8 文本（走 JSON-RPC）；二进制或较大的文件用 copy_to_remote。"
    )]
    async fn write_file(
        &self,
        Parameters(WriteFileArgs {
            session_uid,
            path,
            content,
            timeout_ms,
        }): Parameters<WriteFileArgs>,
    ) -> Result<CallToolResult, McpError> {
        wait_connected(session_uid, std::time::Duration::from_secs(20)).await;
        text_result(
            call(McpReqKind::WriteFile {
                session_uid,
                path,
                content,
                timeout_ms,
            })
            .await,
        )
    }

    #[tool(
        description = "读取远端文本文件（自动探测编码，行尾统一为 LF）。默认遵守 20MB 软上限、二进制直接报错；确需读更大的文件（最多 128MB）\
                        或强制当文本读时传 force=true（否则读到二进制只会得到乱码）。内容过长时截断并保留末尾。"
    )]
    async fn read_file(
        &self,
        Parameters(ReadFileArgs {
            session_uid,
            path,
            force,
            timeout_ms,
        }): Parameters<ReadFileArgs>,
    ) -> Result<CallToolResult, McpError> {
        wait_connected(session_uid, std::time::Duration::from_secs(20)).await;
        text_result(
            call(McpReqKind::ReadFile {
                session_uid,
                path,
                force,
                timeout_ms,
            })
            .await,
        )
    }

    #[tool(
        description = "把运行 ishell-mcp 的调用方机器上的单个文件流式复制到远端（走 SFTP 上传，字节不进入 MCP JSON 或模型上下文）\
                        ，是跨主机同步大源码/二进制的首选，不要用 write_file。local_path 必须是调用方机器的绝对路径；remote_path \
                        必须是远端绝对路径，且不能含 \".\"/\"..\" 路径段。只支持单个普通文件，目录请用 git/rsync 或逐文件上传；\
                        远端目标存在会直接覆盖。传多个文件时可对同一会话并行发起多次调用（同时传输），同一会话并发上限约 16，超了会返回「并发已达上限」，\
                        稍后重试。"
    )]
    async fn copy_to_remote(
        &self,
        Parameters(CopyToRemoteArgs {
            session_uid,
            local_path,
            remote_path,
            timeout_ms,
        }): Parameters<CopyToRemoteArgs>,
    ) -> Result<CallToolResult, McpError> {
        wait_connected(session_uid, std::time::Duration::from_secs(20)).await;
        text_result(
            copy_to_remote_from_caller(session_uid, local_path, remote_path, timeout_ms).await,
        )
    }

    #[tool(
        description = "把远端单个文件流式复制到运行 ishell-mcp 的调用方机器（走 SFTP 下载，字节不进入 MCP JSON 或模型上下文）\
                        ，是 copy_to_remote 的反方向；拉大文件用它，不要用 read_file（会把全部内容内联进响应、浪费上下文还可能被截断）\
                        。local_path 必须是调用方机器的绝对路径；remote_path 必须是远端绝对路径，且不能含 \".\"/\"..\" \
                        路径段。只支持单个文件，remote_path 是目录会报错——请逐文件拉取，或用 run_command 执行 tar/rsync。\
                        本地目标存在会被直接覆盖，所在目录不存在会自动创建。拉多个文件时可对同一会话并行发起多次调用，并发上限约 16。"
    )]
    async fn copy_from_remote(
        &self,
        Parameters(CopyFromRemoteArgs {
            session_uid,
            remote_path,
            local_path,
            timeout_ms,
        }): Parameters<CopyFromRemoteArgs>,
    ) -> Result<CallToolResult, McpError> {
        wait_connected(session_uid, std::time::Duration::from_secs(20)).await;
        text_result(
            copy_from_remote_to_caller(session_uid, remote_path, local_path, timeout_ms).await,
        )
    }

    #[tool(
        description = "把一个已打开远端会话（源）上的单个文件复制到另一个已打开远端会话（目标）。两边都必须是已连接的远端主机（本地文件用 copy_to_remote/copy_from_remote）\
                        ，且不能是同一个会话（同会话内用 run_command 执行 cp）。\n\
                        优先让源主机直连目标主机（不经运行 iShell 的机器中转，适合同一局域网/集群）：iShell 生成一次性密钥对，临时授权源主机免密连接目标主机，\
                        传完立即撤销授权并删除临时密钥；因没有人工确认指纹的环节，直连时主机密钥策略是 accept-new。直连不可行（网络不通、权限受限等）\
                        会自动降级为经 iShell 进程内存中转（不落盘）；返回里的 method 标明走了哪条（\"direct\" 或 \"relay\"）\
                        。\n\
                        只支持单个文件，src_remote_path 是目录会报错——请逐个复制，或用 run_command 执行 rsync/scp。\
                        两个路径都必须是各自远端主机上的绝对路径，且不能含 \".\"/\"..\" 路径段；目标已存在会被直接覆盖。"
    )]
    async fn copy_between_sessions(
        &self,
        Parameters(CopyBetweenSessionsArgs {
            src_session_uid,
            src_remote_path,
            dest_session_uid,
            dest_remote_path,
            timeout_ms,
        }): Parameters<CopyBetweenSessionsArgs>,
    ) -> Result<CallToolResult, McpError> {
        tokio::join!(
            wait_connected(src_session_uid, std::time::Duration::from_secs(20)),
            wait_connected(dest_session_uid, std::time::Duration::from_secs(20)),
        );
        text_result(
            call(McpReqKind::CopyBetweenSessions {
                src_session_uid,
                src_remote_path,
                dest_session_uid,
                dest_remote_path,
                timeout_ms,
            })
            .await,
        )
    }
}

#[tool_handler(
    instructions = "这是 iShell（用户盯着运行的真实终端管理器）的 MCP 桥。你操作的是真实的交互式终端：用户看得见你做的每件事，前台程序、\
                    提示符、sudo 都会受影响。**你只能读写自己用 open_session 开的会话**——用户自己开的窗口、其它 AI 的窗口不可见，\
                    读写都会被直接拒绝（硬规则，重试没用）。\n\
                    已保存连接（list_saved_connections）是凭据模板，用来 open_session 新开登录；会话（list_sessions）\
                    是你自己已开着的终端标签。用户说「在 e5 上跑一下」：先看有没有连着 e5 的会话，有就复用（保留 cwd/环境），没有就核对连接名后 \
                    open_session。用户说「用我那个窗口」你也碰不到——开自己的会话，并说明原因。\n\
                    uid 在同一次 iShell 运行内稳定、断线重连不变，iShell 重启后重新分配，所以一律从最新的 list_sessions \
                    原样复制；报「会话不存在」时别猜，错误里带着你当前的会话列表（uid:标题）。\n\
                    状态：connected=false 是连接/认证中或断线重连；run_command/start_command 与文件类工具会自动等它连上（最多约 \
                    20 秒），send_input/interrupt 不等。一个会话同时只能有一条 AI 命令在跑，再发会报「已有一条正在执行」——poll_run \
                    续等或 interrupt 释放。运行中途断线时，进行中的 run_command/poll_run 会收到「运行已失效、无法再 \
                    poll_run」加已知的部分输出，据此判断执行到哪一步，别整条重发。每条错误文案都写明了类别和下一步，照做。\n\
                    标准流程：定位会话 → run_command → 超时用 poll_run 续等（省略 run_id，不重发）→ 交互场景 send_input \
                    + read_screen → 用完 close_session（不关会一直占着连接和标签）。\n\
                    失败恢复：只读调用（list_*/read_screen/read_history）丢结果或超时就直接重调。写调用丢结果：先 poll_run \
                    看有没有在跑；报「run_id 不存在或已结束」而不确定执行了没有，用 read_screen/read_history 核实，\
                    别盲目重试有副作用的命令；「命令可能已执行、结果未知」同理先核实屏幕。报「已经有一个 poll_run 在等待」是旧等待者还挂着：\
                    别并发 poll，不要了就 interrupt。\n\
                    连不上 iShell（找不到登记的会话、端点连不上、握手被拒）：**照错误文案做，不要重试，也不要自己去找别的 iShell**——你只可能连到启动你的那个终端所属的那一台，\
                    没有别的选项。常见原因：① 不是从 iShell 终端里直接启动的（请用户在 iShell 终端里启动 AI；IDE、systemd 服务、tmux/screen 里的进程不在登录 shell 的进程树里，\
                    一律拒绝）；Codex 默认把 agent 放在共享后台服务里（不在任何终端的进程树里），需用 `codex --no-daemon` 启动；\
                    ② iShell 重启过或它到服务器的 SSH 重连过（旧 agent 的密钥/会话随之作废，在 iShell 终端里重新启动 AI）\
                    ；③ 设置里关掉了 AI 控制，或这次启动时它是关的（运行中打开需重启 iShell）；④ iShell 没能给这个终端登记会话（会话状态栏有「MCP 登记失败」的 ⚠ 提示）\
                    。\n\
                    定位目录：list_sessions 的 cwd → read_screen 里提示符的路径 → 只读探测 `pwd; ls; \
                    git rev-parse --show-toplevel 2>/dev/null`；用户没给路径就问，别猜。\n\
                    省上下文：read_screen 只看一屏，read_history 从小的 max_lines 起；大文件/二进制走 copy_to_remote/copy_from_remote，\
                    read_file 只读确需的文本；run_command 的输出原样进上下文——能重定向到文件的别打印，能 tail -1 的别 \
                    cat。\n\
                    可靠性：前台全屏程序/REPL/未闭合语法会让 run_command 的完成检测挂起，拿不准先 read_screen；timeout_ms \
                    最长 24h，长任务直接等完、别 sleep 轮询；`&` 优先级低于 `&&`，别把前置步骤一并丢进后台；远端操作优先走本工具集，\
                    别另开 `ssh host cmd`（丢 cwd/环境/历史，用户也看不见）。\n\
                    终端卡在交互程序（vim/top/sudo 密码提示）：先 read_screen 看前台是什么，再 send_input 逐键应对（top \
                    用 \"q\"，vim 退出用 escapes=true 的 \"\\x1b:q!\\r\"）；sudo 密码让用户自己输，或征得同意后再 \
                    send_input。"
)]
impl ServerHandler for IshellMcp {}

// ───────────────────────── stdio 前置把关：`initialize` 之前的消息 ─────────────────────────
//
// rmcp 2.x 在 `initialize` 之前只认 `ping`：收到别的请求时**一个字节都不回、直接结束服务**
// （`ExpectedInitializeRequest`），代理进程随之退出。MCP 2026-07-28 起的现代客户端（Gemini 的
// agy 等）在 stdio 上会先发 `server/discover` 探测；规范的向后兼容约定是：老服务器回一个对得上
// id 的 JSON-RPC 错误，客户端据此认定对方是老协议，在同一条连接上改发 `initialize`。我们不回应
// 就退出，客户端只能报「连接已关闭」。
//
// 所以在 stdio 和 rmcp 之间垫一层，`initialize` 之前由这里应答：
// - `ping` 回空结果，其它请求回 `-32601`；
// - JSON 合法但形状不对的回 `-32600`（与 rmcp 原来的做法一致）；id 无效的请求按 JSON-RPC 回 id
//   为 null 的 `-32600`（rmcp 会把它当成通知、当场结束服务）；
// - rmcp 认不成 `InitializeRequest` 的 `initialize` 回 `-32600`/`-32602`，并说明哪个字段不对；
// - 通知、回应、空行和 JSON 语法错误的行丢掉。
// 从合格的 `initialize` 那一行起原样转给 rmcp，之后不再插手。两边不会同时写 stdout：这里只在
// 转出 `initialize` 之前写，rmcp 只在收到它之后写。

/// `initialize` 之前收到的一行怎么处理。
#[derive(Debug, PartialEq)]
enum PreInit {
    /// 交给 rmcp：rmcp 能认成 `InitializeRequest` 的 `initialize`。从这一行起其余输入原样转发。
    Forward,
    /// 我们自己回这一行（不经 rmcp），继续等 `initialize`。
    Reply(String),
    /// 空行（keep-alive 换行之类）：静默跳过。
    Skip,
    /// 丢掉、不回，在 stderr 记一笔原因（有条数上限，见 [`preinit_drop_note`]）。只用于不该回应的行：
    /// 通知和回应（JSON-RPC 不许回应它们；rmcp 2.x 在 `initialize` 之前收到会直接结束服务，所以
    /// 也不能转给它），以及 JSON 语法错误的行（没有 id 可对，rmcp 和其它官方 SDK 同样忽略，
    /// 回了还可能和对方互相回错误、没完没了）。
    Drop(&'static str),
}

/// 请求里的 `id` 成员。JSON-RPC 规定：没有这个成员的是通知；有、但不是字符串或数字的是坏请求，
/// 回错误时 id 填 null。
enum PreInitId<'a> {
    Missing,
    Valid(&'a serde_json::Value),
    Invalid,
}

/// 一行的开头可能带 UTF-8 BOM（.NET 的 `Encoding.UTF8`、Python 的 `utf-8-sig` 写出来的流）。
/// rmcp 解析每一行前都会去掉它，这里判类型时也得去掉，否则带 BOM 的 `initialize` 会被当成坏行。
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

fn classify_preinit(line: &[u8]) -> PreInit {
    let body = line.strip_prefix(UTF8_BOM).unwrap_or(line);
    if body.iter().all(u8::is_ascii_whitespace) {
        return PreInit::Skip;
    }
    // 按字节解析：不是合法 UTF-8 的行 serde_json 报的是语法错误，落到「解析不了」，不会让读循环退出。
    let msg = match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(serde_json::Value::Object(msg)) => msg,
        // 合法 JSON 但不是单个对象（批量数组、裸值）：rmcp 原来回的就是 id 为 null 的 -32600。
        Ok(_) => {
            return preinit_error(
                None,
                -32600,
                "Invalid Request: expected a single JSON-RPC object (batches are not supported)",
            )
        }
        Err(_) => return PreInit::Drop("解析不了（不是 JSON 或不是 UTF-8）"),
    };
    let method = msg.get("method").and_then(|m| m.as_str());
    let id = match msg.get("id") {
        None => PreInitId::Missing,
        Some(id) if id.is_string() || id.is_number() => PreInitId::Valid(id),
        Some(_) => PreInitId::Invalid,
    };
    // 回应必须排在「id 无效」之前判：`{"id":null,"error":…}` 是合法的错误回应（对方认不出某个
    // 请求的 id 时就这么回），再回它一个错误，两边都这么做就会没完没了。
    if method.is_none() && (msg.contains_key("result") || msg.contains_key("error")) {
        return PreInit::Drop("回应（带 result/error）");
    }
    match (method, id) {
        (Some(_), PreInitId::Missing) => PreInit::Drop("通知（没有 id）"),
        // 不是通知、又认不出 id：按 JSON-RPC 回 Invalid Request，id 填 null。
        (_, PreInitId::Invalid) => {
            preinit_error(None, -32600, "Invalid Request: id must be a string or a number")
        }
        (None, PreInitId::Missing) => {
            preinit_error(None, -32600, "Invalid Request: missing method and id")
        }
        // 有 id 却没有字符串 method：回 Invalid Request，免得对方一直等这个 id。
        (None, PreInitId::Valid(id)) => {
            preinit_error(Some(id), -32600, "Invalid Request: missing method")
        }
        // 一经转发就不再把关，所以只放行 rmcp 能认成 `InitializeRequest` 的。直接拿 rmcp 的类型判，
        // 判据和它的解析永远一致。不合格的若转过去，rmcp 都不回应：id 不合规（`1.0`、超出 i64）时
        // 它当成通知、当场结束服务；params 不对时它的请求枚举会兜底成 `CustomRequest`，同样直接
        // 结束服务；缺 `jsonrpc` 时它回一个 id 为 null 的错误、仍停在初始化之前，客户端下一条消息
        // 就让它退出。所以这里拒掉、说清原因、继续把关。
        (Some("initialize"), PreInitId::Valid(id)) => {
            match serde_json::from_slice::<ClientJsonRpcMessage>(body) {
                Ok(JsonRpcMessage::Request(req))
                    if matches!(req.request, ClientRequest::InitializeRequest(_)) =>
                {
                    PreInit::Forward
                }
                _ => reject_initialize(&msg, id),
            }
        }
        (Some("ping"), PreInitId::Valid(id)) => PreInit::Reply(
            serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": {} }).to_string(),
        ),
        (Some(method), PreInitId::Valid(id)) => preinit_error(
            Some(id),
            -32601,
            &format!(
                "Method not found: {method} (this server uses the initialize handshake; send initialize first)"
            ),
        ),
    }
}

/// rmcp 认不成 `InitializeRequest` 的 `initialize`：依次查 `jsonrpc`、id、params，回出真正的原因，
/// 让客户端作者一眼看到哪个字段不对。
fn reject_initialize(msg: &serde_json::Map<String, serde_json::Value>, id: &serde_json::Value) -> PreInit {
    if msg.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") {
        return preinit_error(Some(id), -32600, "Invalid Request: \"jsonrpc\" must be \"2.0\"");
    }
    // 和 rmcp 的 `NumberOrString` 一致：字符串，或 i64 范围内的整数。
    if !(id.is_string() || id.as_i64().is_some()) {
        return preinit_error(
            Some(id),
            -32600,
            "Invalid Request: id must be a string or an integer within the i64 range",
        );
    }
    let detail = match msg.get("params") {
        None => "missing params".to_string(),
        // MCP 的 params 只能是对象。数组单独说：serde 会按位置去套结构体，报的长度错误看不懂。
        Some(params) if !params.is_object() => "params must be an object".to_string(),
        Some(params) => match serde_json::from_value::<InitializeRequestParams>(params.clone()) {
            Err(e) => e.to_string(),
            // 三样单独看都对，整条却解析不了：说不出具体字段，只能笼统地拒。
            Ok(_) => {
                return preinit_error(Some(id), -32600, "Invalid Request: initialize could not be parsed")
            }
        },
    };
    preinit_error(Some(id), -32602, &format!("Invalid params: {detail}"))
}

/// 一条 JSON-RPC 错误回应；`id` 为 `None` 时按规范填 null（认不出对方的 id）。
fn preinit_error(id: Option<&serde_json::Value>, code: i64, message: &str) -> PreInit {
    PreInit::Reply(
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        })
        .to_string(),
    )
}

/// `initialize` 之前丢掉的行，最多逐条记这么多。stderr 是管道、客户端未必读它：不设上限的话，
/// 对方狂发通知能把管道写满，读循环就卡在写日志上。
const PREINIT_DROP_LOG_LIMIT: usize = 8;

/// 第 `n` 条（从 0 数）被丢掉的行要在 stderr 记什么；超过上限就不记了。
fn preinit_drop_note(n: usize, why: &str) -> Option<String> {
    match n.cmp(&PREINIT_DROP_LOG_LIMIT) {
        std::cmp::Ordering::Less => Some(format!("ishell-mcp: 初始化之前收到的一行已忽略：{why}")),
        std::cmp::Ordering::Equal => Some(format!(
            "ishell-mcp: 初始化之前忽略的行已超过 {PREINIT_DROP_LOG_LIMIT} 条，之后不再记录"
        )),
        std::cmp::Ordering::Greater => None,
    }
}

/// 往 stderr 写一行，写不出去就算了。不用 `eprintln!`：stderr 被对方关掉时它会 panic，把整个
/// 代理带走。
fn log_stderr(line: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// `initialize` 之前单行缓冲上限（1 MiB），防止客户端在握手前发超大无换行数据撑爆内存。
const PREINIT_LINE_MAX: usize = 1024 * 1024;

/// 读一行原始字节到 `out`，上限 `cap` 字节。返回 `Ok(Some(true))` 表示正常读到一行，
/// `Ok(Some(false))` 表示该行超长并已排空到换行，`Ok(None)` 表示 EOF。
async fn read_until_nl_capped<R>(
    r: &mut R,
    out: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<Option<bool>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    out.clear();
    let mut overflow = false;
    loop {
        let chunk = r.fill_buf().await?;
        if chunk.is_empty() {
            return if out.is_empty() && !overflow {
                Ok(None)
            } else {
                Ok(Some(!overflow))
            };
        }
        match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => {
                let take = i + 1;
                if !overflow && out.len().saturating_add(take) <= cap {
                    out.extend_from_slice(&chunk[..take]);
                } else {
                    overflow = true;
                }
                r.consume(take);
                return Ok(Some(!overflow));
            }
            None => {
                let n = chunk.len();
                if !overflow && out.len().saturating_add(n) <= cap {
                    out.extend_from_slice(chunk);
                } else {
                    overflow = true;
                    out.clear();
                }
                r.consume(n);
            }
        }
    }
}

/// 读 `input`，`initialize` 之前按 [`classify_preinit`] 自己应答（写到 `out`），从 `initialize`
/// 起把输入原样转进 `to_rmcp`（原始字节，BOM 由 rmcp 自己去掉）。`input` 结束时 `to_rmcp` 随之
/// 关闭，rmcp 看到的就是客户端断开。只有真正的 IO 错误才结束读循环。
async fn preinit_gate<R, W>(input: R, mut out: W, mut to_rmcp: tokio::io::DuplexStream)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut input = BufReader::new(input);
    let mut line = Vec::new();
    let mut dropped = 0usize;
    loop {
        match read_until_nl_capped(&mut input, &mut line, PREINIT_LINE_MAX).await {
            Ok(None) => return,
            Err(e) => {
                log_stderr(&format!("ishell-mcp: preinit 读取 stdin 失败：{e}"));
                return;
            }
            Ok(Some(false)) => {
                if let Some(note) = preinit_drop_note(dropped, "行长度超过 1 MiB 上限") {
                    log_stderr(&note);
                }
                dropped = dropped.saturating_add(1);
                continue;
            }
            Ok(Some(true)) => {}
        }
        match classify_preinit(&line) {
            PreInit::Forward => {
                if let Err(e) = to_rmcp.write_all(&line).await {
                    log_stderr(&format!("ishell-mcp: 转发 initialize 失败：{e}"));
                    return;
                }
                break;
            }
            PreInit::Reply(reply) => {
                let sent = out.write_all(format!("{reply}\n").as_bytes()).await;
                if sent.is_err() || out.flush().await.is_err() {
                    return;
                }
            }
            PreInit::Skip => {}
            PreInit::Drop(why) => {
                if let Some(note) = preinit_drop_note(dropped, why) {
                    log_stderr(&note);
                }
                dropped = dropped.saturating_add(1);
            }
        }
    }
    // 释放预握手阶段的临时行缓冲，避免长生命周期常驻内存。
    drop(line);
    // BufReader 里已经读进来、还没交出去的字节也在这里一并转走。
    if let Err(e) = tokio::io::copy(&mut input, &mut to_rmcp).await {
        log_stderr(&format!("ishell-mcp: stdin 转发中断：{e}"));
    }
}

#[tokio::main]
async fn main() {
    // `--version`：打印 crate 版本与 MCP 线协议版本。安装脚本与（后续）GUI 自动部署都靠它
    // 比对「已部署的代理」与「当前 iShell」是否配套——协议版本才是决定线格式兼容性的关键。
    if std::env::args()
        .skip(1)
        .any(|a| a == "--version" || a == "-V")
    {
        println!(
            "ishell-mcp {} proto {}",
            env!("CARGO_PKG_VERSION"),
            mcp_protocol::MCP_PROTOCOL_VERSION
        );
        return;
    }
    let code = match serve_stdio().await {
        Ok(()) => 0,
        Err(e) => {
            log_stderr(&format!("Error: {e:?}"));
            1
        }
    };
    // 必须显式退出：`preinit_gate` 转发阶段一直挂着一个读 stdin 的阻塞调用，tokio 取消不了它，
    // runtime 析构会等它返回——rmcp 出错（比如写 stdout 失败）、客户端却没关 stdin 时，进程就
    // 一直不退出，客户端既收不到回应也看不到连接关闭。所以走到这里之前也不能 panic：上面若用
    // `eprintln!`，stderr 被关掉时它一 panic 就跳过了这一行。
    std::process::exit(code);
}

async fn serve_stdio() -> anyhow::Result<()> {
    // 不直接用 `rmcp::transport::stdio()`：`initialize` 之前的消息先过 `preinit_gate`。
    let (rmcp_in, gate_out) = tokio::io::duplex(64 * 1024);
    tokio::spawn(preinit_gate(tokio::io::stdin(), tokio::io::stdout(), gate_out));
    let service = IshellMcp::new()
        .serve((rmcp_in, tokio::io::stdout()))
        .await?;
    service.waiting().await?;
    Ok(())
}

/// 本代理的身份标识（`actor`）。iShell 用它落实「窗口归开它的那个 AI 专用」：`open_session`
/// 记录它，此后只有同一个 actor 能读写那个会话（用户的、别的 AI 的窗口一律拒绝）。v6 起 iShell
/// 在握手时记下这个值并绑到连接凭据上；业务请求里根本没有 actor 这个字段。
///
/// **它标识的是 AI 客户端，不是代理进程。** 代理是 AI 客户端（Claude Code 等）的子进程，而
/// 客户端会在 `/mcp` 重连、MCP server 崩溃重启时换一个新的代理进程，自己却没变。此前 actor 是
/// 代理启动时的随机数，一重连就换——AI 刚开的会话立刻变成「不是你的」：看不见、读不了、关不掉，
/// 里面在跑的命令结果也拿不回来。所以在 Linux 上从**父进程**（即 AI 客户端）派生：本机开机
/// 标识 + 父进程 pid + 父进程启动时刻，三者合起来在一台机器的一次开机内唯一、跨机器不撞，同一个
/// 客户端换多少次代理都得到同一个值。
///
/// 客户端**整个重启**后是新进程，actor 随之改变，旧会话不再归它——这是刻意的：放宽「接管」
/// 规则就会回到「谁都能碰别人的窗口」。取不到父进程信息（非 Linux、/proc 不可读）时退回
/// 进程级随机值，行为同旧版。
///
/// 不是保密凭据：持有同一运行密钥的代理本来就能声明任意 actor，身份隔离靠的是 iShell 签发、
/// 绑定 actor 的连接凭据，以及「密钥只在这台 iShell 的终端里」。
fn current_actor() -> String {
    static ACTOR: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ACTOR
        .get_or_init(|| {
            client_actor()
                .or_else(|| mcp_protocol::random_hex(8))
                // 熵源失败（实际不会发生）：退回 pid——只是进程区分，允许弱。
                .unwrap_or_else(|| format!("fallback-pid{}", std::process::id()))
        })
        .clone()
}

/// 从父进程（AI 客户端）派生 actor：`<开机标识前 16 位>-<父 pid>-<父进程启动时刻>`。
/// 任何一项取不到都返回 `None`，由调用方退回随机值。
fn client_actor() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let ppid = std::os::unix::process::parent_id();
        if ppid <= 1 {
            return None; // 父进程已退出、被 init 收养：没有可跟随的客户端
        }
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        let stat = std::fs::read_to_string(format!("/proc/{ppid}/stat")).ok()?;
        actor_from_parts(&boot, ppid, proc_start_time(&stat)?)
    }
    #[cfg(target_os = "macos")]
    {
        let ppid = std::os::unix::process::parent_id();
        if ppid <= 1 {
            return None;
        }
        let mut boottime: libc::timeval = unsafe { std::mem::zeroed() };
        let mut size = std::mem::size_of::<libc::timeval>();
        let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                &mut boottime as *mut _ as *mut libc::c_void,
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || boottime.tv_sec <= 0 {
            return None;
        }
        let info = mcp_protocol::proc_info(ppid)?;
        let boot_hex = format!("{:016x}", boottime.tv_sec as u64);
        actor_from_parts(&boot_hex, ppid, info.start)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// 拼出 actor。开机标识去掉连字符取前 16 位十六进制（64 位，足以区分不同机器/不同次开机）。
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
fn actor_from_parts(boot_id: &str, ppid: u32, start_ticks: u64) -> Option<String> {
    let boot: String = boot_id
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(16)
        .collect();
    (boot.len() == 16).then(|| format!("{boot}-{ppid}-{start_ticks}"))
}

/// 从 `/proc/<pid>/stat` 取进程启动时刻（第 22 个字段，开机以来的时钟滴答数）。
///
/// 第 2 个字段是括号包着的进程名，里面可以有空格和括号（进程名可被任意设置），所以必须从
/// **最后一个** `)` 之后开始数：那之后第一个字段是第 3 个（状态），第 22 个即下标 19。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn proc_start_time(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// 给 iShell 在会话旁标注「这是谁的 AI 开的」的来源描述：哪个 unix 用户、哪个进程在发起。
/// 纯展示信息，不构成身份——身份只来自握手签发的连接凭据。
///
/// AI 可用环境变量 `ISHELL_MCP_ORIGIN` 自报更好认的名字（如 `Codex CLI (e5-1)`）；
/// 没设就用 `USER (ishell-mcp pid N)`，用户凭 user/pid 一眼判断是不是自己的 AI（`ps` 可查）。
/// 空白与控制字符会被压平/截断（上限 80 字符），它毕竟是要显示在标签旁的一行字。
fn sanitize_origin_text(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter_map(|c| {
            if c.is_whitespace() {
                Some(' ')
            } else if c.is_control()
                || matches!(
                    c,
                    '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
                )
            {
                None
            } else {
                Some(c)
            }
        })
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect()
}

fn caller_origin() -> String {
    if let Some(custom) = std::env::var_os("ISHELL_MCP_ORIGIN") {
        let trimmed = sanitize_origin_text(&custom.to_string_lossy(), 80);
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    let raw_user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_default();
    let user = sanitize_origin_text(&raw_user, 40);
    let user = if user.is_empty() { "unknown-user" } else { user.as_str() };
    format!("{user} (ishell-mcp pid {})", std::process::id())
}

#[cfg(all(test, unix))]
mod tests {
    use super::caller_origin;
    use super::current_actor;
    use super::{load_session_file, no_session_message};

    /// 来源描述：优先用 AI 自报的名字（空白/控制字符压平、截断），没有才退回 user+pid。
    /// 两个场景放进同一条测试：它们共用同一个环境变量，并行跑会互相踩。
    #[test]
    fn caller_origin_prefers_env_override_then_falls_back() {
        let old = std::env::var_os("ISHELL_MCP_ORIGIN");
        std::env::remove_var("ISHELL_MCP_ORIGIN");
        let fallback = caller_origin();
        assert!(
            fallback.contains("(ishell-mcp pid"),
            "退回形态应含进程标识：{fallback}"
        );

        std::env::set_var("ISHELL_MCP_ORIGIN", "  Codex\nCLI\t(e5-1)  ");
        assert_eq!(caller_origin(), "Codex CLI (e5-1)");

        std::env::set_var("ISHELL_MCP_ORIGIN", "   \n\t  ");
        assert!(
            caller_origin().contains("(ishell-mcp pid"),
            "空白覆盖值应视为未设置：{}",
            caller_origin()
        );

        // 控制字符（ESC / C0）和 BiDi 覆盖字符必须被剥离（环境变量本身不能含 NUL，NUL 用 sanitize_origin_text 直测）
        std::env::set_var("ISHELL_MCP_ORIGIN", "Agent\x1b[31m\x07\u{202E}ok");
        assert_eq!(caller_origin(), "Agent[31mok");
        assert_eq!(
            super::sanitize_origin_text("Agent\x1b[31m\x00\u{202E}ok", 80),
            "Agent[31mok"
        );

        match old {
            Some(v) => std::env::set_var("ISHELL_MCP_ORIGIN", v),
            None => std::env::remove_var("ISHELL_MCP_ORIGIN"),
        }
    }

    #[test]
    fn launch_and_granted_debug_redact_secrets() {
        let l = super::Launch {
            endpoint: "/tmp/demo.sock".into(),
            key: "super-secret-session-key".into(),
        };
        let l_dbg = format!("{l:?}");
        assert!(!l_dbg.contains("super-secret-session-key"), "{l_dbg}");
        assert!(l_dbg.contains("[REDACTED]"), "{l_dbg}");

        let g = super::Granted {
            ticket: "super-secret-ticket".into(),
            peer: super::mcp_protocol::Peer {
                host: "h".into(),
                run: "r".into(),
            },
        };
        let g_dbg = format!("{g:?}");
        assert!(!g_dbg.contains("super-secret-ticket"), "{g_dbg}");
        assert!(g_dbg.contains("[REDACTED]"), "{g_dbg}");
    }

    /// actor 跟着 AI 客户端（父进程）走：同一个客户端换代理进程（`/mcp` 重连）得到同一个值，
    /// 否则它刚开的会话立刻变成「不是你的」。这里钉住派生规则本身：同输入同输出、任一要素
    /// 不同即不同。反向对照：把 `actor_from_parts` 改成混入随机数，第一条断言挂。
    #[test]
    fn actor_is_derived_from_the_client_not_the_proxy_process() {
        use super::actor_from_parts;
        let boot = "3f2a9c1e-7b4d-4e11-9a0b-5c6d7e8f9012\n";
        let a = actor_from_parts(boot, 4242, 987654).expect("完整输入应能派生");
        assert_eq!(
            Some(a.clone()),
            actor_from_parts(boot, 4242, 987654),
            "同一个客户端 → 同一个 actor"
        );
        assert_eq!(a, "3f2a9c1e7b4d4e11-4242-987654");
        assert_ne!(
            Some(a.clone()),
            actor_from_parts(boot, 4243, 987654),
            "不同父进程"
        );
        assert_ne!(
            Some(a.clone()),
            actor_from_parts(boot, 4242, 987655),
            "pid 被复用给了新进程"
        );
        assert_ne!(
            Some(a),
            actor_from_parts("0000000000000000", 4242, 987654),
            "另一台机器/另一次开机"
        );
        assert_eq!(
            actor_from_parts("short", 1, 1),
            None,
            "开机标识不完整就不派生"
        );
    }

    /// `/proc/<pid>/stat` 的进程名在括号里、可以含空格和括号——必须从最后一个 `)` 往后数。
    #[test]
    fn proc_start_time_survives_hostile_process_names() {
        use super::proc_start_time;
        let tail = "S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 555000 19 20";
        assert_eq!(
            proc_start_time(&format!("123 (claude) {tail}")),
            Some(555000)
        );
        assert_eq!(
            proc_start_time(&format!("123 (a) b (c d) {tail}")),
            Some(555000)
        );
        assert_eq!(proc_start_time("garbage"), None);
    }

    #[test]
    fn current_actor_is_stable_within_a_process() {
        let a = current_actor();
        assert_eq!(a, current_actor(), "同进程内 actor 必须稳定");
        assert!(!a.is_empty());
    }

    #[test]
    fn caller_path_rejects_root_like_gui_local_path() {
        use super::validate_caller_path;
        assert!(validate_caller_path("/", "local_path").is_err());
        assert!(validate_caller_path("/tmp/notes.txt", "local_path").is_ok());
        assert!(validate_caller_path("/tmp/./notes.txt", "local_path").is_err());
        assert!(validate_caller_path("notes.txt", "local_path").is_err());
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "ishell-sess-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn record_for(pid: u32, start: u64) -> super::mcp_protocol::SessionRecord {
        super::mcp_protocol::SessionRecord {
            endpoint: "/tmp/ishell-test.sock".into(),
            key: "ab".repeat(32),
            shell_pid: pid,
            shell_start: start,
        }
    }

    /// 会话文件必须是「本人写的、别人写不了」的普通文件：权限位有组/其它人的位、是符号链接、
    /// 超过大小上限，一律不认。
    /// 反向对照：把 `load_session_file` 里的权限位检查去掉，第二条断言当场挂。
    #[test]
    fn session_files_must_be_private_regular_files() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let d = temp_dir("perm");
        let f = d.join("100");
        std::fs::write(&f, record_for(100, 1).render()).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load_session_file(&f).is_some(), "0600 的本人文件应读得出");
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_session_file(&f).is_none(), "别人可读的文件不认（可能被改过）");
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o660)).unwrap();
        assert!(load_session_file(&f).is_none(), "同组可写的文件不认");
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        let l = d.join("101");
        symlink(&f, &l).unwrap();
        assert!(load_session_file(&l).is_none(), "符号链接不认");
        let big = d.join("102");
        std::fs::write(&big, "x".repeat(5000)).unwrap();
        std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load_session_file(&big).is_none(), "超大文件不认");
        assert!(load_session_file(&d.join("nope")).is_none());
    }

    /// **真进程树**上的祖先查找：给本测试进程登记一个会话文件，它的子孙进程（这里是一个真的
    /// `sh`）沿父进程链往上就能找到；换一个启动时间对不上的记录（pid 复用）就找不到；另一个无关
    /// 进程（登记在不相干的 pid 上）不会被拿来用。
    /// 反向对照：去掉 `find_session_record` 里对启动时间的比对，第二条断言当场挂。
    #[cfg(target_os = "linux")]
    #[test]
    fn a_real_descendant_finds_its_ancestors_session_and_only_that() {
        use std::os::unix::fs::PermissionsExt;
        use super::mcp_protocol::{find_session_record, proc_info};
        let d = temp_dir("real");
        let me = std::process::id();
        let mine = proc_info(me).expect("读得到自己");
        let write = |pid: u32, start: u64| {
            let f = d.join(pid.to_string());
            std::fs::write(&f, record_for(pid, start).render()).unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        let mut child = std::process::Command::new("sleep").arg("5").spawn().expect("起子进程");
        let info = |pid: u32| proc_info(pid).map(|i| (i.ppid, i.start));
        write(me, mine.start);
        let found = find_session_record(child.id(), &d, &info, &load_session_file);
        assert_eq!(found.expect("子进程应沿父进程找到本进程的登记").shell_pid, me);
        // pid 复用：同一个 pid 的记录里启动时间对不上
        write(me, mine.start + 1000);
        assert!(find_session_record(child.id(), &d, &info, &load_session_file).is_err());
        // 登记在一个不相干的 pid 上：不是祖先，不认
        std::fs::remove_file(d.join(me.to_string())).unwrap();
        write(child.id().wrapping_add(7_000_000), mine.start);
        assert!(find_session_record(child.id(), &d, &info, &load_session_file).is_err());
        let _ = child.kill();
        let _ = child.wait();
    }

    /// 找不到会话的报错必须说清：规则、该做什么、祖先链（诊断）；并在祖先里有 `codex app-server` 时
    /// 点名 `--no-daemon`。
    #[test]
    fn no_session_message_states_the_rule_and_carries_diagnostics() {
        let msg = no_session_message(&[std::process::id()], "会话目录不存在");
        for want in ["没有任何一个祖先是 iShell 登记过的登录 shell", "不会去连别的 iShell", "停止重试", "祖先链", "会话目录不存在"] {
            assert!(msg.contains(want), "缺 {want:?}：{msg}");
        }
        assert!(!msg.contains("--no-daemon"), "普通进程不该被提示 Codex 的事：{msg}");
    }
}

/// 用「假 iShell」验证代理**只连环境指定的那一个**。假对端按 `mcp_protocol` 的认证层规范实现
/// （同一份 `auth_mac`），各自监听一条 socket、各有各的密钥，并数自己被连了几次——
/// 「B 的 agent 绝不会碰 C」就落成「C 的计数恒为 0」。
#[cfg(all(test, unix))]
mod isolation_tests {
    use super::mcp_protocol::{self as p, McpReqKind, McpReqResult, McpRequest, McpResponse};
    use super::{connect_with, exchange, handshake, Granted, Launch};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        /// 按规范应答。
        Honest,
        /// 能收到 hello 但算不出对的 `smac`（不知道密钥的冒充者）。
        Impostor,
        /// 业务协议区间与代理对不上。
        FutureVersion,
    }

    struct Fake {
        path: std::path::PathBuf,
        /// 被连接的次数（任何连接，哪怕马上断开）。
        hits: Arc<AtomicUsize>,
        /// 收到「第三步 prove」的次数——冒充者/版本不拢时代理**不该**发出它。
        proves: Arc<AtomicUsize>,
        tickets: Arc<Mutex<Vec<String>>>,
    }

    fn unique_dir() -> std::path::PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "ishell-mcp-iso-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn spawn_fake(dir: &std::path::Path, name: &str, key: &str, host: &str, mode: Mode) -> Fake {
        let path = dir.join(name);
        let listener = UnixListener::bind(&path).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let proves = Arc::new(AtomicUsize::new(0));
        let tickets = Arc::new(Mutex::new(Vec::new()));
        let (h, pr, tk) = (hits.clone(), proves.clone(), tickets.clone());
        let (key, host) = (key.to_string(), host.to_string());
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                h.fetch_add(1, Ordering::Relaxed);
                let (key, host, pr, tk) = (key.clone(), host.clone(), pr.clone(), tk.clone());
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut lines = BufReader::new(r).lines();
                    let Ok(Some(first)) = lines.next_line().await else {
                        return;
                    };
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&first) else {
                        return;
                    };
                    if v.get("hello").is_some() {
                        let Ok(f) = serde_json::from_value::<p::HelloFrame>(v) else {
                            return;
                        };
                        let cn = f.hello.cn;
                        // 与真 iShell 一样：mac 不对就**静默断开**。
                        if !p::auth_mac_matches(&key, p::AuthStep::Hello, &cn, "", &f.hello.mac) {
                            return;
                        }
                        let sn = "ab".repeat(32);
                        let smac = if mode == Mode::Impostor {
                            "0".repeat(64)
                        } else {
                            p::auth_mac(&key, p::AuthStep::Server, &cn, &sn)
                        };
                        let (lo, hi) = if mode == Mode::FutureVersion { (9, 9) } else { (8, 8) };
                        let ok = p::HelloOkFrame {
                            hello_ok: p::HelloOk {
                                sn: sn.clone(),
                                smac,
                                app_min: lo,
                                app_max: hi,
                                caps: vec![],
                                peer: p::Peer {
                                    host,
                                    run: "run-1".into(),
                                },
                            },
                        };
                        let _ = w
                            .write_all(format!("{}\n", serde_json::to_string(&ok).unwrap()).as_bytes())
                            .await;
                        let second = tokio::time::timeout(
                            std::time::Duration::from_millis(400),
                            lines.next_line(),
                        )
                        .await;
                        let Ok(Ok(Some(line2))) = second else {
                            return;
                        };
                        pr.fetch_add(1, Ordering::Relaxed);
                        let Ok(pf) = serde_json::from_str::<p::ProveFrame>(&line2) else {
                            return;
                        };
                        if !p::auth_mac_matches(&key, p::AuthStep::Client, &cn, &sn, &pf.prove.cmac)
                        {
                            return;
                        }
                        let t = p::TicketFrame {
                            ticket: p::TicketGrant {
                                ticket: format!("ticket-for-{}", pf.prove.actor),
                                app: pf.prove.app,
                            },
                        };
                        let _ = w
                            .write_all(format!("{}\n", serde_json::to_string(&t).unwrap()).as_bytes())
                            .await;
                    } else if let Some(bearer) = v.get("bearer").and_then(|b| b.as_str()) {
                        // 业务连接：第一行出示凭据，第二行才是请求（与真 iShell 一样）
                        let bearer = bearer.to_string();
                        let Ok(Some(line2)) = lines.next_line().await else {
                            return;
                        };
                        let Ok(req) = serde_json::from_str::<McpRequest>(&line2) else {
                            return;
                        };
                        tk.lock().unwrap().push(bearer);
                        let resp = McpResponse {
                            id: req.id,
                            result: Ok(McpReqResult::Sessions(vec![])),
                        };
                        let _ = w
                            .write_all(format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes())
                            .await;
                    }
                });
            }
        });
        Fake {
            path,
            hits,
            proves,
            tickets,
        }
    }

    fn launch(path: &std::path::Path, key: &str) -> Launch {
        Launch {
            endpoint: path.to_path_buf(),
            key: key.to_string(),
        }
    }

    fn slot() -> tokio::sync::Mutex<Option<Granted>> {
        tokio::sync::Mutex::const_new(None)
    }

    /// **核心要求**：B、C 两台电脑的 iShell 把 socket 反向转发进了同一台 AI 服务器的同一个目录。
    /// 在 B 的终端里启动的 agent（环境指向 B）能操作 B，并且**C 一次连接都没收到**——代理既不会
    /// 扫目录，也不会「顺便问一下」别的端点。
    /// 反向对照：让代理在连接前先枚举同目录下的 `*.sock` 逐个探测，C 的 hits 立刻大于 0。
    #[tokio::test]
    async fn an_agent_started_in_b_never_touches_c() {
        let dir = unique_dir();
        let b = spawn_fake(&dir, "mcp-b.sock", "key-of-b", "host-b", Mode::Honest);
        let c = spawn_fake(&dir, "mcp-c.sock", "key-of-c", "host-c", Mode::Honest);
        let g = slot();
        let l = launch(&b.path, "key-of-b");
        let (stream, ticket) = connect_with(&l, &g).await.expect("B 的 agent 应连上 B");
        let r = exchange(stream, ticket.clone(), McpReqKind::ListSessions, std::time::Duration::from_secs(3))
            .await
            .expect("业务请求应成功");
        assert!(matches!(r, McpReqResult::Sessions(_)));
        assert_eq!(b.tickets.lock().unwrap().as_slice(), [ticket], "请求带着握手签发的凭据");
        assert_eq!(g.lock().await.as_ref().unwrap().peer.host, "host-b", "握手回报了对端是谁");
        assert_eq!(c.hits.load(Ordering::Relaxed), 0, "B 的 agent 碰了 C！");
    }

    /// 环境里的端点连不上（iShell 重启 / SSH 重连换了端点）：报错，**不退到同目录里别的端点**。
    /// 「不能连就是不能连」——即使旁边就躺着一台能连上的 iShell。
    #[tokio::test]
    async fn a_dead_endpoint_fails_instead_of_falling_back_to_a_neighbour() {
        let dir = unique_dir();
        let c = spawn_fake(&dir, "mcp-c.sock", "key-of-c", "host-c", Mode::Honest);
        let g = slot();
        let l = launch(&dir.join("mcp-gone.sock"), "key-of-b");
        let err = connect_with(&l, &g).await.expect_err("端点不存在必须失败");
        assert!(err.contains("连不上") && err.contains("不会去连别的 iShell"), "{err}");
        assert_eq!(c.hits.load(Ordering::Relaxed), 0, "失败后不得去试邻居");
    }

    /// 端点指向的是 C（环境被拷贝/覆盖成了别人的端点），但密钥是 B 的：C 对它一个字节都不回，
    /// 代理报「密钥不是那台 iShell 的」，而不是改连别处或把证明交出去。
    #[tokio::test]
    async fn a_foreign_endpoint_with_the_wrong_key_gets_silence_and_a_clear_error() {
        let dir = unique_dir();
        let c = spawn_fake(&dir, "mcp-c.sock", "key-of-c", "host-c", Mode::Honest);
        let g = slot();
        let err = connect_with(&launch(&c.path, "key-of-b"), &g)
            .await
            .expect_err("密钥不对必须失败");
        assert!(err.contains("没有应答就断开"), "{err}");
        assert!(g.lock().await.is_none(), "失败不得留下凭据");
    }

    /// 冒充者（不知道密钥，算不出对的 `smac`）：代理必须**验过才证明自己**——绝不把自己的证明
    /// 交给一个没证明过的对端。
    /// 反向对照：把 `handshake` 里验 `smac` 的那一步删掉，proves 立刻变成 1。
    #[tokio::test]
    async fn an_impostor_never_receives_our_proof() {
        let dir = unique_dir();
        let fake = spawn_fake(&dir, "mcp-x.sock", "shared-key", "host-x", Mode::Impostor);
        let err = handshake(&launch(&fake.path, "shared-key")).await.expect_err("必须失败");
        assert!(err.contains("无法证明"), "{err}");
        assert_eq!(fake.proves.load(Ordering::Relaxed), 0, "代理把证明交给了没证明过的对端");
    }

    /// 业务协议区间对不上：认证通过后明确报「请升级/重新部署」，且不继续发 prove。
    #[tokio::test]
    async fn a_version_gap_is_reported_after_authentication_not_guessed() {
        let dir = unique_dir();
        let fake = spawn_fake(&dir, "mcp-v.sock", "k", "host-v", Mode::FutureVersion);
        let err = handshake(&launch(&fake.path, "k")).await.expect_err("必须失败");
        assert!(err.contains("版本对不上") && err.contains("重新部署"), "{err}");
        assert_eq!(fake.proves.load(Ordering::Relaxed), 0);
    }

    /// 流氓对端（端点 socket 被别的进程换了）：回一行超过上限、且永不换行的数据，然后保持连接沉默。
    /// 代理读应答是有界的——越过 `REPLY_LINE_MAX` 就放弃；无界的话它会一直等下去，直到 5 秒读
    /// 超时（那期间本地 socket 能灌进几 GB）。所以断言「2 秒内就放弃」。
    /// 反向对照：把 `REPLY_LINE_MAX` 改成 `usize::MAX / 2`，耗时顶到 5 秒读超时，本条挂。
    #[tokio::test]
    async fn a_rogue_peer_that_floods_without_newline_is_cut_off_at_the_cap() {
        let dir = unique_dir();
        let path = dir.join("mcp-rogue.sock");
        let listener = UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            let junk = vec![b'a'; p::REPLY_LINE_MAX + 4096];
            let _ = s.write_all(&junk).await;
            tokio::time::sleep(std::time::Duration::from_secs(30)).await; // 连接保持，沉默
        });
        let t0 = std::time::Instant::now();
        let err = handshake(&launch(&path, "k")).await.expect_err("流氓对端必须失败");
        assert!(err.contains("没有应答就断开"), "{err}");
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "没有在上限处放弃：{:?}",
            t0.elapsed()
        );
    }

    /// 握手失败不缓存任何东西：下次调用重新握手**同一个端点、同一个密钥**（不是换别的）。
    #[tokio::test]
    async fn a_failed_handshake_is_retried_against_the_same_endpoint_only() {
        let dir = unique_dir();
        let c = spawn_fake(&dir, "mcp-c.sock", "key-of-c", "host-c", Mode::Honest);
        let g = slot();
        let bad = launch(&dir.join("mcp-b.sock"), "key-of-b");
        for _ in 0..3 {
            assert!(connect_with(&bad, &g).await.is_err());
        }
        assert_eq!(c.hits.load(Ordering::Relaxed), 0);
        // B 的端点后来出现了（SSH 重连注册完成）：同一份环境现在连得上。
        let b = spawn_fake(&dir, "mcp-b.sock", "key-of-b", "host-b", Mode::Honest);
        assert!(connect_with(&bad, &g).await.is_ok());
        assert!(b.hits.load(Ordering::Relaxed) >= 1);
        assert_eq!(c.hits.load(Ordering::Relaxed), 0);
    }

}

/// `initialize` 之前的把关（见 [`preinit_gate`]）。与平台无关，不放进只在 unix 上编的隔离测试里。
#[cfg(test)]
mod preinit_tests {
    use super::{classify_preinit, preinit_drop_note, preinit_gate, PreInit, PREINIT_DROP_LOG_LIMIT};

    fn reply_json(p: PreInit) -> serde_json::Value {
        let PreInit::Reply(r) = p else {
            panic!("应当回应，实际是 {p:?}");
        };
        serde_json::from_str(&r).unwrap()
    }

    #[test]
    fn preinit_discover_gets_method_not_found_with_the_same_id() {
        for id in [r#"1"#, r#""abc""#] {
            let line = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"server/discover","params":{{}}}}"#);
            let v = reply_json(classify_preinit(line.as_bytes()));
            assert_eq!(v["id"], serde_json::from_str::<serde_json::Value>(id).unwrap());
            assert_eq!(v["error"]["code"], -32601);
            assert!(v.get("result").is_none());
        }
    }

    /// 一条 rmcp 认得的完整 `initialize`，id 由调用方给。
    fn full_init(id: &str) -> String {
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"initialize","params":{{"protocolVersion":"2025-06-18","capabilities":{{}},"clientInfo":{{"name":"t","version":"0"}}}}}}"#
        )
    }

    /// rmcp 认得成 `InitializeRequest` 的才转发：数字 id、字符串 id、i64 上限的整数 id 都行。
    #[test]
    fn preinit_initialize_is_forwarded_and_ping_answered() {
        for id in ["2", r#""init-1""#, "9223372036854775807"] {
            let init = full_init(id);
            assert_eq!(classify_preinit(init.as_bytes()), PreInit::Forward, "{init}");
        }
        let v = reply_json(classify_preinit(br#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#));
        assert_eq!((v["id"].clone(), v["result"].clone()), (serde_json::json!(7), serde_json::json!({})));
    }

    /// rmcp 解析不了的 `initialize`（id 带小数、超出 i64，缺 jsonrpc 或写错）不能转发——转过去
    /// 把关就结束了，rmcp 却还停在初始化之前。回 -32600、原样带回 id，继续把关。
    #[test]
    fn preinit_initialize_rmcp_cannot_parse_is_rejected_not_forwarded() {
        let params = r#""params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}"#;
        for (head, id, why) in [
            (r#""jsonrpc":"2.0","id":1.0"#, serde_json::json!(1.0), "i64"),
            (r#""jsonrpc":"2.0","id":9223372036854775808"#, serde_json::json!(9223372036854775808u64), "i64"),
            (r#""id":3"#, serde_json::json!(3), "jsonrpc"),
            (r#""jsonrpc":"1.0","id":"a""#, serde_json::json!("a"), "jsonrpc"),
        ] {
            let line = format!(r#"{{{head},"method":"initialize",{params}}}"#);
            let v = reply_json(classify_preinit(line.as_bytes()));
            assert_eq!((v["id"].clone(), v["error"]["code"].clone()), (id, serde_json::json!(-32600)), "{line}");
            assert!(v["error"]["message"].as_str().unwrap().contains(why), "{line} → {v}");
        }
    }

    /// params 不对的 `initialize`：rmcp 会把它兜底成 `CustomRequest` 后直接结束服务，所以不转发，
    /// 回 -32602，原样带回 id，并在文案里点出哪个字段不对。
    #[test]
    fn preinit_initialize_with_bad_params_gets_invalid_params() {
        let head = r#""jsonrpc":"2.0","id":7,"method":"initialize""#;
        let info = r#""clientInfo":{"name":"t","version":"0"}"#;
        for (rest, why) in [
            (String::new(), "missing params".to_string()),
            (r#","params":{}"#.to_string(), "protocolVersion".to_string()),
            (format!(r#","params":{{"protocolVersion":"2025-06-18",{info}}}"#), "capabilities".to_string()),
            (
                r#","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t"}}"#.to_string(),
                "version".to_string(),
            ),
            (r#","params":[]"#.to_string(), "must be an object".to_string()),
            (r#","params":"x""#.to_string(), "must be an object".to_string()),
            (
                format!(r#","params":{{"protocolVersion":"2025-06-18","capabilities":{{}},{info},"_meta":5}}"#),
                "invalid type".to_string(),
            ),
        ] {
            let line = format!("{{{head}{rest}}}");
            let v = reply_json(classify_preinit(line.as_bytes()));
            assert_eq!((v["id"].clone(), v["error"]["code"].clone()), (serde_json::json!(7), serde_json::json!(-32602)), "{line}");
            assert!(v["error"]["message"].as_str().unwrap().contains(&why), "{line} → {v}");
        }
    }

    /// id 存在但不是字符串或数字：不是通知，回 -32600，id 填 null。
    #[test]
    fn preinit_invalid_id_gets_invalid_request_with_null_id() {
        for line in [
            &br#"{"jsonrpc":"2.0","id":null,"method":"server/discover"}"#[..],
            br#"{"jsonrpc":"2.0","id":true,"method":"initialize","params":{}}"#,
            br#"{"jsonrpc":"2.0","id":{"a":1},"method":"ping"}"#,
            br#"{"jsonrpc":"2.0","id":[1]}"#,
        ] {
            let v = reply_json(classify_preinit(line));
            assert_eq!(v["error"]["code"], -32600, "{}", String::from_utf8_lossy(line));
            assert!(v["id"].is_null(), "{}", String::from_utf8_lossy(line));
        }
    }

    /// 合法 JSON 但形状不对（批量数组、裸值、既没有 method 也没有 id 的对象）：和 rmcp 原来一样，
    /// 回 id 为 null 的 -32600。
    #[test]
    fn preinit_wrong_shape_json_gets_invalid_request_with_null_id() {
        for line in [
            &br#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#[..],
            b"[]",
            b"5",
            br#""x""#,
            b"null",
            b"{}",
            br#"{"jsonrpc":"2.0"}"#,
            br#"{"jsonrpc":"2.0","method":5}"#,
        ] {
            let v = reply_json(classify_preinit(line));
            assert_eq!(v["error"]["code"], -32600, "{}", String::from_utf8_lossy(line));
            assert!(v["id"].is_null(), "{}", String::from_utf8_lossy(line));
        }
    }

    /// 带 UTF-8 BOM 的首行照样认得出来（rmcp 自己也会去掉 BOM）。
    #[test]
    fn preinit_bom_prefixed_lines_are_recognised() {
        let mut init = b"\xEF\xBB\xBF".to_vec();
        init.extend_from_slice(full_init("1").as_bytes());
        assert_eq!(classify_preinit(&init), PreInit::Forward);
        let mut discover = b"\xEF\xBB\xBF".to_vec();
        discover.extend_from_slice(br#"{"jsonrpc":"2.0","id":1,"method":"server/discover"}"#);
        assert_eq!(reply_json(classify_preinit(&discover))["error"]["code"], -32601);
    }

    /// 有 id 却没有字符串 method：回 -32600，别让对方一直等这个 id。
    #[test]
    fn preinit_request_without_method_gets_invalid_request() {
        for line in [&br#"{"jsonrpc":"2.0","id":1,"method":123}"#[..], br#"{"jsonrpc":"2.0","id":"x"}"#] {
            let v = reply_json(classify_preinit(line));
            assert_eq!(v["error"]["code"], -32600, "{}", String::from_utf8_lossy(line));
        }
    }

    /// 空行静默跳过；通知、回应（包括 id 为 null 的错误回应）、JSON 语法错误（含非 UTF-8）丢掉，
    /// 不回也不交给 rmcp。
    #[test]
    fn preinit_skips_blank_and_drops_the_rest() {
        assert_eq!(classify_preinit(b"\n"), PreInit::Skip);
        assert_eq!(classify_preinit(b"  \r\n"), PreInit::Skip);
        for line in [
            &br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#[..],
            br#"{"jsonrpc":"2.0","id":5,"result":{}}"#,
            br#"{"jsonrpc":"2.0","id":5,"error":{"code":1,"message":"x"}}"#,
            // 对方认不出 id 时回的错误：再回它一个错误就会互相回个没完。
            br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"x"}}"#,
            br#"{"jsonrpc":"2.0","id":true,"result":{}}"#,
            br#"{"jsonrpc":"2.0","method":"initialize","params":{}}"#,
            b"not json",
            b"\xff\xfe{\"id\":1}",
        ] {
            assert!(
                matches!(classify_preinit(line), PreInit::Drop(_)),
                "{}",
                String::from_utf8_lossy(line)
            );
        }
    }

    /// 丢弃日志逐条记到上限，到上限那条说一句「不再记录」，之后不再写。
    #[test]
    fn preinit_drop_log_is_capped() {
        for n in 0..PREINIT_DROP_LOG_LIMIT {
            assert!(preinit_drop_note(n, "x").is_some_and(|s| s.ends_with('x')), "第 {n} 条");
        }
        assert!(preinit_drop_note(PREINIT_DROP_LOG_LIMIT, "x").is_some_and(|s| s.contains("不再记录")));
        assert_eq!(preinit_drop_note(PREINIT_DROP_LOG_LIMIT + 1, "x"), None);
        assert_eq!(preinit_drop_note(usize::MAX, "x"), None);
    }

    /// 整条把关：discover 由我们回 `-32601`，id 不合规的 `initialize` 回 `-32600`、params 不对的
    /// 回 `-32602`，都不转发；合格的 `initialize` 和它之后的一切原样到 rmcp 那头。中间夹的空行、
    /// 非 UTF-8 行、通知、id 为 null 的错误回应都不回，也不会让读循环退出。
    #[tokio::test]
    async fn preinit_gate_answers_discover_then_hands_everything_from_initialize_to_rmcp() {
        use tokio::io::AsyncReadExt;
        let discover: &[u8] = br#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{}}"#;
        let cancel: &[u8] = br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#;
        let bad_id_init = full_init("1.5");
        let bad_params_init: &[u8] = br#"{"jsonrpc":"2.0","id":4,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#;
        let null_err: &[u8] = br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"x"}}"#;
        let init = full_init("2");
        let init: &[u8] = init.as_bytes();
        let list: &[u8] = br#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}"#;
        let mut input = Vec::new();
        for part in [
            discover, b"\n", b"\n", b"\xff\xfe garbage\n", cancel, b"\n", bad_id_init.as_bytes(), b"\n",
            bad_params_init, b"\n", null_err, b"\n", init, b"\n", list, b"\n",
        ] {
            input.extend_from_slice(part);
        }
        let mut out: Vec<u8> = Vec::new();
        let (mut rmcp_side, gate_side) = tokio::io::duplex(1 << 16);
        preinit_gate(&input[..], &mut out, gate_side).await;
        let mut forwarded = Vec::new();
        rmcp_side.read_to_end(&mut forwarded).await.unwrap();
        let mut want = init.to_vec();
        want.push(b'\n');
        want.extend_from_slice(list);
        want.push(b'\n');
        assert_eq!(forwarded, want);
        let out = String::from_utf8(out).unwrap();
        let replies: Vec<(serde_json::Value, serde_json::Value)> = out
            .lines()
            .map(|l| {
                let v: serde_json::Value = serde_json::from_str(l).unwrap();
                (v["id"].clone(), v["error"]["code"].clone())
            })
            .collect();
        assert_eq!(
            replies,
            [
                (serde_json::json!(1), serde_json::json!(-32601)),
                (serde_json::json!(1.5), serde_json::json!(-32600)),
                (serde_json::json!(4), serde_json::json!(-32602)),
            ],
            "{out}"
        );
    }
}
