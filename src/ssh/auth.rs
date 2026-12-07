use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::client::{self, Handle, Handler};
use russh::keys::ssh_key;
use russh::{Channel, ChannelMsg};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::proto::{AuthMethod, ConnectConfig, UiCommand, WorkerEvent};

use super::UiSink;

/// russh-sftp 每请求超时（秒）。默认 10s 对弱网大目录略紧，放宽到 20s；通道真死时会以
/// 「sender dropped / session closed」快速报错，不会被此超时拖满。
const SFTP_REQUEST_TIMEOUT_SECS: u64 = 20;

/// russh 客户端回调处理器：校验主机密钥（known_hosts + 首次信任 TOFU）。
/// UI 对主机密钥确认的回复通道；跳板机与目标主机共享（顺序询问，不并发）。
type HostKeyDecision = Arc<tokio::sync::Mutex<UnboundedReceiver<bool>>>;

pub(crate) struct ClientHandler {
    host: String,
    port: u16,
    sink: UiSink,
    /// UI 对"是否信任新主机/接受变更密钥"的回复
    decision_rx: HostKeyDecision,
    /// 是否转发本机 ssh-agent：为真时桥接远端回连的 auth-agent 通道到本地 agent
    agent_forward: bool,
    /// X11 转发凭据。远端只拿到一次性假 cookie；回连时换成这里的真 cookie 再接本机 socket。
    x11: X11Slot,
    /// 是否接受这台远端主机经反向转发连进来的 AI/MCP 连接
    /// （远端能连到转发出来的 socket，等于能控制本机 iShell）
    mcp_forward: bool,
    /// 本连接已向远端登记的唯一 MCP socket 路径：收到 `forwarded-streamlocal` 时精确比对，
    /// 拒绝服务端伪造的任意路径通道。
    mcp_forward_path: Arc<Mutex<Option<String>>>,
    /// 这条 SSH 连接对应的 GUI 会话。把转发通道交给 MCP 处理端时带上，用来把
    /// 远端 agent 开的窗口折进这个标签。不参与认证。
    session_uid: u64,
    /// 用户级 `-R`：远端 (listen_addr, port) → 本机 (host, port)。
    /// 远端有人连上监听口时，经 `server_channel_open_forwarded_tcpip` 查表桥接。
    remote_fwds: RemoteFwdTable,
    /// 服务端发起的 `-R`/`-A`/X11 转发并发上限，防止恶意或洪泛连接耗尽任务与 fd。
    fwd_limit: Arc<tokio::sync::Semaphore>,
    /// 正在等待用户确认主机密钥（ask_trust）：此时暂停 20s 网络握手超时，不把 120s 人工核对误杀。
    prompting: Arc<std::sync::atomic::AtomicBool>,
    /// russh 结束会话时经 `disconnected` 回调交出的真实原因（人话），见 [`DisconnectSlot`]。
    disconnect_reason: DisconnectSlot,
}

/// 会话断开原因。russh 只在 `Handler::disconnected` 里交出它（否则只进 debug 日志），worker 在
/// shell 通道关闭时读这里，把「心跳超时 / 连接被重置 / 服务器主动断开」报给用户并写进
/// `connect.log`——不然所有断线都只能报成笼统的「远程关闭了会话」，弱网问题无从排查。
/// 目标主机与跳板机共用一个槽，先写入者为准（跳板机先断时，目标连接看到的只是流结束）。
pub(super) type DisconnectSlot = Arc<Mutex<Option<String>>>;

/// 把 russh 的断开原因翻译成给人看的一句话。
pub(super) fn describe_disconnect(reason: &client::DisconnectReason<russh::Error>) -> String {
    use std::io::ErrorKind;
    let zh = matches!(crate::i18n::current(), crate::i18n::Lang::Zh);
    match reason {
        client::DisconnectReason::ReceivedDisconnect(info) => {
            let code = format!("{:?}", info.reason_code);
            let msg = info.message.trim();
            if zh {
                format!("服务器主动断开：{code} {msg}").trim_end().to_string()
            } else {
                format!("Server disconnected: {code} {msg}").trim_end().to_string()
            }
        }
        client::DisconnectReason::Error(e) => match e {
            russh::Error::KeepaliveTimeout => {
                if zh {
                    "心跳超时：约 120 秒未收到服务器任何数据".into()
                } else {
                    "Keepalive timeout: no data from server for ~120s".into()
                }
            }
            russh::Error::InactivityTimeout => {
                if zh {
                    "空闲超时：约 120 秒内连接上没有任何往来".into()
                } else {
                    "Inactivity timeout: no traffic for ~120s".into()
                }
            }
            russh::Error::Disconnect => {
                if zh {
                    "对端关闭了连接".into()
                } else {
                    "Connection closed by peer".into()
                }
            }
            russh::Error::IO(io) => {
                let (zh_s, en_s) = match io.kind() {
                    ErrorKind::ConnectionReset => ("连接被重置（RST）", "Connection reset (RST)"),
                    ErrorKind::ConnectionAborted => ("连接被中止", "Connection aborted"),
                    ErrorKind::BrokenPipe => ("连接已断（写入失败）", "Broken pipe"),
                    ErrorKind::UnexpectedEof => {
                        ("连接被对端或中间设备关闭", "Connection closed by peer or middlebox")
                    }
                    ErrorKind::TimedOut => ("网络超时", "Network timed out"),
                    _ => ("网络错误", "Network error"),
                };
                if zh {
                    format!("{zh_s}：{io}")
                } else {
                    format!("{en_s}: {io}")
                }
            }
            other => {
                if zh {
                    format!("连接出错：{other}")
                } else {
                    format!("Connection error: {other}")
                }
            }
        },
    }
}

/// `disconnected` 回调的公共部分：记下原因（槽已有值则不覆盖），再交回 russh 的默认语义。
fn record_disconnect(
    slot: &DisconnectSlot,
    prefix: &str,
    reason: client::DisconnectReason<russh::Error>,
) -> Result<(), russh::Error> {
    {
        let mut g = slot.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            *g = Some(format!("{prefix}{}", describe_disconnect(&reason)));
        }
    }
    match reason {
        client::DisconnectReason::ReceivedDisconnect(_) => Ok(()),
        client::DisconnectReason::Error(e) => Err(e),
    }
}

/// 本连接允许的 MCP 反向转发 socket 路径共享槽。
pub(super) type McpForwardPathSlot = Arc<Mutex<Option<String>>>;

/// 用户 `-R` 转发路由表（与 `ClientHandler` / `run_forward` 共享）。
pub(super) type RemoteFwdTable = Arc<Mutex<HashMap<(String, u32), (String, u16)>>>;

/// 本机 X11 转发材料。`fake` 发给远端，`real` 只留在本机，回连握手时替换。
#[derive(Clone)]
pub(super) struct X11Auth {
    sock: std::path::PathBuf,
    real: [u8; 16],
    fake: [u8; 16],
}

pub(super) type X11Slot = Arc<Mutex<Option<X11Auth>>>;

/// 用户主目录下的 known_hosts 路径（与 russh 内部一致）。
fn known_hosts_file() -> anyhow::Result<std::path::PathBuf> {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    let home = home.ok_or_else(|| {
        anyhow::anyhow!(
            "{}",
            crate::i18n::tr("找不到用户主目录", "Home directory not found")
        )
    })?;
    Ok(std::path::PathBuf::from(home)
        .join(".ssh")
        .join("known_hosts"))
}

/// 进程内锁：串行化对 known_hosts 的读-改-写，避免多个并发连接同时触发主机密钥变更确认时
/// 互相覆盖对方的改动（比如两条连接都在过滤旧行，后写的那个会带着自己那份「过滤前」的
/// 旧内容覆盖回去，把另一条连接刚学会的新键连带丢掉）。
static KNOWN_HOSTS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 同目录临时文件 + rename 的原子写：避免半截内容被读到，或进程崩溃时整个 known_hosts
/// 变成空文件（`std::fs::write` 是"先截断再写"，中途失败/崩溃会丢光原有内容）。
///
/// 权限：`rename` **保留的是临时文件的 mode**，所以临时文件一律以 0600 创建（不留
/// 「先按 umask 建、再收紧」的暴露窗口），再把原文件的权限继承过来。少了这一步，
/// 用户特意收紧到 0600 的 `~/.ssh/known_hosts` 会在一次「接受变更的主机密钥」之后被
/// 静默放宽成 umask 默认（通常 0644）——文件本身不是密钥材料，但它记录了这台机器连过
/// 哪些主机。原文件不存在时（首次写入）保持 0600。
fn atomic_write_bytes(path: &std::path::Path, contents: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("ishell-tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp); // 清理崩溃残留，确保 create_new 能成功
    {
        let mut f = create_private(&tmp)?;
        f.write_all(contents)?;
        f.sync_all()?;
    }
    inherit_perms(path, &tmp);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// 新建一个仅属主可读写的文件（权限在 `open(2)` 时即生效，非事后 chmod）。
#[cfg(unix)]
fn create_private(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}
#[cfg(not(unix))]
fn create_private(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

/// 把 `orig` 的权限位复制到 `tmp`（`orig` 不存在则保持 `tmp` 现有的 0600）。尽力而为：
/// 设不上就按 0600 换入，那是更严而不是更松的一侧，不值得让整次写入失败。
#[cfg(unix)]
fn inherit_perms(orig: &std::path::Path, tmp: &std::path::Path) {
    if let Ok(meta) = std::fs::metadata(orig) {
        let _ = std::fs::set_permissions(tmp, meta.permissions());
    }
}
#[cfg(not(unix))]
fn inherit_perms(_orig: &std::path::Path, _tmp: &std::path::Path) {}

/// 首次信任新主机（TOFU）：直接追加，复用 russh 自带的 append 逻辑，但要跟
/// `replace_known_host` 共用同一把锁——否则一条连接正在读取整份文件准备重写（过滤旧行）
/// 时，另一条连接这边的追加可能夹在中间又被前者的重写覆盖掉，白白学会的新主机记录丢失。
fn learn_known_host_locked(host: &str, port: u16, key: &ssh_key::PublicKey) {
    let _guard = KNOWN_HOSTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _ = russh::keys::known_hosts::learn_known_hosts(host, port, key);
}

/// 主机密钥变更后用户确认接受：删除 known_hosts 中该主机的旧行，再写入新键。
/// 过滤旧行和写入新键合并成一次原子写（不再是"先覆盖删除旧行"+"再调用 russh 自己的追加
/// 逻辑"这两个独立步骤）：避免中间崩溃时该主机的记录暂时性缺失，也避免两次独立文件操作
/// 之间出现别的并发写入插进来。
fn replace_known_host(host: &str, port: u16, new_key: &ssh_key::PublicKey) -> anyhow::Result<()> {
    let _guard = KNOWN_HOSTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // 收集匹配该主机的行号（russh 的匹配能处理哈希主机名）
    let remove: std::collections::HashSet<usize> =
        russh::keys::known_hosts::known_host_keys(host, port)
            .unwrap_or_default()
            .into_iter()
            .map(|(line, _)| line)
            .collect();
    let path = known_hosts_file()?;
    // 按原始字节读取：仅 NotFound 视为空文件，其它读错（权限不足等）必须报错返回，
    // 绝不用 unwrap_or_default() 静默清空整份 known_hosts；按字节切行也避免非 UTF-8 注释触发读取失败。
    let raw = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let mut kept: Vec<u8> = Vec::with_capacity(raw.len() + 128);
    if !raw.is_empty() {
        let trimmed = raw.strip_suffix(b"\n").unwrap_or(&raw);
        for (i, line) in trimmed.split(|&b| b == b'\n').enumerate() {
            if !remove.contains(&(i + 1)) {
                kept.extend_from_slice(line);
                kept.push(b'\n');
            }
        }
    }
    // 追加新键这一行，格式与 russh 的 learn_known_hosts_path 保持一致
    if port != 22 {
        kept.extend_from_slice(format!("[{host}]:{port} ").as_bytes());
    } else {
        kept.extend_from_slice(format!("{host} ").as_bytes());
    }
    kept.extend_from_slice(new_key.to_openssh()?.as_bytes());
    kept.push(b'\n');
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    atomic_write_bytes(&path, &kept)?;
    Ok(())
}

/// 主机密钥确认等待上限：UI 异常关闭/卡住时避免 worker 永久挂起。
const HOSTKEY_DECISION_TIMEOUT: Duration = Duration::from_secs(120);

/// TCP 连接 + SSH 版本协商/密钥交换的等待上限。这一步纯粹是网络层握手，不等待任何用户交互
/// （用户交互在 authenticate() 里，主机密钥确认另有 HOSTKEY_DECISION_TIMEOUT 兜底），弱网/
/// 目标不可达时 russh 的 `client::connect`/`connect_stream` 在此之前完全没有超时保护，会一直
/// 挂在 TCP 握手或 kex 上——远超用户等待意愿，且看起来和"卡死无响应"没有区别；每次重连都会
/// 再次卡住同样长时间，表现为"第一次连不上、后面怎么点重连都连不上"。加一层超时让它老老实实
/// 报错，交回既有的指数退避重连循环（session_events.rs）去重试。
const NET_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

struct PromptGuard(Arc<std::sync::atomic::AtomicBool>);
impl Drop for PromptGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 带暂停能力的连接超时：只在未弹出主机密钥确认框（`!prompting`）时消耗 20s 网络预算，
/// 避免用户核对 SHA-256 指纹超过 20s 时被 `NET_CONNECT_TIMEOUT` 提前杀断。
async fn with_connect_timeout<T>(
    fut: impl std::future::Future<Output = anyhow::Result<T>>,
    prompting: &Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<T> {
    tokio::pin!(fut);
    let mut spent = Duration::ZERO;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await; // 跳过立即触发的首个 tick
    loop {
        tokio::select! {
            r = &mut fut => return r,
            _ = tick.tick() => {
                if !prompting.load(std::sync::atomic::Ordering::Relaxed) {
                    spent += Duration::from_millis(250);
                    if spent >= NET_CONNECT_TIMEOUT {
                        anyhow::bail!(
                            "{}",
                            crate::i18n::tr(
                                "连接超时（网络较弱或目标不可达）",
                                "Connect timed out (weak network or host unreachable)"
                            )
                        );
                    }
                }
            }
        }
    }
}

impl ClientHandler {
    /// 未知或变更的主机密钥：弹窗请用户确认（changed=true 表示密钥已变更）。
    /// 超时或通道关闭视为拒绝。
    async fn ask_trust(&mut self, fp: String, changed: bool) -> bool {
        self.prompting.store(true, std::sync::atomic::Ordering::Relaxed);
        let _guard = PromptGuard(self.prompting.clone());
        self.sink.send(WorkerEvent::HostKeyPrompt {
            host: format!("{}:{}", self.host, self.port),
            fingerprint: fp,
            changed,
        });
        let mut rx = self.decision_rx.lock().await;
        match tokio::time::timeout(HOSTKEY_DECISION_TIMEOUT, rx.recv()).await {
            Ok(Some(true)) => true,
            Ok(Some(false)) | Ok(None) => false,
            Err(_) => {
                self.sink
                    .send(WorkerEvent::Status(match crate::i18n::current() {
                        crate::i18n::Lang::Zh => "主机密钥确认超时，已拒绝连接".into(),
                        crate::i18n::Lang::En => {
                            "Host key confirmation timed out; connection rejected".into()
                        }
                    }));
                false
            }
        }
    }
}

impl Handler for ClientHandler {
    type Error = russh::Error;

    async fn disconnected(
        &mut self,
        reason: client::DisconnectReason<Self::Error>,
    ) -> Result<(), Self::Error> {
        record_disconnect(&self.disconnect_reason, "", reason)
    }

    // 远端进程使用 SSH_AUTH_SOCK 时，服务器经此回调打开 auth-agent 通道；
    // 把它与本机 ssh-agent socket 双向对接，即实现 agent 转发（-A）。
    async fn server_channel_open_agent_forward(
        &mut self,
        channel: Channel<client::Msg>,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        if self.agent_forward {
            if let Ok(permit) = Arc::clone(&self.fwd_limit).try_acquire_owned() {
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(e) = bridge_local_agent(channel).await {
                        log::debug!("agent 转发桥接结束：{e}");
                    }
                });
            }
        }
        Ok(())
    }

    // 远端 X11 客户端连上时，服务器经此打开 x11 通道；桥到本机 DISPLAY 的 unix socket。
    async fn server_channel_open_x11(
        &mut self,
        channel: Channel<client::Msg>,
        _originator_address: &str,
        _originator_port: u32,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        if let Some(auth) = self.x11.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            if let Ok(permit) = Arc::clone(&self.fwd_limit).try_acquire_owned() {
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(e) = bridge_local_x11(channel, auth).await {
                        log::debug!("X11 转发桥接结束：{e}");
                    }
                });
            }
        }
        Ok(())
    }

    // 远端连接我们此前用 streamlocal_forward 反向登记的 socket 路径时，服务器经此回调开一个
    // 通道；先核对 `socket_path` 确为本连接登记的唯一路径，再交给本进程 MCP 处理端。
    async fn server_channel_open_forwarded_streamlocal(
        &mut self,
        channel: Channel<client::Msg>,
        socket_path: &str,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let allowed = self.mcp_forward
            && self
                .mcp_forward_path
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_deref()
                == Some(socket_path);
        if allowed {
            bridge_local_mcp(channel, self.session_uid);
        } else {
            log::debug!("忽略未匹配已登记 MCP 路径的 forwarded-streamlocal：{socket_path}");
        }
        Ok(())
    }

    /// 远端 `-R` 监听口有新连接时，服务器经此开通道；查表连到本机目标。
    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<client::Msg>,
        connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let target = lookup_remote_fwd(&self.remote_fwds, connected_address, connected_port);
        let Some((host, port)) = target else {
            log::debug!("收到未登记的 forwarded-tcpip {connected_address}:{connected_port}，忽略");
            return Ok(());
        };
        let Ok(permit) = Arc::clone(&self.fwd_limit).try_acquire_owned() else {
            log::debug!("-R 转发并发已达上限，拒绝 {host}:{port}");
            return Ok(());
        };
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = bridge_local_tcp(channel, &host, port).await {
                log::debug!("-R 桥接结束 {host}:{port}：{e}");
            }
        });
        Ok(())
    }

    async fn check_server_key(
        &mut self,
        server_public_key: &ssh_key::PublicKey,
    ) -> Result<bool, Self::Error> {
        let fp = server_public_key
            .fingerprint(ssh_key::HashAlg::Sha256)
            .to_string();
        match russh::keys::check_known_hosts(&self.host, self.port, server_public_key) {
            // 已记录且匹配
            Ok(true) => Ok(true),
            // 未知主机 -> 请 UI 确认（TOFU），同意则写入 known_hosts
            Ok(false) => {
                if self.ask_trust(fp, false).await {
                    learn_known_host_locked(&self.host, self.port, server_public_key);
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            // 已记录但密钥不一致 -> 可能中间人攻击；在 UI 内确认是否接受新键并替换旧行
            Err(_) => {
                if self.ask_trust(fp, true).await {
                    if let Err(e) = replace_known_host(&self.host, self.port, server_public_key) {
                        self.sink
                            .send(WorkerEvent::Error(match crate::i18n::current() {
                                crate::i18n::Lang::Zh => format!("更新 known_hosts 失败：{e}"),
                                crate::i18n::Lang::En => {
                                    format!("Failed to update known_hosts: {e}")
                                }
                            }));
                        return Ok(false);
                    }
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
        }
    }
}

/// 跳板机回调处理器：校验其 known_hosts，未知则自动信任并记录（首次连接）。
pub(super) struct JumpHandler {
    host: String,
    port: u16,
    sink: UiSink,
    /// 与目标主机共享的确认通道（跳板机先于目标询问，不并发）
    decision_rx: HostKeyDecision,
    prompting: Arc<std::sync::atomic::AtomicBool>,
    /// 与目标主机共用的断开原因槽，写入时加「跳板机：」前缀。
    disconnect_reason: DisconnectSlot,
}

impl JumpHandler {
    async fn ask_trust(&mut self, fp: String, changed: bool) -> bool {
        self.prompting.store(true, std::sync::atomic::Ordering::Relaxed);
        let _guard = PromptGuard(self.prompting.clone());
        self.sink.send(WorkerEvent::HostKeyPrompt {
            host: format!("{}:{} (jump)", self.host, self.port),
            fingerprint: fp,
            changed,
        });
        // 与目标机同款 120s 超时：跳板确认若无限等，用户关弹窗后会话会永久挂死。
        let mut rx = self.decision_rx.lock().await;
        match tokio::time::timeout(HOSTKEY_DECISION_TIMEOUT, rx.recv()).await {
            Ok(Some(true)) => true,
            Ok(Some(false)) | Ok(None) => false,
            Err(_) => {
                self.sink
                    .send(WorkerEvent::Status(match crate::i18n::current() {
                        crate::i18n::Lang::Zh => "跳板机主机密钥确认超时，已拒绝连接".into(),
                        crate::i18n::Lang::En => {
                            "Jump host key confirmation timed out; connection rejected".into()
                        }
                    }));
                false
            }
        }
    }
}

impl Handler for JumpHandler {
    type Error = russh::Error;

    async fn disconnected(
        &mut self,
        reason: client::DisconnectReason<Self::Error>,
    ) -> Result<(), Self::Error> {
        let prefix = crate::i18n::tr("跳板机：", "Jump host: ");
        record_disconnect(&self.disconnect_reason, prefix, reason)
    }

    async fn check_server_key(
        &mut self,
        server_public_key: &ssh_key::PublicKey,
    ) -> Result<bool, Self::Error> {
        let fp = server_public_key
            .fingerprint(ssh_key::HashAlg::Sha256)
            .to_string();
        match russh::keys::check_known_hosts(&self.host, self.port, server_public_key) {
            Ok(true) => Ok(true),
            // 跳板机首次连接也需 TOFU 用户确认（不再自动信任，防中间人冒充堡垒机）
            Ok(false) => {
                if self.ask_trust(fp, false).await {
                    learn_known_host_locked(&self.host, self.port, server_public_key);
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            Err(_) => {
                if self.ask_trust(fp, true).await {
                    if let Err(e) = replace_known_host(&self.host, self.port, server_public_key) {
                        self.sink
                            .send(WorkerEvent::Error(match crate::i18n::current() {
                                crate::i18n::Lang::Zh => format!("更新 known_hosts 失败：{e}"),
                                crate::i18n::Lang::En => {
                                    format!("Failed to update known_hosts: {e}")
                                }
                            }));
                        return Ok(false);
                    }
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
        }
    }
}

/// worker 入口：在 tokio 任务中运行，直到断开。所有错误都转成 UI 事件上报。
async fn authenticate<H>(
    handle: &mut Handle<H>,
    username: &str,
    auth: &AuthMethod,
    sink: &UiSink,
    cmd_rx: &mut UnboundedReceiver<UiCommand>,
    prelude: &mut VecDeque<UiCommand>,
) -> anyhow::Result<bool>
where
    H: Handler,
    H::Error: std::error::Error + Send + Sync + 'static,
{
    let ok = match auth {
        AuthMethod::Interactive => {
            authenticate_interactive(handle, username, sink, cmd_rx, prelude).await?
        }
        AuthMethod::Password(pw) => {
            authenticate_password_login(handle, username, pw, sink, cmd_rx, prelude).await?
        }
        AuthMethod::KeyFile { path, passphrase } => {
            let key = russh::keys::load_secret_key(path, passphrase.as_deref())?;
            // RSA 密钥须用 rsa-sha2-512 签名（None 会退化为 SHA-1 的 ssh-rsa，被现代 OpenSSH 拒绝）。
            handle
                .authenticate_publickey(
                    username,
                    russh::keys::PrivateKeyWithHashAlg::new(
                        Arc::new(key),
                        Some(russh::keys::HashAlg::Sha512),
                    ),
                )
                .await?
                .success()
        }
        AuthMethod::Agent => authenticate_agent(handle, username).await?,
    };
    Ok(ok)
}

/// 落盘密文的前缀（与 `store::crypto::ENC_PREFIX` 相同）。解密失败时 `decrypt_secret`
/// 会把密文原串交回来，拿去当密码必然认证失败。
const UNDECRYPTED_SECRET_PREFIX: &str = "enc:v1:";

fn password_looks_undecrypted(pw: &str) -> bool {
    pw.starts_with(UNDECRYPTED_SECRET_PREFIX)
}

/// 「密码」认证：先走 SSH 协议里的 `password` 方法（0.23 及更早就是这样）。
///
/// kbd-int 只在 password **已经不在** remaining_methods 里、但还有
/// keyboard-interactive 时再试（`PasswordAuthentication no` 那一类）。
/// 两种方法都开着时，密码错了 remaining 里仍有 password——再打一遍 kbd-int
/// 会把同一密码送两次，MaxAuthTries / fail2ban / 域账号锁定都按两次失败计。
///
/// `partial_success` 表示这一步被接受、还要继续别的方法：可以接着做 kbd-int，
/// 但不要再自动填登录密码。
fn should_try_kbd_after_password(
    remaining_methods: &russh::MethodSet,
    partial_success: bool,
) -> bool {
    use russh::MethodKind;
    remaining_methods.contains(&MethodKind::KeyboardInteractive)
        && (!remaining_methods.contains(&MethodKind::Password) || partial_success)
}

fn should_autofill_kbd_password(already_filled: bool, echo: &[bool]) -> bool {
    !already_filled && echo.len() == 1 && !echo[0]
}

async fn authenticate_password_login<H>(
    handle: &mut Handle<H>,
    username: &str,
    pw: &str,
    sink: &UiSink,
    cmd_rx: &mut UnboundedReceiver<UiCommand>,
    prelude: &mut VecDeque<UiCommand>,
) -> anyhow::Result<bool>
where
    H: Handler,
    H::Error: std::error::Error + Send + Sync + 'static,
{
    if password_looks_undecrypted(pw) {
        anyhow::bail!(
            "{}",
            crate::i18n::tr(
                "保存的密码无法解密：主密钥与密文不匹配。请重新编辑该连接并填写密码。",
                "Saved password could not be decrypted (master key mismatch). Re-edit the connection and enter the password again."
            )
        );
    }
    match handle.authenticate_password(username, pw).await {
        Ok(russh::client::AuthResult::Success) => return Ok(true),
        Ok(russh::client::AuthResult::Failure {
            remaining_methods,
            partial_success,
        }) => {
            // russh 在回复通道关掉时（对端拆连接）给的是 Ok(Failure) 而不是 Err。
            // 这时不能报成密码错。
            if handle.is_closed() {
                anyhow::bail!(
                    "{}",
                    crate::i18n::tr(
                        "连接在认证过程中中断",
                        "Connection lost during authentication"
                    )
                );
            }
            if !should_try_kbd_after_password(&remaining_methods, partial_success) {
                return Ok(false);
            }
            authenticate_password_via_kbd(
                handle,
                username,
                pw,
                sink,
                cmd_rx,
                prelude,
                !partial_success,
            )
            .await
        }
        Err(e) => Err(auth_transport_error(e)),
    }
}

fn auth_transport_error(e: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!(
        "{}: {e}",
        crate::i18n::tr(
            "连接在认证过程中中断",
            "Connection lost during authentication",
        )
    )
}

/// 用已保存的密码应答 kbd-int：最多自动填**第一轮、且只有一个不回显提示**。
/// 常见 PAM OTP（Google Authenticator）也是 echo=false，后续轮次必须弹窗。
async fn authenticate_password_via_kbd<H>(
    handle: &mut Handle<H>,
    username: &str,
    pw: &str,
    sink: &UiSink,
    cmd_rx: &mut UnboundedReceiver<UiCommand>,
    prelude: &mut VecDeque<UiCommand>,
    auto_fill: bool,
) -> anyhow::Result<bool>
where
    H: Handler,
    H::Error: std::error::Error + Send + Sync + 'static,
{
    use client::KeyboardInteractiveAuthResponse as Resp;
    let mut resp = handle
        .authenticate_keyboard_interactive_start(username.to_string(), None)
        .await
        .map_err(auth_transport_error)?;
    let mut already_filled = false;
    let mut empty_rounds = 0u32;
    loop {
        match resp {
            Resp::Success => return Ok(true),
            Resp::Failure { .. } => {
                if handle.is_closed() {
                    return Err(auth_transport_error(russh::Error::Disconnect));
                }
                return Ok(false);
            }
            Resp::InfoRequest {
                name,
                instructions,
                prompts,
            } => {
                if prompts.is_empty() {
                    empty_rounds += 1;
                    if empty_rounds > 16 {
                        anyhow::bail!(
                            "{}",
                            crate::i18n::tr(
                                "服务端返回过多空认证请求，已中止",
                                "Server sent too many empty auth prompts; aborted"
                            )
                        );
                    }
                    resp = handle
                        .authenticate_keyboard_interactive_respond(Vec::new())
                        .await
                        .map_err(auth_transport_error)?;
                    continue;
                }
                empty_rounds = 0;
                let echoes: Vec<bool> = prompts.iter().map(|p| p.echo).collect();
                let answers = if auto_fill && should_autofill_kbd_password(already_filled, &echoes)
                {
                    already_filled = true;
                    vec![pw.to_string()]
                } else {
                    sink.send(WorkerEvent::KbdPrompt {
                        name,
                        instructions,
                        prompts: prompts.iter().map(|p| (p.prompt.clone(), p.echo)).collect(),
                    });
                    match wait_kbd_answers(cmd_rx, prelude).await {
                        Ok(a) => a,
                        Err(end) => return Err(kbd_aborted(end)),
                    }
                };
                resp = handle
                    .authenticate_keyboard_interactive_respond(answers)
                    .await
                    .map_err(auth_transport_error)?;
            }
        }
    }
}

#[derive(Debug)]
enum KbdWaitEnd {
    /// 用户在提示框里点了断开。
    Cancelled,
    /// 命令通道关了（worker 正在退出）。
    Closed,
}

fn kbd_aborted(end: KbdWaitEnd) -> anyhow::Error {
    match end {
        KbdWaitEnd::Cancelled => anyhow::anyhow!(
            "{}",
            crate::i18n::tr("已取消认证", "Authentication cancelled")
        ),
        KbdWaitEnd::Closed => anyhow::anyhow!(
            "{}",
            crate::i18n::tr(
                "连接在认证过程中中断",
                "Connection lost during authentication"
            )
        ),
    }
}

/// 等键盘交互的回答。Resize / 转发 / 按键等非认证命令先存进 `prelude`，
/// 认证结束后由开 PTY 的逻辑消化——首帧 Resize 若在这里被丢掉，会话会
/// 以 80×24 打开并再空等一轮尺寸。
async fn wait_kbd_answers(
    cmd_rx: &mut UnboundedReceiver<UiCommand>,
    prelude: &mut VecDeque<UiCommand>,
) -> Result<Vec<String>, KbdWaitEnd> {
    loop {
        match cmd_rx.recv().await {
            Some(UiCommand::KbdResponse(a)) => return Ok(a),
            Some(UiCommand::Disconnect) => return Err(KbdWaitEnd::Cancelled),
            None => return Err(KbdWaitEnd::Closed),
            Some(other) => prelude.push_back(other),
        }
    }
}

/// 用本机 ssh-agent 中的私钥逐个尝试认证。
async fn authenticate_agent<H>(handle: &mut Handle<H>, username: &str) -> anyhow::Result<bool>
where
    H: Handler,
    H::Error: std::error::Error + Send + Sync + 'static,
{
    use russh::keys::agent::client::AgentClient;
    use russh::keys::agent::AgentIdentity;

    let cannot = |e: String| match crate::i18n::current() {
        crate::i18n::Lang::Zh => format!("无法连接 ssh-agent（SSH_AUTH_SOCK 是否已设置？）：{e}"),
        crate::i18n::Lang::En => format!("Cannot reach ssh-agent: {e}"),
    };
    #[cfg(unix)]
    let mut agent = AgentClient::connect_env()
        .await
        .map_err(|e| anyhow::anyhow!("{}", cannot(e.to_string())))?
        .dynamic();
    #[cfg(windows)]
    let mut agent = AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent")
        .await
        .map_err(|e| anyhow::anyhow!("{}", cannot(e.to_string())))?
        .dynamic();

    let ids = agent.request_identities().await?;
    if ids.is_empty() {
        anyhow::bail!(
            "{}",
            crate::i18n::tr(
                "ssh-agent 中没有可用私钥（先 ssh-add）",
                "No keys in ssh-agent (run ssh-add)"
            )
        );
    }
    for id in ids {
        let AgentIdentity::PublicKey { key, .. } = id else {
            continue;
        };
        // RSA 须用 rsa-sha2-512；其它算法 hash_alg 用 None
        let hash_alg = if matches!(key.algorithm(), russh::keys::ssh_key::Algorithm::Rsa { .. }) {
            Some(russh::keys::HashAlg::Sha512)
        } else {
            None
        };
        match handle
            .authenticate_publickey_with(username, key, hash_alg, &mut agent)
            .await
        {
            Ok(res) if res.success() => return Ok(true),
            Ok(_) => {}
            Err(e) => {
                if handle.is_closed() {
                    return Err(e.into());
                }
                // 单把私钥签名失败（如未解锁的硬件令牌/旧 agent 不支持 SHA-512）不中止遍历，继续试后续密钥
                log::debug!("ssh-agent 单把密钥认证失败，继续尝试下一把：{e}");
            }
        }
    }
    Ok(false)
}

/// 把远端 agent-forward 通道与本机 ssh-agent（unix socket / Windows 命名管道）双向对接。
async fn bridge_local_agent(channel: Channel<client::Msg>) -> anyhow::Result<()> {
    let mut remote = channel.into_stream();
    #[cfg(unix)]
    {
        let sock = std::env::var("SSH_AUTH_SOCK").map_err(|_| {
            anyhow::anyhow!(
                "{}",
                crate::i18n::tr("SSH_AUTH_SOCK 未设置", "SSH_AUTH_SOCK not set")
            )
        })?;
        let mut local = tokio::net::UnixStream::connect(sock).await?;
        tokio::io::copy_bidirectional(&mut remote, &mut local).await?;
    }
    #[cfg(windows)]
    {
        let mut local = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(r"\\.\pipe\openssh-ssh-agent")?;
        tokio::io::copy_bidirectional(&mut remote, &mut local).await?;
    }
    Ok(())
}

/// 解析本机 `DISPLAY` → `(screen, unix socket, 真 MIT cookie)`。
/// 真 cookie 不离开本进程；发给远端的是一次性假 cookie。
///
/// `xauth list` 是同步子进程。XAUTHORITY 落在卡住的 NFS 上时会一直不返回，
/// 所以放到 `spawn_blocking`，不占着 SSH worker 的异步任务。
async fn resolve_local_x11() -> Option<(u32, std::path::PathBuf, [u8; 16])> {
    tokio::task::spawn_blocking(resolve_local_x11_blocking)
        .await
        .ok()
        .flatten()
}

fn resolve_local_x11_blocking() -> Option<(u32, std::path::PathBuf, [u8; 16])> {
    #[cfg(not(unix))]
    {
        return None;
    }
    #[cfg(unix)]
    {
        let display = std::env::var("DISPLAY").ok()?;
        let (sock, screen) = if display.starts_with('/') {
            // macOS XQuartz launchd Unix socket（如 /private/tmp/com.apple.launchd.xxx/org.xquartz:0）
            let p = std::path::PathBuf::from(&display);
            if p.exists() {
                let screen = display
                    .rsplit_once(':')
                    .and_then(|(_, r)| r.split('.').nth(1))
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(0);
                (p, screen)
            } else {
                return None;
            }
        } else {
            let host = display.rsplit_once(':').map(|(h, _)| h)?;
            if !host.is_empty() && host != "unix" {
                // 远端 TCP DISPLAY 不得误连本机 /tmp/.X11-unix
                return None;
            }
            let (disp_n, screen) = parse_x11_display(&display)?;
            let sock = std::path::PathBuf::from(format!("/tmp/.X11-unix/X{disp_n}"));
            if !sock.exists() {
                return None;
            }
            (sock, screen)
        };
        let real = x11_mit_cookie(&display)?;
        Some((screen, sock, real))
    }
}

/// `DISPLAY` 形如 `:0` / `:0.1` / `host:10.0` → `(display_number, screen)`。
#[cfg(any(unix, test))]
fn parse_x11_display(display: &str) -> Option<(u32, u32)> {
    let rest = display.rsplit_once(':').map(|(_, r)| r)?;
    if rest.is_empty() {
        return None;
    }
    let mut parts = rest.split('.');
    let n: u32 = parts.next()?.parse().ok()?;
    let screen: u32 = parts.next().unwrap_or("0").parse().ok()?;
    Some((n, screen))
}

#[cfg(unix)]
fn decode_hex_cookie(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn cookie_hex(c: &[u8; 16]) -> String {
    c.iter().map(|b| format!("{b:02x}")).collect()
}

fn random_x11_cookie() -> [u8; 16] {
    let mut b = [0u8; 16];
    if getrandom::getrandom(&mut b).is_ok() {
        return b;
    }
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut b).is_ok() {
            return b;
        }
    }
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    for (i, slot) in b.iter_mut().enumerate() {
        *slot = ((t >> (i * 5)) as u8).wrapping_add((i as u8).wrapping_mul(41));
    }
    b
}

/// 从 `xauth list $DISPLAY` 取 16 字节 MIT-MAGIC-COOKIE-1。
#[cfg(unix)]
fn x11_mit_cookie(display: &str) -> Option<[u8; 16]> {
    let out = std::process::Command::new("xauth")
        .args(["list", display])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 3 && parts[parts.len() - 2] == "MIT-MAGIC-COOKIE-1" {
            if let Some(cookie) = decode_hex_cookie(parts[parts.len() - 1]) {
                return Some(cookie);
            }
        }
    }
    None
}

/// 生成假 cookie 写入 `slot`。返回 `(screen, 假 cookie 的十六进制)`，后者才是 `request_x11` 的载荷。
async fn install_fake_x11(slot: &X11Slot) -> Option<(u32, String)> {
    let (screen, sock, real) = resolve_local_x11().await?;
    let mut fake = random_x11_cookie();
    if fake == real {
        fake[0] ^= 0xff;
    }
    let hex = cookie_hex(&fake);
    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(X11Auth { sock, real, fake });
    Some((screen, hex))
}

fn x11_pad4(n: usize) -> usize {
    (4 - (n % 4)) % 4
}

/// 把 X11 连接握手里的假 cookie 换成真 cookie。对不上假 cookie 就拒绝，不接到本机 X。
fn rewrite_x11_client_prefix(
    buf: &[u8],
    fake: &[u8; 16],
    real: &[u8; 16],
) -> Result<Vec<u8>, &'static str> {
    if buf.len() < 12 {
        return Err("x11 prefix short");
    }
    let be = match buf[0] {
        b'B' => true,
        b'l' => false,
        _ => return Err("x11 byte order"),
    };
    let u16_at = |off: usize| -> u16 {
        let pair = [buf[off], buf[off + 1]];
        if be {
            u16::from_be_bytes(pair)
        } else {
            u16::from_le_bytes(pair)
        }
    };
    let name_len = u16_at(6) as usize;
    let data_len = u16_at(8) as usize;
    if name_len > 256 || data_len > 256 {
        return Err("x11 auth too long");
    }
    let total = 12 + name_len + x11_pad4(name_len) + data_len + x11_pad4(data_len);
    if buf.len() < total {
        return Err("x11 prefix truncated");
    }
    let name = &buf[12..12 + name_len];
    if name != b"MIT-MAGIC-COOKIE-1" {
        return Err("x11 auth protocol");
    }
    let data_at = 12 + name_len + x11_pad4(name_len);
    if &buf[data_at..data_at + data_len] != fake {
        return Err("x11 cookie mismatch");
    }
    let mut out = buf[..total].to_vec();
    out[data_at..data_at + data_len].copy_from_slice(real);
    Ok(out)
}

/// 远端连上 X 转发口之后若一个字节都不发，两次 `read_exact` 会把这条通道和任务
/// 永远挂住。握手本身只有十几字节，超时就拆掉。
#[cfg(unix)]
const X11_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(unix)]
async fn read_x11_exact(
    remote: &mut (impl tokio::io::AsyncRead + Unpin),
    buf: &mut [u8],
) -> anyhow::Result<()> {
    use tokio::io::AsyncReadExt;
    match tokio::time::timeout(X11_HANDSHAKE_TIMEOUT, remote.read_exact(buf)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => anyhow::bail!(
            "{}",
            crate::i18n::tr("X11 握手超时", "X11 handshake timed out")
        ),
    }
}

#[cfg(unix)]
async fn bridge_local_x11(channel: Channel<client::Msg>, auth: X11Auth) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut remote = channel.into_stream();
    let mut hdr = [0u8; 12];
    read_x11_exact(&mut remote, &mut hdr).await?;
    let be = match hdr[0] {
        b'B' => true,
        b'l' => false,
        _ => anyhow::bail!("X11 字节序无效"),
    };
    let name_len = {
        let pair = [hdr[6], hdr[7]];
        if be {
            u16::from_be_bytes(pair)
        } else {
            u16::from_le_bytes(pair)
        }
    } as usize;
    let data_len = {
        let pair = [hdr[8], hdr[9]];
        if be {
            u16::from_be_bytes(pair)
        } else {
            u16::from_le_bytes(pair)
        }
    } as usize;
    if name_len > 256 || data_len > 256 {
        anyhow::bail!("X11 认证字段过长");
    }
    let rest = name_len + x11_pad4(name_len) + data_len + x11_pad4(data_len);
    let mut prefix = vec![0u8; 12 + rest];
    prefix[..12].copy_from_slice(&hdr);
    read_x11_exact(&mut remote, &mut prefix[12..]).await?;
    let rewritten = rewrite_x11_client_prefix(&prefix, &auth.fake, &auth.real)
        .map_err(|e| anyhow::anyhow!(e))?;
    let mut local = tokio::net::UnixStream::connect(&auth.sock).await?;
    local.write_all(&rewritten).await?;
    tokio::io::copy_bidirectional(&mut remote, &mut local).await?;
    Ok(())
}

#[cfg(not(unix))]
async fn bridge_local_x11(_channel: Channel<client::Msg>, _auth: X11Auth) -> anyhow::Result<()> {
    anyhow::bail!("X11 转发仅支持 Unix")
}

/// 把一条反向转发来的通道交给本进程的 MCP 处理端（`app::serve_forwarded`），连接就归这个会话。
/// 直接在进程内处理、不经本机任何 socket，所以各平台一样（Windows 上没有本机 socket）。
fn bridge_local_mcp(channel: Channel<client::Msg>, session_uid: u64) {
    crate::app::serve_forwarded(channel.into_stream(), session_uid);
}

/// `-R` 路由：按远端报告的 connected_address:port 精确匹配。
/// 同一端口只有一条登记时，才按端口兜底（sshd 常把 `0.0.0.0` 报成 `127.0.0.1`）。
/// 同端口多条时不做地址别名，避免串到另一条本机目标。
fn lookup_remote_fwd(table: &RemoteFwdTable, addr: &str, port: u32) -> Option<(String, u16)> {
    let map = table.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(v) = map.get(&(addr.to_string(), port)) {
        return Some(v.clone());
    }
    let mut by_port = map.iter().filter(|((_, p), _)| *p == port);
    let first = by_port.next()?;
    if by_port.next().is_none() {
        return Some(first.1.clone());
    }
    None
}

/// 把 forwarded-tcpip 通道桥到本机 TCP 目标（带 10s 连接超时，避免半开目标长期占满任务）。
async fn bridge_local_tcp(
    channel: Channel<client::Msg>,
    host: &str,
    port: u16,
) -> anyhow::Result<()> {
    let mut remote = channel.into_stream();
    let mut local = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::net::TcpStream::connect((host, port)),
    )
    .await
    .map_err(|_| anyhow::anyhow!("连接本机目标 {host}:{port} 超时"))??;
    tokio::io::copy_bidirectional(&mut remote, &mut local).await?;
    Ok(())
}

/// 键盘交互（keyboard-interactive）认证：循环把服务器提示交给 UI、等回答再提交，
/// 直至成功或失败。支持 OTP / 二次验证等多步提示。响应经 `cmd_rx` 收 `KbdResponse`。
async fn authenticate_interactive<H>(
    handle: &mut Handle<H>,
    username: &str,
    sink: &UiSink,
    cmd_rx: &mut UnboundedReceiver<UiCommand>,
    prelude: &mut VecDeque<UiCommand>,
) -> anyhow::Result<bool>
where
    H: Handler,
    H::Error: std::error::Error + Send + Sync + 'static,
{
    use client::KeyboardInteractiveAuthResponse as Resp;
    let mut resp = handle
        .authenticate_keyboard_interactive_start(username.to_string(), None)
        .await?;
    let mut empty_rounds = 0u32;
    loop {
        match resp {
            Resp::Success => return Ok(true),
            Resp::Failure { .. } => {
                if handle.is_closed() {
                    return Err(auth_transport_error(russh::Error::Disconnect));
                }
                return Ok(false);
            }
            Resp::InfoRequest {
                name,
                instructions,
                prompts,
            } => {
                // 空提示组（部分服务器仅发指示信息）：直接回空响应推进（设上限防死循环）
                if prompts.is_empty() {
                    empty_rounds += 1;
                    if empty_rounds > 16 {
                        anyhow::bail!(
                            "{}",
                            crate::i18n::tr(
                                "服务端返回过多空认证请求，已中止",
                                "Server sent too many empty auth prompts; aborted"
                            )
                        );
                    }
                    resp = handle
                        .authenticate_keyboard_interactive_respond(Vec::new())
                        .await?;
                    continue;
                }
                empty_rounds = 0;
                sink.send(WorkerEvent::KbdPrompt {
                    name,
                    instructions,
                    prompts: prompts.iter().map(|p| (p.prompt.clone(), p.echo)).collect(),
                });
                // 等 UI 回答。断开是用户取消，不能再报成凭据错误。
                let answers = match wait_kbd_answers(cmd_rx, prelude).await {
                    Ok(a) => a,
                    Err(end) => return Err(kbd_aborted(end)),
                };
                resp = handle
                    .authenticate_keyboard_interactive_respond(answers)
                    .await?;
            }
        }
    }
}

/// 建立 TCP + SSH 握手并完成认证。可选经跳板机（ProxyJump）连接。
/// 返回目标主机句柄，以及需保持存活的跳板机句柄（None 表示直连）。
pub(super) async fn connect(
    cfg: &ConnectConfig,
    sink: &UiSink,
    hostkey_rx: UnboundedReceiver<bool>,
    cmd_rx: &mut UnboundedReceiver<UiCommand>,
    session_uid: u64,
) -> anyhow::Result<(
    Handle<ClientHandler>,
    Option<Handle<JumpHandler>>,
    RemoteFwdTable,
    X11Slot,
    McpForwardPathSlot,
    VecDeque<UiCommand>,
    DisconnectSlot,
)> {
    let config = Arc::new(client::Config {
        // 放宽到 180s / 5×30s keepalive，容忍短时网络抖动；同时启用 TCP_NODELAY，
        // 消除 MCP 握手/小包 JSON-RPC 在 Nagle + delayed-ACK 下的额外延迟。
        inactivity_timeout: Some(Duration::from_secs(180)),
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 5,
        nodelay: true,
        ..Default::default()
    });

    // 主机密钥确认通道：跳板机与目标主机共享（顺序询问，不并发）
    let decision_rx: HostKeyDecision = Arc::new(tokio::sync::Mutex::new(hostkey_rx));
    let prompting = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let remote_fwds: RemoteFwdTable = Arc::new(Mutex::new(HashMap::new()));
    let x11: X11Slot = Arc::new(Mutex::new(None));
    let mcp_forward_path: McpForwardPathSlot = Arc::new(Mutex::new(None));
    let disconnect_reason: DisconnectSlot = Arc::new(Mutex::new(None));
    // 键盘交互等待期间到达的 Resize 等命令。认证函数只往这里追加。
    let mut cmd_prelude = VecDeque::new();

    let target_handler = ClientHandler {
        host: cfg.host.clone(),
        port: cfg.port,
        sink: sink.clone(),
        decision_rx: decision_rx.clone(),
        agent_forward: cfg.forward_agent,
        x11: x11.clone(),
        // 与 ssh/mod.rs 里那个反向转发任务同一条件（见 `app::mcp_remote_enabled`）。通道进来时
        // `serve_forwarded` 还会再看一次开关，运行中关掉后已建立的连接也不再接。
        mcp_forward: crate::app::mcp_remote_enabled(),
        mcp_forward_path: mcp_forward_path.clone(),
        session_uid,
        remote_fwds: remote_fwds.clone(),
        fwd_limit: Arc::new(tokio::sync::Semaphore::new(128)),
        prompting: prompting.clone(),
        disconnect_reason: disconnect_reason.clone(),
    };

    let (mut handle, jump_keep) = if let Some(jump) = &cfg.jump {
        // 1) 先连跳板机并认证
        sink.send(WorkerEvent::Status(match crate::i18n::current() {
            crate::i18n::Lang::Zh => format!("正在连接跳板机 {}:{} …", jump.host, jump.port),
            crate::i18n::Lang::En => format!("Connecting jump {}:{} …", jump.host, jump.port),
        }));
        let jhandler = JumpHandler {
            host: jump.host.clone(),
            port: jump.port,
            sink: sink.clone(),
            decision_rx: decision_rx.clone(),
            prompting: prompting.clone(),
            disconnect_reason: disconnect_reason.clone(),
        };
        let mut jhandle = with_connect_timeout(
            async {
                Ok(client::connect(config.clone(), (jump.host.as_str(), jump.port), jhandler).await?)
            },
            &prompting,
        )
        .await?;
        if !authenticate(
            &mut jhandle,
            &jump.username,
            &jump.auth,
            sink,
            cmd_rx,
            &mut cmd_prelude,
        )
        .await?
        {
            anyhow::bail!(
                "{}",
                crate::i18n::tr("跳板机认证被拒绝", "Jump host auth rejected")
            );
        }
        // 2) 经跳板机打开到目标主机的 direct-tcpip 通道，并在该流上完成目标 SSH 握手
        sink.send(WorkerEvent::Status(match crate::i18n::current() {
            crate::i18n::Lang::Zh => format!("经跳板机连接 {}:{} …", cfg.host, cfg.port),
            crate::i18n::Lang::En => format!("Via jump to {}:{} …", cfg.host, cfg.port),
        }));
        let handle = with_connect_timeout(
            async {
                let ch = jhandle
                    .channel_open_direct_tcpip(cfg.host.clone(), cfg.port as u32, "127.0.0.1", 0)
                    .await?;
                Ok(client::connect_stream(config, ch.into_stream(), target_handler).await?)
            },
            &prompting,
        )
        .await?;
        (handle, Some(jhandle))
    } else {
        let handle = with_connect_timeout(
            async {
                Ok(client::connect(config, (cfg.host.as_str(), cfg.port), target_handler).await?)
            },
            &prompting,
        )
        .await?;
        (handle, None)
    };

    sink.send(WorkerEvent::Status(
        crate::i18n::tr("正在认证 …", "Authenticating …").into(),
    ));
    if !authenticate(
        &mut handle,
        &cfg.username,
        &cfg.auth,
        sink,
        cmd_rx,
        &mut cmd_prelude,
    )
    .await?
    {
        anyhow::bail!(
            "{}",
            crate::i18n::tr(
                "认证被拒绝（用户名/密码或密钥错误）",
                "Authentication rejected (bad credentials)"
            )
        );
    }
    Ok((handle, jump_keep, remote_fwds, x11, mcp_forward_path, cmd_prelude, disconnect_reason))
}

/// 打开带 PTY 的交互式 shell 通道。`forward_agent` 为真时请求 agent 转发；
/// `forward_x11` 为真时请求 X11 转发（本机 DISPLAY + xauth cookie）。
/// `cols`/`rows` 用 UI 上报的真实窗口尺寸，避免先以 80×24 起 shell 再 resize 闪屏。
pub(super) async fn open_shell(
    handle: &Handle<ClientHandler>,
    forward_agent: bool,
    forward_x11: bool,
    cols: u16,
    rows: u16,
    x11: &X11Slot,
    sink: &UiSink,
    tmux_session: Option<&str>,
) -> anyhow::Result<russh::Channel<client::Msg>> {
    // request_pty/request_shell 均为 &self；等 X11 的 CHANNEL_SUCCESS/FAILURE 需要 wait()
    let mut channel = handle.channel_open_session().await?;
    // 在该会话通道上请求 agent 转发；服务器随后回连的 auth-agent 通道由
    // ClientHandler::server_channel_open_agent_forward 桥接到本机 agent。
    if forward_agent {
        let _ = channel.agent_forward(false).await;
    }
    let cols = cols.max(1);
    let rows = rows.max(1);
    channel
        .request_pty(false, "xterm-256color", cols as u32, rows as u32, 0, 0, &[])
        .await?;
    // 固定 C.UTF-8，不用本机 LANG：远端没装 zh_CN.UTF-8 这类区域时每个会话都会报 locale 错误。
    // C.UTF-8 在常见发行版里都有，足够让中文文件名不被转义。
    let lang = "C.UTF-8";
    if let Err(e) = channel.set_env(false, "LANG", lang).await {
        log::debug!("set_env LANG={lang} 被拒或失败：{e}");
    }
    if let Err(e) = channel.set_env(false, "LC_ALL", lang).await {
        log::debug!("set_env LC_ALL={lang} 被拒或失败：{e}");
    }
    // 显式声明 TERM / 真彩色：许多工具（ls、bat、rg、nvim 等）靠 COLORTERM=truecolor
    // 才输出 SGR 38;2 / 48;2；仅 PTY 类型 xterm-256color 不足以开启 24 位色。
    let _ = channel.set_env(false, "TERM", "xterm-256color").await;
    let _ = channel.set_env(false, "COLORTERM", "truecolor").await;
    if forward_x11 {
        match install_fake_x11(x11).await {
            Some((screen, fake_hex)) => {
                // want_reply=false 时 sshd 不回 CHANNEL_FAILURE，拒绝路径永远走不到。
                // 先等 Success/Failure，再开 shell，避免这条应答混进后面的终端数据。
                let rejected = match channel
                    .request_x11(true, false, "MIT-MAGIC-COOKIE-1", fake_hex, screen)
                    .await
                {
                    Err(e) => Some(e.to_string()),
                    Ok(()) => {
                        if x11_request_accepted(&mut channel).await {
                            None
                        } else {
                            Some(
                                crate::i18n::tr(
                                    "远端拒绝了 X11 转发（X11Forwarding 未开，或未安装 xauth）",
                                    "remote rejected X11 forwarding (X11Forwarding off, or xauth missing)",
                                )
                                .into(),
                            )
                        }
                    }
                };
                if let Some(why) = rejected {
                    *x11.lock().unwrap_or_else(|err| err.into_inner()) = None;
                    sink.send(WorkerEvent::Status(match crate::i18n::current() {
                        crate::i18n::Lang::Zh => format!("X11 转发请求被拒绝：{why}"),
                        crate::i18n::Lang::En => format!("X11 forwarding request rejected: {why}"),
                    }));
                }
            }
            None => {
                sink.send(WorkerEvent::Status(match crate::i18n::current() {
                    crate::i18n::Lang::Zh => {
                        "已开启 X11 转发，但本机 DISPLAY/xauth 不可用，已跳过".into()
                    }
                    crate::i18n::Lang::En => {
                        "X11 forwarding enabled, but local DISPLAY/xauth unavailable; skipped"
                            .into()
                    }
                }));
            }
        }
    }
    match tmux_session {
        Some(name) => channel.exec(false, tmux_command(name)).await?,
        None => channel.request_shell(false).await?,
    }
    Ok(channel)
}

/// 持久会话：在 PTY 里直接运行 tmux（代替普通 shell），服务器没装 tmux 就退回登录 shell。
///
/// - `-L ishell`：独立的 tmux 服务器，不碰用户自己的 tmux 会话；`-f /dev/null` 不读用户的
///   `~/.tmux.conf`，保证下面这几项选项生效、行为可预期。
/// - `-A -D`：会话已存在就接入，并踢掉残留的旧客户端（断线留下的幽灵连接会把窗口尺寸卡住）。
/// - 选项让它用起来像普通终端：不显示状态栏；`escape-time` 调小（默认 500ms 会让 claude 里的
///   Esc 明显迟钝）；关闭备用屏幕（`smcup@:rmcup@`），输出照常进 iShell 自己的滚动历史，
///   鼠标滚动、选择复制不受影响；透传真彩色；放行内层程序的 OSC 52（claude 复制靠它）。
/// - **顺序有讲究**：选项必须在 `new-session` 之前设（先 `start-server`）。tmux 3.7b 实测：
///   先 `new-session` 再 `set terminal-overrides`，首个接入的客户端仍会进备用屏幕。
///
/// `name` 由 [`crate::proto::tmux_session_name`] 生成，只含 `[A-Za-z0-9_-]`，单引号足够安全。
pub(super) fn tmux_command(name: &str) -> String {
    let fallback = crate::i18n::tr(
        "[iShell] 服务器未安装 tmux，已使用普通 shell（持久会话不可用）",
        "[iShell] tmux not found on server; using a plain shell (no persistent session)",
    );
    // `\;` 交给 sh 后成为 tmux 的命令分隔符 `;`。
    let tmux = [
        r"exec tmux -L ishell -f /dev/null start-server",
        r"set -g status off",
        r"set -sg escape-time 10",
        // 数组选项写固定下标（远离 tmux 自带的 0..十几），不用 `-a` 追加：每次连接都会对已在跑的
        // 服务器重放这串命令，追加会每连一次叠一份，写固定格只是覆盖。
        r"set -s 'terminal-overrides[100]' '*:smcup@:rmcup@'",
        r"set -s 'terminal-features[100]' '*:RGB'",
        // claude 在 tmux 里接管鼠标拖选后用 OSC 52 复制；tmux 默认只自己写剪贴板、吞掉内层
        // 程序的 OSC 52。`on` 放行，`clipboard` 告诉 tmux 外层（iShell）认 OSC 52。
        r"set -s set-clipboard on",
        r"set -s 'terminal-features[101]' '*:clipboard'",
        &format!("new-session -A -D -s '{name}'"),
    ]
    .join(r" \; ");
    format!(
        r#"if command -v tmux >/dev/null 2>&1; then {tmux}; fi; printf '%s\r\n' '{fallback}'; exec "${{SHELL:-/bin/sh}}" -l"#
    )
}

/// 结束一个 iShell 持久会话。名字不是 [`crate::proto::is_ishell_tmux_name`] 认可的格式就返回
/// None——侧栏里的名字来自远端输出，不能原样拼进命令。
pub(super) fn tmux_kill_command(name: &str) -> Option<String> {
    crate::proto::is_ishell_tmux_name(name)
        .then(|| format!("tmux -L ishell kill-session -t '{name}'"))
}

/// `request_x11(want_reply=true)` 只是把请求送出去。sshd 接受与否要看随后的
/// CHANNEL_SUCCESS / CHANNEL_FAILURE。
const X11_REPLY_TIMEOUT: Duration = Duration::from_secs(5);

async fn x11_request_accepted(channel: &mut Channel<client::Msg>) -> bool {
    let deadline = tokio::time::Instant::now() + X11_REPLY_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return false;
        }
        match tokio::time::timeout(left, channel.wait()).await {
            Ok(Some(ChannelMsg::Success)) => return true,
            Ok(Some(ChannelMsg::Failure)) | Ok(None) | Err(_) => return false,
            Ok(Some(_)) => {}
        }
    }
}

/// 在独立通道上打开 SFTP 子系统。
pub(super) async fn open_sftp(
    handle: &Handle<ClientHandler>,
) -> anyhow::Result<russh_sftp::client::SftpSession> {
    let channel = handle.channel_open_session().await?;
    channel.request_subsystem(true, "sftp").await?;
    let sftp = russh_sftp::client::SftpSession::new(channel.into_stream()).await?;
    // 放宽每请求超时（默认 10s）：弱网下大目录列举/元数据往返较慢，给足时间避免误判失败；
    // 通道真死时 russh-sftp 会以「sender dropped / session closed」快速报错，不受此超时拖累。
    sftp.set_timeout(SFTP_REQUEST_TIMEOUT_SECS);
    Ok(sftp)
}

/// 一次 exec 捕获允许在内存里累积的 stdout 上限。
///
/// 这几个函数原先是无界 `extend_from_slice`：远端命令输出多少就在本进程里攒多少。调用点
/// 现在都是自己拼的命令，但其中两条的输出**由远端文件决定大小**——`pdftotext <书> -` 会把
/// 整本 PDF 的文本全倒出来，`pdftoppm -r 300` 渲染一张 A0 图纸是上亿像素的 PNG。都不需要
/// 恶意构造，一个大文件就够把 GUI 进程撑爆。
///
/// 64 MiB 的取法：单页 PNG 常见是几 MB（A4/300dpi 约 1240×1754），整本书的纯文本通常几 MB，
/// 都留了一个数量级的余量；真超过了，报错也远好过 OOM。
pub(super) const EXEC_CAPTURE_LIMIT: usize = 64 * 1024 * 1024;

/// stderr 只是给人看的诊断文本，攒够这些就不再追加（但**继续读到通道关闭**，否则拿不到
/// 退出码）。不像 stdout 那样超限即失败：一条命令刷了一堆警告到 stderr 但其实成功了，
/// 为此把整个操作判失败是本末倒置。
const EXEC_STDERR_LIMIT: usize = 256 * 1024;

fn exec_overflow(cmd: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "{}",
        match crate::i18n::current() {
            crate::i18n::Lang::Zh => format!(
                "远端命令输出超过 {} MiB 上限，已中止读取：{cmd}",
                EXEC_CAPTURE_LIMIT / 1024 / 1024
            ),
            crate::i18n::Lang::En => format!(
                "remote command output exceeded the {} MiB limit, aborted: {cmd}",
                EXEC_CAPTURE_LIMIT / 1024 / 1024
            ),
        }
    )
}

/// 往诊断缓冲里追加，攒到上限就不再增长（内容截断，不报错）。
fn push_capped(buf: &mut Vec<u8>, data: &[u8], limit: usize) {
    if buf.len() >= limit {
        return;
    }
    let room = limit - buf.len();
    buf.extend_from_slice(&data[..room.min(data.len())]);
}

/// 打开一次性 exec 通道执行命令并收集 stdout。
pub(super) async fn exec_capture(
    handle: &Handle<ClientHandler>,
    cmd: &str,
) -> anyhow::Result<String> {
    // wait(&mut self) 需要可变借用
    let mut channel = handle.channel_open_session().await?;
    channel.exec(true, cmd).await?;
    let mut buf = Vec::new();
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { data } => {
                if buf.len() + data.len() > EXEC_CAPTURE_LIMIT {
                    return Err(exec_overflow(cmd));
                }
                buf.extend_from_slice(&data);
            }
            ChannelMsg::ExitStatus { .. } => {}
            ChannelMsg::Eof | ChannelMsg::Close => break,
            _ => {}
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// 流式 exec 的收场状态。
pub(super) struct StreamEnd {
    /// 输出字节数超限，提前断开（远端进程随通道关闭而死）。已交出去的行仍然有效。
    pub capped: bool,
    /// `cancel` 被置位，提前断开。
    pub cancelled: bool,
    /// stderr 里以 `err_prefix` 开头的行数（例如 `du: ` 开头的诊断 = 读不了的目录数）。
    pub err_lines: u64,
}

/// 打开一次性 exec 通道，**按行**把 stdout 交给 `on_line`，不在内存里攒整份输出。
///
/// 给占用分析这类输出量由远端目录大小决定的命令用：`du -a` 在百万级目录上会打出
/// 上百 MB，全量缓冲（`exec_capture`）会直接撞上限报错；按行解析则内存与输出量无关。
/// 超过 `max_bytes` 或 `cancel` 置位都会提前断开通道（远端进程写管道时收到 SIGPIPE
/// 自然死掉），由调用方决定已收到的部分够不够凑出一份「不完整」的结果。
///
/// 行按原始字节在 `\n` 处切开再转 UTF-8，多字节字符不会被通道分片拦腰斩断。
pub(super) async fn exec_stream(
    handle: &Handle<ClientHandler>,
    cmd: &str,
    max_bytes: usize,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    err_prefix: Option<&str>,
    mut on_line: impl FnMut(&str),
) -> anyhow::Result<StreamEnd> {
    use std::sync::atomic::Ordering;
    let mut channel = handle.channel_open_session().await?;
    channel.exec(true, cmd).await?;
    let mut buf: Vec<u8> = Vec::new();
    let mut err_buf: Vec<u8> = Vec::new();
    let mut read = 0usize;
    let mut end = StreamEnd {
        capped: false,
        cancelled: false,
        err_lines: 0,
    };
    // 取消旗标只在「来了一条消息」时查的话，远端 `du` 卡在慢盘上一行也不吐，取消就要等到它
    // 吐出下一行——可能是几分钟。所以另有一个定时器，没消息也每 200ms 看一眼。
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let msg = tokio::select! {
            m = channel.wait() => m,
            _ = tick.tick() => {
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    end.cancelled = true;
                    break;
                }
                continue;
            }
        };
        let Some(msg) = msg else { break };
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            end.cancelled = true;
            break;
        }
        match msg {
            ChannelMsg::Data { data } => {
                read += data.len();
                if read > max_bytes {
                    end.capped = true;
                    break;
                }
                buf.extend_from_slice(&data);
                // 逐行切出，整块只 drain 一次（逐行 drain 是 O(n²)）。
                let mut start = 0;
                for (i, b) in buf.iter().enumerate() {
                    if *b == b'\n' {
                        on_line(&String::from_utf8_lossy(&buf[start..i]));
                        start = i + 1;
                    }
                }
                buf.drain(..start);
            }
            ChannelMsg::ExtendedData { data, ext: 1 } => {
                if let Some(pre) = err_prefix {
                    // 每行只需保留至多 `pre.len()` 字节做前缀判定：内存严格有界，且单块多行不漏计。
                    let want = pre.as_bytes();
                    for &b in data.iter() {
                        if b == b'\n' {
                            if err_buf.starts_with(want) {
                                end.err_lines += 1;
                            }
                            err_buf.clear();
                        } else if err_buf.len() < want.len() {
                            err_buf.push(b);
                        }
                    }
                }
            }
            ChannelMsg::Eof | ChannelMsg::Close => break,
            _ => {}
        }
    }
    if !end.capped && !end.cancelled && !buf.is_empty() {
        on_line(&String::from_utf8_lossy(&buf));
    }
    if let Some(pre) = err_prefix {
        if !err_buf.is_empty() && err_buf.starts_with(pre.as_bytes()) {
            end.err_lines += 1;
        }
    }
    Ok(end)
}

/// 执行命令并捕获二进制 stdout：返回 (退出码, stdout 字节, stderr 文本)。
/// 与 exec_capture 的区别：stdout 不做 UTF-8 转换（PDF 页 PNG 等二进制输出用）。
pub(super) async fn exec_capture_bytes(
    handle: &Handle<ClientHandler>,
    cmd: &str,
) -> anyhow::Result<(i32, Vec<u8>, String)> {
    let mut channel = handle.channel_open_session().await?;
    channel.exec(true, cmd).await?;
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut code = -1i32;
    // 读到通道关闭为止（ExitStatus 可能在 Eof 前后到达，不能提前 break）
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { data } => {
                if out.len() + data.len() > EXEC_CAPTURE_LIMIT {
                    return Err(exec_overflow(cmd));
                }
                out.extend_from_slice(&data);
            }
            ChannelMsg::ExtendedData { data, ext: 1 } => {
                push_capped(&mut err, &data, EXEC_STDERR_LIMIT)
            }
            ChannelMsg::ExitStatus { exit_status } => code = exit_status as i32,
            _ => {}
        }
    }
    Ok((code, out, String::from_utf8_lossy(&err).into_owned()))
}

/// 执行命令，返回 (退出码, stderr)。
pub(super) async fn exec_status(
    handle: &Handle<ClientHandler>,
    cmd: &str,
) -> anyhow::Result<(i32, String)> {
    let mut channel = handle.channel_open_session().await?;
    channel.exec(true, cmd).await?;
    let mut code = -1i32;
    let mut err = Vec::new();
    // 注意：ExitStatus 通常在 Eof 之前到达，但不能在 Eof 处提前 break，
    // 否则可能漏掉退出码；这里一直读到通道关闭（wait 返回 None）。
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::ExtendedData { data, ext: 1 } => {
                push_capped(&mut err, &data, EXEC_STDERR_LIMIT)
            }
            ChannelMsg::ExitStatus { exit_status } => code = exit_status as i32,
            _ => {}
        }
    }
    Ok((code, String::from_utf8_lossy(&err).into_owned()))
}

/// 执行命令并把 `input` 写进它的 stdin，返回 (退出码, stdout, stderr)。
///
/// 要往远端交一段**不能出现在命令行里**的内容（密钥）时用它：命令行在远端的 `ps` 里同账号别的
/// 进程都看得见，stdin 看不见。
pub(super) async fn exec_with_stdin(
    handle: &Handle<ClientHandler>,
    cmd: &str,
    input: &[u8],
) -> anyhow::Result<(i32, String, String)> {
    let mut channel = handle.channel_open_session().await?;
    channel.exec(true, cmd).await?;
    channel.data(input).await?;
    channel.eof().await?;
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut code = -1i32;
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { data } => push_capped(&mut out, &data, EXEC_STDERR_LIMIT),
            ChannelMsg::ExtendedData { data, ext: 1 } => {
                push_capped(&mut err, &data, EXEC_STDERR_LIMIT)
            }
            ChannelMsg::ExitStatus { exit_status } => code = exit_status as i32,
            _ => {}
        }
    }
    Ok((
        code,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    ))
}

#[cfg(test)]
mod tmux_command_tests {
    use super::{tmux_command, tmux_kill_command};

    #[test]
    fn kill_command_quotes_valid_name() {
        assert_eq!(
            tmux_kill_command("ishell-a-1").as_deref(),
            Some("tmux -L ishell kill-session -t 'ishell-a-1'")
        );
    }

    #[test]
    fn kill_command_rejects_unsafe_name() {
        assert_eq!(tmux_kill_command("ishell-a';reboot;'"), None);
        assert_eq!(tmux_kill_command("other"), None);
    }

    #[test]
    fn tmux_command_quotes_name_and_orders_options() {
        let c = tmux_command("ishell-a-1");
        assert!(c.contains("tmux -L ishell -f /dev/null start-server"), "{c}");
        assert!(c.contains("new-session -A -D -s 'ishell-a-1'"), "{c}");
        // 选项必须排在 new-session 之前，否则首个客户端仍会进备用屏幕（实测 tmux 3.7b）
        let opt = c.find("smcup@:rmcup@").expect("关闭备用屏幕");
        let new = c.find("new-session").unwrap();
        assert!(opt < new, "{c}");
        assert!(c.contains("status off") && c.contains("escape-time 10"), "{c}");
    }

    /// tmux 即使 `mouse off` 也会把内层程序的鼠标上报透传给 iShell，claude 便接管拖选并用
    /// OSC 52 写剪贴板；而 tmux 默认 `set-clipboard external` 会吞掉内层的 OSC 52——
    /// 结果持久会话里的 claude「选得中、复制不了」。必须显式放行。
    #[test]
    fn tmux_command_forwards_osc52_clipboard() {
        let c = tmux_command("ishell-a-1");
        let clip = c.find("set -s set-clipboard on").expect("放行 OSC 52");
        assert!(c.contains("*:clipboard"), "{c}");
        assert!(clip < c.find("new-session").unwrap(), "{c}");
    }

    /// 每次连接都会对已在跑的 tmux 服务器重放这些选项：用 `-a` 追加的话每连一次就多一份
    /// （实测 `smcup@:rmcup@` 叠了 11 份）。改成写固定下标，重放只是覆盖同一格。
    #[test]
    fn tmux_command_sets_array_options_idempotently() {
        let c = tmux_command("ishell-a-1");
        assert!(!c.contains("set -ga"), "{c}");
        assert!(c.contains("'terminal-overrides[100]' '*:smcup@:rmcup@'"), "{c}");
        assert!(c.contains("'terminal-features[100]' '*:RGB'"), "{c}");
        assert!(c.contains("'terminal-features[101]' '*:clipboard'"), "{c}");
    }

    #[test]
    fn tmux_command_falls_back_to_login_shell() {
        let c = tmux_command("ishell-a-1");
        assert!(c.contains("command -v tmux"), "{c}");
        assert!(c.contains("[iShell]") && c.contains("tmux"), "{c}");
        assert!(c.trim_end().ends_with(r#"exec "${SHELL:-/bin/sh}" -l"#), "{c}");
    }
}

#[cfg(test)]
mod disconnect_reason_tests {
    use super::describe_disconnect;
    use russh::client::{DisconnectReason, RemoteDisconnectInfo};
    use std::io::{Error as IoError, ErrorKind};

    // 测试不切语言：进程默认中文（i18n::CUR 初值 0），全库测试都不改它。

    #[test]
    fn describe_keepalive_timeout() {
        let s = describe_disconnect(&DisconnectReason::Error(russh::Error::KeepaliveTimeout));
        assert!(s.contains("心跳超时"), "{s}");
        assert!(s.contains("120"), "{s}");
    }

    #[test]
    fn describe_io_reset() {
        let e = russh::Error::IO(IoError::from(ErrorKind::ConnectionReset));
        let s = describe_disconnect(&DisconnectReason::Error(e));
        assert!(s.contains("重置"), "{s}");
    }

    #[test]
    fn describe_io_eof() {
        let e = russh::Error::IO(IoError::from(ErrorKind::UnexpectedEof));
        let s = describe_disconnect(&DisconnectReason::Error(e));
        assert!(s.contains("关闭"), "{s}");
    }

    #[test]
    fn describe_unknown_keeps_text() {
        let e = russh::Error::WrongChannel;
        let text = e.to_string();
        let s = describe_disconnect(&DisconnectReason::Error(e));
        assert!(s.contains(&text), "{s}");
    }

    #[test]
    fn describe_server_disconnect_has_code_and_message() {
        let info = RemoteDisconnectInfo {
            reason_code: russh::Disconnect::ByApplication,
            message: "bye".into(),
            lang_tag: String::new(),
        };
        let s = describe_disconnect(&DisconnectReason::ReceivedDisconnect(info));
        assert!(s.contains("服务器主动断开"), "{s}");
        assert!(s.contains("ByApplication") && s.contains("bye"), "{s}");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        password_looks_undecrypted, should_autofill_kbd_password, should_try_kbd_after_password,
        UNDECRYPTED_SECRET_PREFIX,
    };
    use russh::{MethodKind, MethodSet};

    fn methods(kinds: &[MethodKind]) -> MethodSet {
        MethodSet::from(kinds)
    }

    #[test]
    fn undecrypted_ciphertext_is_not_sent_as_a_password() {
        assert!(password_looks_undecrypted(&format!(
            "{UNDECRYPTED_SECRET_PREFIX}abc"
        )));
        assert!(!password_looks_undecrypted("hunter2"));
        assert!(!password_looks_undecrypted(""));
    }

    #[test]
    fn kbd_not_tried_when_password_still_offered() {
        let remaining = methods(&[MethodKind::Password, MethodKind::KeyboardInteractive]);
        assert!(
            !should_try_kbd_after_password(&remaining, false),
            "密码错了 remaining 里通常还有 password，再打 kbd-int 会把同一密码计两次失败"
        );
        assert!(
            should_try_kbd_after_password(&remaining, true),
            "partial_success 表示这一步被接受，可以接着做 kbd-int"
        );
    }

    #[test]
    fn kbd_tried_when_only_keyboard_interactive_remains() {
        let remaining = methods(&[MethodKind::KeyboardInteractive]);
        assert!(should_try_kbd_after_password(&remaining, false));
        assert!(should_try_kbd_after_password(&remaining, true));
    }

    #[test]
    fn kbd_not_tried_when_keyboard_interactive_absent() {
        let remaining = methods(&[MethodKind::Password]);
        assert!(!should_try_kbd_after_password(&remaining, false));
        assert!(!should_try_kbd_after_password(&remaining, true));
        let none = MethodSet::empty();
        assert!(!should_try_kbd_after_password(&none, false));
    }

    #[test]
    fn autofill_only_first_single_non_echo_prompt() {
        assert!(should_autofill_kbd_password(false, &[false]));
        assert!(
            !should_autofill_kbd_password(true, &[false]),
            "第二轮 OTP 不能再填登录密码"
        );
        assert!(!should_autofill_kbd_password(false, &[false, false]));
        assert!(!should_autofill_kbd_password(false, &[true]));
        assert!(!should_autofill_kbd_password(false, &[]));
        assert!(!should_autofill_kbd_password(false, &[false, true]));
    }

    #[test]
    fn parse_x11_display_variants() {
        assert_eq!(super::parse_x11_display(":0"), Some((0, 0)));
        assert_eq!(super::parse_x11_display(":0.1"), Some((0, 1)));
        assert_eq!(super::parse_x11_display("localhost:10.0"), Some((10, 0)));
        assert_eq!(super::parse_x11_display("unix:1"), Some((1, 0)));
        assert_eq!(super::parse_x11_display("nodisplay"), None);
    }

    #[test]
    fn remote_fwd_same_port_does_not_alias() {
        let table = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::from([
            (("0.0.0.0".into(), 9000u32), ("127.0.0.1".into(), 1111u16)),
            (("10.0.0.8".into(), 9000u32), ("127.0.0.1".into(), 2222u16)),
        ])));
        assert_eq!(
            super::lookup_remote_fwd(&table, "10.0.0.8", 9000),
            Some(("127.0.0.1".into(), 2222))
        );
        assert_eq!(super::lookup_remote_fwd(&table, "127.0.0.1", 9000), None);
        let one = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::from([(
            ("0.0.0.0".into(), 9000u32),
            ("127.0.0.1".into(), 1111u16),
        )])));
        assert_eq!(
            super::lookup_remote_fwd(&one, "127.0.0.1", 9000),
            Some(("127.0.0.1".into(), 1111))
        );
    }

    #[test]
    fn x11_prefix_swaps_fake_cookie_only() {
        let fake = [1u8; 16];
        let real = [2u8; 16];
        let name = b"MIT-MAGIC-COOKIE-1";
        let mut buf = vec![b'B', 0, 0, 11, 0, 0, 0, name.len() as u8, 0, 16, 0, 0];
        buf.extend_from_slice(name);
        buf.extend_from_slice(&[0, 0]);
        buf.extend_from_slice(&fake);
        let out = super::rewrite_x11_client_prefix(&buf, &fake, &real).unwrap();
        assert!(out.windows(16).any(|w| w == real));
        assert!(!out.windows(16).any(|w| w == fake));
        assert!(super::rewrite_x11_client_prefix(&buf, &[9u8; 16], &real).is_err());
    }

    #[tokio::test]
    async fn kbd_wait_keeps_non_auth_commands() {
        use crate::proto::UiCommand;
        use tokio::sync::mpsc::unbounded_channel;
        let (tx, mut rx) = unbounded_channel();
        tx.send(UiCommand::Resize {
            cols: 100,
            rows: 40,
        })
        .unwrap();
        tx.send(UiCommand::TerminalInput(b"ls".to_vec())).unwrap();
        tx.send(UiCommand::KbdResponse(vec!["otp".into()])).unwrap();
        let mut prelude = std::collections::VecDeque::new();
        let answers = super::wait_kbd_answers(&mut rx, &mut prelude)
            .await
            .expect("回答");
        assert_eq!(answers, vec!["otp".to_string()]);
        assert!(matches!(
            prelude.pop_front(),
            Some(UiCommand::Resize {
                cols: 100,
                rows: 40
            })
        ));
        assert!(matches!(
            prelude.pop_front(),
            Some(UiCommand::TerminalInput(_))
        ));

        let (tx, mut rx) = unbounded_channel();
        tx.send(UiCommand::Disconnect).unwrap();
        let err = super::wait_kbd_answers(&mut rx, &mut prelude)
            .await
            .unwrap_err();
        assert!(matches!(err, super::KbdWaitEnd::Cancelled));
        let cancel = super::kbd_aborted(super::KbdWaitEnd::Cancelled).to_string();
        let closed_msg = super::kbd_aborted(super::KbdWaitEnd::Closed).to_string();
        assert_ne!(cancel, closed_msg);
        assert!(
            !cancel.contains("密钥") && !cancel.to_ascii_lowercase().contains("credential"),
            "取消不该说成凭据错误：{cancel}"
        );

        let (tx, mut rx) = unbounded_channel();
        drop(tx);
        let err = super::wait_kbd_answers(&mut rx, &mut prelude)
            .await
            .unwrap_err();
        assert!(matches!(err, super::KbdWaitEnd::Closed));
    }

    #[test]
    fn x11_prefix_little_endian_and_rejects_a_short_header() {
        let fake = [3u8; 16];
        let real = [4u8; 16];
        let name = b"MIT-MAGIC-COOKIE-1";
        let mut buf = vec![b'l', 0, 0, 11, 0, 0, name.len() as u8, 0, 16, 0, 0, 0];
        buf.extend_from_slice(name);
        buf.extend_from_slice(&[0, 0]);
        buf.extend_from_slice(&fake);
        let out = super::rewrite_x11_client_prefix(&buf, &fake, &real).unwrap();
        assert!(out.windows(16).any(|w| w == real));
        assert!(super::rewrite_x11_client_prefix(&buf[..8], &fake, &real).is_err());
        buf[12] = b'X';
        assert!(super::rewrite_x11_client_prefix(&buf, &fake, &real).is_err());
    }
}

/// 占用分析走的远端流式 exec 的 live 测试：连一台真实 sshd。
///
/// ```text
/// ISHELL_TEST_SSH_HOST=127.0.0.1 ISHELL_TEST_SSH_USER=$USER ISHELL_TEST_SSH_KEY=~/.ssh/id_ed25519 \
///   cargo test --locked live_usage -- --ignored --test-threads=1
/// ```
#[cfg(test)]
mod live_usage_tests {
    use super::*;
    use crate::proto::{AuthMethod, ConnectConfig, Transport};

    fn cfg_or_skip() -> Option<ConnectConfig> {
        let host = std::env::var("ISHELL_TEST_SSH_HOST").ok()?;
        let user = std::env::var("ISHELL_TEST_SSH_USER").ok()?;
        let key = std::env::var("ISHELL_TEST_SSH_KEY").ok()?;
        let port = std::env::var("ISHELL_TEST_SSH_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(22);
        Some(ConnectConfig {
            host,
            port,
            username: user,
            auth: AuthMethod::KeyFile {
                path: key,
                passphrase: None,
            },
            label: "live-usage-test".into(),
            jump: None,
            forward_agent: false,
            forward_x11: false,
            transport: Transport::default(),
            persistent_session: false,
            tmux_session: None,
            reverse_tunnel: None,
        })
    }

    async fn connect_live(cfg: &ConnectConfig) -> Handle<ClientHandler> {
        let (evt_tx, _evt_rx) = std::sync::mpsc::sync_channel(64);
        let (sysinfo_tx, _sysinfo_rx) = tokio::sync::watch::channel(None);
        let sink = crate::ssh::UiSink::new(
            evt_tx,
            egui::Context::default(),
            std::sync::Arc::new(sysinfo_tx),
        );
        let (hostkey_tx, hostkey_rx) = tokio::sync::mpsc::unbounded_channel();
        for _ in 0..4 {
            let _ = hostkey_tx.send(true);
        }
        let (_cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        connect(cfg, &sink, hostkey_rx, &mut cmd_rx, 0)
            .await
            .expect("连上测试服务器")
            .0
    }

    /// 远端命令静默不出一行时，取消也要在一两秒内生效。
    /// 旧写法只在「来了一条消息」时才看取消旗标，`du` 卡在慢盘上就要等到它下一次吐字。
    #[tokio::test]
    #[ignore = "需要真实 sshd，见模块文档"]
    async fn live_usage_cancel_returns_while_remote_is_silent() {
        let Some(cfg) = cfg_or_skip() else { return };
        let handle = connect_live(&cfg).await;
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let started = std::time::Instant::now();
        let end = exec_stream(&handle, "sleep 30", 1 << 20, Some(&cancel), None, |_| {})
            .await
            .expect("exec");
        let took = started.elapsed();
        assert!(end.cancelled, "应当被取消");
        assert!(took < Duration::from_secs(3), "取消花了 {took:?}，远端一行没吐时不该等它");
    }

    /// 整条远端分析：造一棵带「读不了的子目录」的树，用产品自己的命令 + 流式解析跑一遍，
    /// 要拿到完整的大小、真实的修改时间，并数出无权限目录数。
    #[tokio::test]
    #[ignore = "需要真实 sshd，见模块文档"]
    async fn live_usage_level_over_ssh_with_times_and_denied() {
        let Some(cfg) = cfg_or_skip() else { return };
        let handle = connect_live(&cfg).await;
        let root = format!("/tmp/ishell-usage-live-{}", std::process::id());
        let setup = format!(
            "rm -rf {root} && mkdir -p {root}/locked/inner {root}/open && \
             head -c 3000 /dev/zero > {root}/open/a.bin && head -c 2000 /dev/zero > {root}/z.bin && \
             head -c 9000 /dev/zero > {root}/locked/inner/x.bin && \
             touch -d '2020-09-13 12:26:40 UTC' {root}/z.bin && chmod 000 {root}/locked"
        );
        let (code, err) = exec_status(&handle, &setup).await.expect("造测试树");
        assert_eq!(code, 0, "{err}");

        let mut parser = crate::usage::LevelParser::new(&root);
        let end = exec_stream(
            &handle,
            &crate::usage::remote_level_cmd(&root),
            crate::usage::LEVEL_STREAM_CAP,
            None,
            Some("du: "),
            |line| parser.feed(line),
        )
        .await
        .expect("exec");
        let _ = exec_status(
            &handle,
            &format!("chmod 755 {root}/locked; rm -rf {root}"),
        )
        .await;
        let rep = parser.finish(end.err_lines, end.capped).expect("解析");
        assert!(!rep.partial && !end.capped);
        assert!(rep.denied >= 1, "应当数到无权限目录：{rep:?}");
        let z = rep.rows.iter().find(|r| r.name == "z.bin").expect("z.bin");
        assert_eq!((z.size, z.mtime), (2000, 1_600_000_000), "{rep:?}");
        let open = rep.rows.iter().find(|r| r.name == "open").expect("open");
        assert!(open.is_dir && open.size >= 3000 && open.mtime > 1_600_000_000, "{rep:?}");
        assert!(rep.rows.iter().any(|r| r.name == "locked" && r.is_dir), "{rep:?}");
    }
}
