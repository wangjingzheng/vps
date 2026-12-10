//! 本机终端 worker：在运行 iShell 的这台机器上直接起一个 PTY + 交互式 shell，**不走 SSH**。
//!
//! 与 SSH worker（`src/ssh/mod.rs`）共用同一套 `UiCommand`/`WorkerEvent` 协议——终端只需要
//! `TerminalInput`/`Resize`（进）与 `TerminalData`（出）这几条纯字节消息，于是 `src/terminal/`、
//! `Session` 结构、字节级协议、重连逻辑全部原样复用，SSH 专有代码一行不碰。
//!
//! portable-pty 的读/写是**阻塞** I/O，所以：一条 std 线程阻塞读 PTY，把字节经 tokio 通道喂给
//! 下面的异步 select 循环；另一条 std 线程阻塞写 PTY，从 std 通道收键盘输入。master 句柄留在
//! 异步循环里做 resize，child 留着退出时 kill。
//!
//! 终端见本模块；本地文件浏览/读写/增删改（Phase 2）在 `files` 子模块，产出与 SFTP 侧相同的
//! `WorkerEvent`。传输（Phase 3）尚未支持，相关命令暂被忽略。

mod files;
mod mcp_session;
mod sys;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize, SlavePty};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::proto::{ConnectConfig, UiCommand, WorkerEvent};
use crate::pty_size::{DEFAULT_PTY_COLS, DEFAULT_PTY_ROWS};
use crate::ssh::UiSink;

/// worker 入口：起本地 PTY shell，桥接 UI 通道，直到 shell 退出或用户断开。
pub async fn run(
    _cfg: ConnectConfig,
    mut cmd_rx: UnboundedReceiver<UiCommand>,
    sink: UiSink,
    session_uid: u64,
) {
    sink.send(WorkerEvent::Status(
        crate::i18n::tr("正在启动本机终端 …", "Starting local terminal …").into(),
    ));

    let (pty_cols, pty_rows, mut cmd_prelude) =
        crate::pty_size::resolve_initial_pty_size(&mut cmd_rx, std::collections::VecDeque::new())
            .await;

    if cmd_prelude.iter().any(|c| matches!(c, UiCommand::Disconnect)) {
        sink.send(WorkerEvent::Disconnected(
            crate::i18n::tr("已断开", "Disconnected").into(),
        ));
        return;
    }

    let (master, mut child, out_rx, in_tx) = match spawn_pty(pty_cols, pty_rows) {
        Ok(v) => v,
        Err(e) => {
            sink.send(WorkerEvent::Disconnected(match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!("本机终端启动失败：{e}"),
                crate::i18n::Lang::En => format!("Local terminal failed: {e}"),
            }));
            return;
        }
    };
    let mut out_rx = out_rx;

    // 本机系统监控：Linux 直接采本地 /proc（与 SSH 会话同一套 PROBE_CMD + 解析器，侧栏一致）；
    // 非 Linux 无 /proc → 关闭监控（session_events 对本机会话不会弹「远端非 Linux」的误导提示）。
    let sysinfo_task: Option<tokio::task::JoinHandle<()>> = {
        #[cfg(target_os = "linux")]
        {
            Some(tokio::spawn(sys::run_sampler(sink.clone())))
        }
        #[cfg(not(target_os = "linux"))]
        {
            sink.send(WorkerEvent::MonitorSupport(false));
            None
        }
    };
    sink.send(WorkerEvent::Connected);

    // MCP 登记：给这个 shell 写会话文件，在它里面启动的 AI 的代理沿进程祖先找到它、连上本进程。
    // 持有到本函数返回（shell 退出 / 会话关闭）时由 drop 删掉。失败要让用户看见（⚠ 会弹 toast）。
    // 启动即开的本机终端可能比监听先就绪；绑定失败是故障，要让用户看见（没开/要重启则静默）。
    if !crate::store::await_mcp_listening().await && crate::store::mcp_bind_failed() {
        sink.send(WorkerEvent::Status(crate::i18n::mcp_register_failed(
            crate::i18n::tr(
                "本机 MCP socket 绑定失败",
                "the local MCP socket failed to bind",
            ),
        )));
    }
    // shell 活着就占着这条登记：worker 退出（含 panic 之外的提前 return）时 drop 撤掉，
    // 且只撤自己这一代，重连后的新 shell 不会被旧 drop 清掉。
    let _shell_bind = match child.process_id() {
        Some(pid) => match mcp_session::register(pid) {
            Ok(Some(f)) => {
                let gen = crate::mcp_parent::bind_local(pid, session_uid);
                sink.send(WorkerEvent::McpBound(true));
                Some((f, ShellBind { pid, gen }))
            }
            Ok(None) => None,
            Err(e) => {
                log::warn!("本机会话 MCP 登记失败：{e}");
                sink.send(WorkerEvent::McpBound(false));
                sink.send(WorkerEvent::Status(crate::i18n::mcp_register_failed(&e)));
                None
            }
        },
        None => None,
    };

    // 后台作业继承 slave fd 时 master 读端永远等不到 EOF——不能只靠 out_rx 关闭判定退出。
    // 轮询 child.try_wait：shell 已死就收尾（先排空残留输出，再发 ShellExited）。
    let mut child_poll = tokio::time::interval(std::time::Duration::from_millis(200));
    child_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // 分层统计和列名字分开停：进子目录只列名字，不能把还在算的父目录统计掐掉，
    // 否则子目录大小来不及记下来。
    let mut usage_level: Option<(tokio::task::JoinHandle<()>, Arc<AtomicBool>)> = None;
    let mut usage_list: Option<(tokio::task::JoinHandle<()>, Arc<AtomicBool>)> = None;
    // 变更类本机文件操作脱离 `read_tasks` 独立 `tokio::spawn`（终端退出时不强杀在途写/复制，
    // 单个任务即使意外 panic 也不会带死后续变更）；同一路径的 `WriteFile` 用 per-path oneshot
    // 尾端链保持严格 FIFO，避免大目录复制把单文件编辑器保存堵进 30 秒超时。
    let mut write_tails: std::collections::HashMap<String, tokio::sync::oneshot::Receiver<()>> =
        std::collections::HashMap::new();
    let mut read_tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            biased;
            // 优先响应 UI 指令（Ctrl+C / Resize / Disconnect），避免 PTY 高吞吐刷屏饿死控制通路。
            cmd = async {
                if let Some(c) = cmd_prelude.pop_front() {
                    Some(c)
                } else {
                    cmd_rx.recv().await
                }
            } => match cmd {
                Some(UiCommand::TerminalInput(bytes)) => {
                    // 写线程退出（PTY 关闭）时通道发送会失败——忽略即可，随后的 EOF 会收尾。
                    let _ = in_tx.send(bytes);
                }
                Some(UiCommand::Resize { cols, rows }) => {
                    let _ = master.resize(PtySize {
                        rows: rows.max(1),
                        cols: cols.max(1),
                        pixel_width: 0,
                        pixel_height: 0,
                    });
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
                    let s = sink.clone();
                    let run_flag = cancel.clone();
                    let watch = cancel.clone();
                    let task = tokio::spawn(async move {
                        let joined = tokio::task::spawn_blocking(move || {
                            crate::usage::run_local(kind, &run_flag, &progress)
                        })
                        .await;
                        // 已取消的本地扫描不得把半截结果发回 UI 污染缓存。
                        match joined {
                            Ok(Ok(body)) if !watch.load(Ordering::Relaxed) => {
                                s.send(WorkerEvent::UsageReady { id, result: Ok(body) });
                            }
                            Ok(Ok(_)) => {}
                            Ok(Err(e)) if e.is_empty() || watch.load(Ordering::Relaxed) => {}
                            Ok(result) => s.send(WorkerEvent::UsageReady { id, result }),
                            Err(_) => {}
                        }
                    });
                    if is_level {
                        usage_level = Some((task, cancel));
                    } else if is_list {
                        usage_list = Some((task, cancel));
                    }
                }
                Some(UiCommand::Disconnect) | None => {
                    // 主动断开 / UI 侧通道关闭：放到阻塞线程池里杀掉并回收 shell 子进程，不阻塞 tokio worker。
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = child.kill();
                        let _ = child.wait();
                    })
                    .await;
                    sink.send(WorkerEvent::Disconnected(
                        crate::i18n::tr("已断开", "Disconnected").into(),
                    ));
                    break;
                }
                // 文件浏览/读写/增删改：变更类脱离 `read_tasks` 并对同路径 `WriteFile` 按到达顺序排队
                // （互不阻塞大复制、单任务 panic 不波及后续、终端退出时不强杀在途写）；只读类并行执行并随终端退出中止。
                Some(other) => {
                    while read_tasks.try_join_next().is_some() {}
                    dispatch_local_file_cmd(other, &sink, &mut write_tails, &mut read_tasks);
                }
            },
            // PTY 输出 → 终端。通道关闭（None）= 读线程收到 EOF = shell 已退出。
            chunk = out_rx.recv() => match chunk {
                Some(bytes) => sink.send(WorkerEvent::TerminalData(bytes)),
                None => {
                    // 读线程 EOF：把阻塞 wait 挪到 blocking 线程，并在循环内持续监听 Disconnect，
                    // 防止其它杂项命令（Resize/ListDir 等）先到达后丧失响应 Disconnect 的能力；
                    // 期间到达的文件变更命令（如保存编辑器）仍照常派发，不静默吞掉。
                    let mut killer = child.clone_killer();
                    let mut wait_task = tokio::task::spawn_blocking(move || {
                        child.wait().map(|s| s.exit_code() as i32).unwrap_or(-1)
                    });
                    let code = loop {
                        tokio::select! {
                            res = &mut wait_task => break res.unwrap_or(-1),
                            cmd = cmd_rx.recv() => match cmd {
                                Some(UiCommand::Disconnect) | None => {
                                    let _ = killer.kill();
                                    break wait_task.await.unwrap_or(-1);
                                }
                                Some(
                                    other @ (UiCommand::WriteFile { .. }
                                    | UiCommand::Mkdir(_)
                                    | UiCommand::CreateFile(_)
                                    | UiCommand::Chmod { .. }
                                    | UiCommand::Rename { .. }
                                    | UiCommand::DeleteMany { .. }
                                    | UiCommand::CopyMove { .. }),
                                ) => {
                                    dispatch_local_file_cmd(
                                        other,
                                        &sink,
                                        &mut write_tails,
                                        &mut read_tasks,
                                    );
                                }
                                Some(_) => {}
                            }
                        }
                    };
                    sink.send(WorkerEvent::ShellExited(code));
                    sink.send(WorkerEvent::Disconnected(
                        crate::i18n::tr("本机终端已退出", "Local terminal exited").into(),
                    ));
                    break;
                }
            },
            _ = child_poll.tick() => {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        // 排空读线程已送出、尚未被 select 取走的残留输出
                        while let Ok(bytes) = out_rx.try_recv() {
                            sink.send(WorkerEvent::TerminalData(bytes));
                        }
                        let code = status.exit_code() as i32;
                        sink.send(WorkerEvent::ShellExited(code));
                        sink.send(WorkerEvent::Disconnected(
                            crate::i18n::tr("本机终端已退出", "Local terminal exited").into(),
                        ));
                        break;
                    }
                    Ok(None) | Err(_) => {}
                }
            },
        }
    }
    // 循环退出：停掉只读文件任务与系统信息采样任务；变更类任务已独立 spawn，让在途写/改/复制
    // 自然收尾不留损坏文件；master/in_tx 在此 drop → PTY 关闭、写线程结束。
    read_tasks.abort_all();
    for mut slot in [usage_level.take(), usage_list.take()] {
        if let Some((task, flag)) = slot.take() {
            flag.store(true, Ordering::Relaxed);
            task.abort();
        }
    }
    if let Some(t) = sysinfo_task {
        t.abort();
    }
}

/// 派发本机会话的文件命令：变更类脱离 `read_tasks` 独立运行，其中同路径 `WriteFile`
/// 经 `enqueue_write_tail` 串行排队，防止并发写互踩且不被大目录复制阻塞；只读类进 `read_tasks`。
fn dispatch_local_file_cmd(
    cmd: UiCommand,
    sink: &UiSink,
    write_tails: &mut std::collections::HashMap<String, tokio::sync::oneshot::Receiver<()>>,
    read_tasks: &mut tokio::task::JoinSet<()>,
) {
    let is_mutation = matches!(
        cmd,
        UiCommand::WriteFile { .. }
            | UiCommand::Mkdir(_)
            | UiCommand::CreateFile(_)
            | UiCommand::Chmod { .. }
            | UiCommand::Rename { .. }
            | UiCommand::DeleteMany { .. }
            | UiCommand::CopyMove { .. }
    );
    let s = sink.clone();
    if is_mutation {
        let (prev_done, next_tx) = if let UiCommand::WriteFile { path, .. } = &cmd {
            let (prev, tx) = crate::ssh::enqueue_write_tail(write_tails, path);
            (prev, Some(tx))
        } else {
            (None, None)
        };
        tokio::spawn(async move {
            if let Some(prev) = prev_done {
                let _ = prev.await;
            }
            files::handle(cmd, &s).await;
            drop(next_tx);
        });
    } else {
        read_tasks.spawn(async move {
            files::handle(cmd, &s).await;
        });
    }
}

/// 本机 shell pid 与 GUI 会话的对应。drop 时按代号撤销，见 [`crate::mcp_parent::bind_local`]。
struct ShellBind {
    pid: u32,
    gen: u64,
}

impl Drop for ShellBind {
    fn drop(&mut self) {
        crate::mcp_parent::unbind_local(self.pid, self.gen);
    }
}

/// 起一个本地 PTY + shell 子进程，返回 (master 句柄, child 句柄, PTY 输出接收端, PTY 输入发送端)。
///
/// 读/写各用一条 std 阻塞线程桥接到异步侧：
/// - 读线程：阻塞 `read` PTY，字节经 `out_tx` 送出；EOF/错误即退出（`out_tx` 随之 drop，
///   下游 `recv()` 收到 `None`，据此判定 shell 已退出）。
/// - 写线程：从 `in_rx` 收键盘字节，阻塞 `write_all`+`flush` 到 PTY；PTY 关闭即退出。
#[allow(clippy::type_complexity)]
fn spawn_pty(
    cols: u16,
    rows: u16,
) -> anyhow::Result<(
    Box<dyn MasterPty + Send>,
    Box<dyn Child + Send + Sync>,
    tokio::sync::mpsc::Receiver<Vec<u8>>,
    std::sync::mpsc::Sender<Vec<u8>>,
)> {
    use std::io::{Read, Write};

    let cols = if cols == 0 { DEFAULT_PTY_COLS } else { cols };
    let rows = if rows == 0 { DEFAULT_PTY_ROWS } else { rows };
    let pty_system = native_pty_system();
    let pair = pty_system.openpty(PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    })?;

    // 组装 shell 命令：继承本进程环境（保证 PATH/HOME 等齐全），但剥离父终端/复用器私有变量
    // （避免在本机终端里误报自己在 tmux/kitty/wezterm/iterm 内），再显式声明终端能力。
    const STRIP_ENVS: &[&str] = &[
        "TMUX",
        "TMUX_PANE",
        "KITTY_WINDOW_ID",
        "KITTY_PID",
        "WEZTERM_PANE",
        "GHOSTTY_RESOURCES_DIR",
        "ITERM_SESSION_ID",
        "VTE_VERSION",
        "TERM_PROGRAM",
        "TERM_PROGRAM_VERSION",
    ];
    let mut cmd = CommandBuilder::new(default_shell());
    // portable_pty::CommandBuilder::new 会预填整个继承环境，必须先 env_clear 再按白名单重建，
    // 否则仅跳过 cmd.env 不会把 TMUX/KITTY_WINDOW_ID 等父终端变量剥离掉。
    cmd.env_clear();
    for (k, v) in std::env::vars() {
        if !STRIP_ENVS.iter().any(|&s| s.eq_ignore_ascii_case(&k)) {
            cmd.env(k, v);
        }
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    cmd.env("TERM_PROGRAM", "iShell");
    cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
    if let Some(home) = home_dir() {
        cmd.cwd(home);
    }

    let child = SlavePty::spawn_command(&*pair.slave, cmd)?;
    // slave 端 fd 留着的话，shell 退出后 master 的读端永远等不到 EOF——spawn 完立即释放。
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader()?;
    let mut writer = pair.master.take_writer()?;
    let master = pair.master;

    // 有界通道 + blocking_send：把背压真正传回内核 PTY，防止 `yes` 等刷屏命令无限涨内存 OOM。
    let (out_tx, out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(128);
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break, // EOF 或读错误：shell 已退出
                Ok(n) => {
                    if out_tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break; // 下游已关闭
                    }
                }
            }
        }
        // out_tx 在此 drop → 下游 recv() 收到 None
    });

    let (in_tx, in_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        while let Ok(bytes) = in_rx.recv() {
            if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                break; // PTY 已关闭
            }
        }
    });

    Ok((master, child, out_rx, in_tx))
}

/// 本机默认交互式 shell：unix 取 `$SHELL`（须是可执行文件），否则依次试
/// bash → zsh → sh；Windows 取 `%COMSPEC%`（回退 `powershell.exe`）。
fn default_shell() -> String {
    #[cfg(unix)]
    {
        resolve_unix_shell()
    }
    #[cfg(windows)]
    {
        std::env::var("COMSPEC").unwrap_or_else(|_| "powershell.exe".into())
    }
}

/// `$SHELL` 若指向存在的可执行文件就用它，否则沿 bash/zsh/sh 回退。
#[cfg(unix)]
fn resolve_unix_shell() -> String {
    let candidates: Vec<String> = {
        let mut v = Vec::new();
        if let Ok(s) = std::env::var("SHELL") {
            if !s.is_empty() {
                v.push(s);
            }
        }
        for p in [
            "/bin/bash",
            "/bin/zsh",
            "/bin/sh",
            "/usr/bin/bash",
            "/usr/bin/zsh",
            "/usr/bin/sh",
        ] {
            v.push(p.into());
        }
        v
    };
    for c in &candidates {
        if path_is_executable(c) {
            return c.clone();
        }
    }
    // 最后兜底：即使路径当前不可见（chroot/奇怪环境）也交给 spawn 报错。
    candidates
        .into_iter()
        .next()
        .unwrap_or_else(|| "/bin/sh".into())
}

#[cfg(unix)]
fn path_is_executable(path: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let p = std::path::Path::new(path);
    p.metadata()
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(test)]
#[cfg(unix)]
mod shell_fallback_tests {
    use super::resolve_unix_shell;

    #[test]
    fn resolves_to_an_existing_executable() {
        let sh = resolve_unix_shell();
        assert!(super::path_is_executable(&sh), "应落到可执行的 shell：{sh}");
    }

    #[test]
    fn non_executable_file_is_not_a_shell() {
        let dir = std::env::temp_dir().join(format!("ishell-shell-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("not-a-shell");
        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        let mut perm = std::fs::metadata(&path).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perm.set_mode(0o644);
        std::fs::set_permissions(&path, perm).unwrap();
        assert!(
            !super::path_is_executable(path.to_str().unwrap()),
            "没有可执行位的普通文件不能当 shell"
        );
        assert!(!super::path_is_executable(
            dir.join("missing").to_str().unwrap()
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// 本机家目录：unix `$HOME`，Windows `%USERPROFILE%`。取不到则 None（PTY 用继承的 cwd）。
pub(super) fn home_dir() -> Option<String> {
    #[cfg(unix)]
    {
        std::env::var("HOME").ok()
    }
    #[cfg(windows)]
    {
        std::env::var("USERPROFILE").ok()
    }
}
