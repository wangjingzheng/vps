//! 跨主机直传（源机 rsync/scp）。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use russh::client::Handle;
use russh::ChannelMsg;

use crate::proto::{ConflictPolicy, WorkerEvent};

use super::super::auth::{exec_capture, exec_status, ClientHandler};
use super::super::sftp::{remote_parent, sftp_overwrite};
use super::super::{sh_quote, UiSink};
use super::rand_hex;
use super::util::join_quoted;

/// 单条 SSH 会话私有的临时私钥清理跟踪器：仅跟踪属于**当前会话**的临时私钥目录，
/// 避免一个会话的直传让其它无关会话在关闭时白等；归零时通过 `Notify` 立即唤醒 teardown。
#[derive(Clone, Default)]
pub(in crate::ssh) struct KeyCleanupTracker {
    inner: Arc<(AtomicUsize, tokio::sync::Notify)>,
}

impl KeyCleanupTracker {
    pub(in crate::ssh) fn new() -> Self {
        Self::default()
    }

    fn acquire(&self) -> CleanupCountGuard {
        self.inner.0.fetch_add(1, Ordering::Release);
        CleanupCountGuard {
            inner: self.inner.clone(),
        }
    }

    pub(in crate::ssh) async fn wait_zero(&self, max: std::time::Duration) {
        if self.inner.0.load(Ordering::Acquire) == 0 {
            return;
        }
        let deadline = tokio::time::Instant::now() + max;
        loop {
            let notified = self.inner.1.notified();
            if self.inner.0.load(Ordering::Acquire) == 0 {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return;
            }
        }
    }
}

fn key_cleanup_cmd(dir: &str) -> String {
    let d = sh_quote(dir);
    format!(
        "sh -c {}",
        sh_quote(&format!(
            "shred -uf {d}/key 2>/dev/null; rm -rf {d}"
        ))
    )
}

async fn run_key_cleanup(handle: &Handle<ClientHandler>, dir: &str) {
    let cmd = key_cleanup_cmd(dir);
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        if matches!(
            tokio::time::timeout(std::time::Duration::from_secs(3), exec_status(handle, &cmd)).await,
            Ok(Ok((0, _)))
        ) {
            return;
        }
    }
}

struct CleanupCountGuard {
    inner: Arc<(AtomicUsize, tokio::sync::Notify)>,
}

impl Drop for CleanupCountGuard {
    fn drop(&mut self) {
        if self.inner.0.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.inner.1.notify_waiters();
        }
    }
}

struct TmpKeyGuard {
    handle: Arc<Handle<ClientHandler>>,
    dir: String,
    /// 从临时私钥目录创建那一刻即持有计数槽位，直到 `cleanup().await` 或 `Drop` 派生的
    /// 后台 `shred/rm` 真正结束才释放——彻底关闭 teardown 与清理之间的竞态窗口。
    slot: Option<CleanupCountGuard>,
}

impl TmpKeyGuard {
    fn new(handle: Arc<Handle<ClientHandler>>, dir: String, tracker: &KeyCleanupTracker) -> Self {
        Self {
            handle,
            dir,
            slot: Some(tracker.acquire()),
        }
    }

    async fn cleanup(&mut self) {
        let Some(_slot) = self.slot.take() else {
            return;
        };
        run_key_cleanup(&self.handle, &self.dir).await;
    }
}

impl Drop for TmpKeyGuard {
    fn drop(&mut self) {
        let Some(slot) = self.slot.take() else {
            return;
        };
        let handle = self.handle.clone();
        let dir = self.dir.clone();
        tokio::spawn(async move {
            let _slot = slot;
            run_key_cleanup(&handle, &dir).await;
        });
    }
}

/// 跨主机「直传」：在源主机上用 rsync（无则 scp）把 srcs 直接推到目标主机，数据不经本地。
/// 目标认证仅支持「无口令密钥」：把 B 私钥临时投放到源主机 0700 私有目录，传完/取消即清（见 TmpKeyGuard）。
/// 任一步失败都回报失败，由上层弹「转中转」提醒。
pub(super) async fn direct_transfer(
    handle: Arc<Handle<ClientHandler>>,
    sftp: Arc<russh_sftp::client::SftpSession>,
    spec: crate::proto::DirectSpec,
    sink: &UiSink,
    cancel: Arc<AtomicBool>,
    key_tracker: KeyCleanupTracker,
) {
    let id = spec.id;
    // 先用 du 估算源端总字节，让进度条与文件大小都按真实字节显示
    let total = direct_total_bytes(&handle, &spec.srcs).await;
    sink.send(WorkerEvent::TransferStart {
        id,
        name: spec.label.clone(),
        total,
        dir: crate::proto::TransferDir::Upload,
        local: None,
    });
    let res = direct_transfer_inner(&handle, &sftp, &spec, sink, &cancel, &key_tracker).await;
    match res {
        Ok(()) => {
            // 收尾把进度拉满（du 估算与实传可能有微小出入）
            if total > 0 {
                sink.send(WorkerEvent::TransferProgress { id, done: total });
            }
            sink.send(WorkerEvent::TransferDone {
                id,
                ok: true,
                skipped: false,
                message: crate::i18n::tr("直传完成", "Direct transfer done").into(),
                refresh_dir: None,
            });
        }
        Err(e) => sink.send(WorkerEvent::TransferDone {
            id,
            ok: false,
            skipped: false,
            message: format!("{e}"),
            refresh_dir: None,
        }),
    }
}

/// 用 du 估算一组源路径的总字节（grand total 行）；失败返回 0（进度条退化为不确定）。
pub(super) async fn direct_total_bytes(handle: &Handle<ClientHandler>, srcs: &[String]) -> u64 {
    let q = join_quoted(srcs);
    // -s 汇总、-b 字节、-c 末尾输出 total 行；取 total 行的首列
    let out = exec_capture(handle, &format!("du -sbc -- {q}2>/dev/null | tail -1"))
        .await
        .unwrap_or_default();
    out.split_whitespace()
        .next()
        .and_then(|t| t.parse::<u64>().ok())
        .unwrap_or(0)
}

pub(super) async fn direct_transfer_inner(
    handle: &Arc<Handle<ClientHandler>>,
    sftp: &Arc<russh_sftp::client::SftpSession>,
    spec: &crate::proto::DirectSpec,
    sink: &UiSink,
    cancel: &Arc<AtomicBool>,
    key_tracker: &KeyCleanupTracker,
) -> anyhow::Result<()> {
    // 1) 读取本地 B 私钥（本进程可直接访问本地文件）
    let key_bytes = std::fs::read(&spec.key_path).map_err(|e| {
        anyhow::anyhow!(
            "{}",
            match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!("读取目标私钥失败：{e}"),
                crate::i18n::Lang::En => format!("Read target key failed: {e}"),
            }
        )
    })?;
    // 2) 先建 0700 私有目录（mkdir -m 700 在创建时即定权，杜绝「写入→改权」之间的可读窗口），
    //    密钥放其中。TmpKeyGuard 保证正常/失败/取消(future 被 drop) 各路径都清理该目录。
    let tmp_dir = format!("/tmp/.ishell_kd_{}_{}", spec.id, rand_hex(8));
    if !matches!(
        exec_status(handle, &format!("mkdir -m 700 {}", sh_quote(&tmp_dir))).await,
        Ok((0, _))
    ) {
        anyhow::bail!(
            "{}",
            match crate::i18n::current() {
                crate::i18n::Lang::Zh => "创建临时密钥目录失败".to_string(),
                crate::i18n::Lang::En => "Create temp key dir failed".to_string(),
            }
        );
    }
    let mut key_guard = TmpKeyGuard::new(handle.clone(), tmp_dir.clone(), key_tracker);
    let run_res: anyhow::Result<()> = async {
        let tmp_key = format!("{tmp_dir}/key");
        sftp_overwrite(sftp, &tmp_key, &key_bytes)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "{}",
                    match crate::i18n::current() {
                        crate::i18n::Lang::Zh => format!("投放临时密钥失败：{e}"),
                        crate::i18n::Lang::En => format!("Place temp key failed: {e}"),
                    }
                )
            })?;
        let _ = exec_status(handle, &format!("chmod 600 {}", sh_quote(&tmp_key))).await; // 纵深防御（目录已 700）

        // 3) 拼接源路径与目标（IPv6 字面量在 user@[host]:path 语法里必须加方括号）
        let srcs = join_quoted(&spec.srcs);
        let dest_host_fmt = if spec.dest_host.contains(':') && !spec.dest_host.starts_with('[') {
            format!("[{}]", spec.dest_host)
        } else {
            spec.dest_host.clone()
        };
        // 目标强制以 "/" 结尾，令 rsync/scp 把源放「入目录」而非改名
        let dest = sh_quote(&format!(
            "{}@{}:{}/",
            spec.dest_user, dest_host_fmt, spec.dest_dir
        ));
        // 主机密钥策略：本机已信任且导出了目标公钥行 → 投放临时 known_hosts + StrictHostKeyChecking=yes
        // （真正在源主机上校验本机已信任的指纹，而非查源主机自己的 known_hosts）；否则使用用户确认过的 accept-new。
        let mut kh_opt = String::new();
        let hk = if !spec.dest_known_hosts.is_empty() {
            let tmp_kh = format!("{tmp_dir}/known_hosts");
            let mut body = spec.dest_known_hosts.join("\n");
            body.push('\n');
            sftp_overwrite(sftp, &tmp_kh, body.as_bytes())
                .await
                .map_err(|e| anyhow::anyhow!("投放临时 known_hosts 失败：{e}"))?;
            let _ = exec_status(handle, &format!("chmod 600 {}", sh_quote(&tmp_kh))).await;
            kh_opt = format!(" -o UserKnownHostsFile={}", sh_quote(&tmp_kh));
            "yes"
        } else if spec.dest_host_known {
            // 极端兜底：标记为 known 但未能导出公钥行时仍保持严格校验
            "yes"
        } else {
            "accept-new"
        };
        let ssh_opt = format!(
            "ssh -p {} -i {}{} -o StrictHostKeyChecking={} -o BatchMode=yes -o ConnectTimeout=15",
            spec.dest_port,
            sh_quote(&tmp_key),
            kh_opt,
            hk
        );

        // 冲突策略 Rename 无法仅靠 rsync/scp 原子实现，直接报错由上层转中转（中转完整支持 Rename）。
        if matches!(spec.policy, ConflictPolicy::Rename) {
            anyhow::bail!(
                "{}",
                crate::i18n::tr(
                    "冲突策略为「重命名」时直传不支持，请改用中转",
                    "Direct transfer does not support Rename conflict policy; use relay instead"
                )
            );
        }

        // 4) 优先 rsync（-s/--protect-args 阻止远端 shell 二次解析目标路径中的空格与元字符）；
        // 缺失则回退 scp；scp 不支持 Skip 策略，且目标路径含 shell 元字符时直接拒绝。
        let has_rsync = matches!(
            exec_status(handle, "sh -c 'command -v rsync >/dev/null 2>&1'").await,
            Ok((0, _))
        );
        let cmd = if has_rsync {
            let extra = if matches!(spec.policy, ConflictPolicy::Skip) {
                " --ignore-existing"
            } else {
                ""
            };
            format!(
                "rsync -a -s{extra} --info=progress2 -e {} -- {}{}",
                sh_quote(&ssh_opt),
                srcs,
                dest
            )
        } else {
            if matches!(spec.policy, ConflictPolicy::Skip) {
                anyhow::bail!(
                    "{}",
                    crate::i18n::tr(
                        "源主机缺少 rsync，scp 无法保证「跳过已存在」策略，请改用中转",
                        "Source lacks rsync; scp cannot honor Skip policy, use relay instead"
                    )
                );
            }
            if spec
                .dest_dir
                .chars()
                .any(|c| !(c.is_alphanumeric() || "/._-+@~".contains(c)))
            {
                anyhow::bail!(
                    "{}",
                    crate::i18n::tr(
                        "源主机缺少 rsync 且目标路径含特殊字符，已中止 scp 直连以防命令注入",
                        "Source lacks rsync and destination path contains special characters; aborted direct scp"
                    )
                );
            }
            // scp 用大写 -P 指定端口；其余 ssh 选项同样适用
            format!(
                "scp -P {} -i {}{} -o StrictHostKeyChecking={} -o BatchMode=yes -o ConnectTimeout=15 -r -- {}{}",
                spec.dest_port, sh_quote(&tmp_key), kh_opt, hk, srcs, dest
            )
        };

        let sh_cmd = format!("sh -c {}", sh_quote(&cmd));
        let (code, err) = exec_direct_progress(handle, &sh_cmd, spec.id, sink, cancel, None).await?;
        if code != 0 {
            let reason = err.trim();
            anyhow::bail!(
                "{}",
                match crate::i18n::current() {
                    crate::i18n::Lang::Zh => format!(
                        "直传失败（码 {code}）：{}",
                        if reason.is_empty() {
                            "源主机无法连到目标主机"
                        } else {
                            reason
                        }
                    ),
                    crate::i18n::Lang::En => format!(
                        "Direct transfer failed (code {code}): {}",
                        if reason.is_empty() {
                            "source host cannot reach target"
                        } else {
                            reason
                        }
                    ),
                }
            );
        }
        Ok(())
    }
    .await;
    // 正常与错误退出均显式 await 清理临时私钥（Drop 仅作被取消 drop future 时的兜底）
    key_guard.cleanup().await;
    run_res
}

/// 执行直传命令并解析 rsync `--info=progress2` 的「已传字节」（首列），按字节上报进度。
/// 返回 (退出码, stderr)。被取消时（cancel 置位）提前结束读取，外层 select 也会 drop 整个 future。
/// `on_exec_started`：`channel_open_session`/`exec` 都成功之后（意味着已经真正连上目标
/// 主机并提交了命令）才调用一次——`copy_between_sessions` 用它来在这个时刻才发
/// `DirectRelayStarted`，解除 App 层"20s 内未建立连接就转中转"的短超时；`direct_transfer`
/// 这条既有调用路径不需要这个信号，传 `None`。
pub(super) async fn exec_direct_progress(
    handle: &Handle<ClientHandler>,
    cmd: &str,
    id: u64,
    sink: &UiSink,
    cancel: &Arc<AtomicBool>,
    on_exec_started: Option<fn(&UiSink, u64)>,
) -> anyhow::Result<(i32, String)> {
    let mut channel = handle.channel_open_session().await?;
    channel.exec(true, cmd).await?;
    if let Some(cb) = on_exec_started {
        cb(sink, id);
    }
    let mut code = -1i32;
    let mut err = Vec::new();
    let mut tail = String::new();
    let mut cancel_tick = tokio::time::interval(std::time::Duration::from_millis(250));
    cancel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let msg = tokio::select! {
            m = channel.wait() => match m {
                Some(m) => m,
                None => break,
            },
            _ = cancel_tick.tick() => {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                continue;
            }
        };
        match msg {
            ChannelMsg::Data { data } => {
                // rsync 进度写在 stdout，用 \r 原地刷新；累积当前行并提取首列「已传字节」
                tail.push_str(&String::from_utf8_lossy(&data));
                if let Some(done) = last_rsync_bytes(&tail) {
                    sink.send(WorkerEvent::TransferProgress { id, done });
                }
                // 仅保留最后一段（CR/LF 之后），防止缓冲无限增长；CR/LF 为 ASCII，切分点是字符边界
                if let Some(p) = tail.rfind(['\r', '\n']) {
                    tail = tail[p + 1..].to_string();
                }
            }
            ChannelMsg::ExtendedData { data, ext: 1 } => {
                // 上限 256 KiB，防止大量权限报错把内存灌满
                const ERR_CAP: usize = 256 * 1024;
                if err.len() < ERR_CAP {
                    let take = (ERR_CAP - err.len()).min(data.len());
                    err.extend_from_slice(&data[..take]);
                }
            }
            ChannelMsg::ExitStatus { exit_status } => code = exit_status as i32,
            _ => {}
        }
    }
    Ok((code, String::from_utf8_lossy(&err).into_owned()))
}

/// 从 rsync `--info=progress2` 输出里提取「最新一行」的首列已传字节数。
/// 进度行形如 `  1,234,567  45%  10.50MB/s  0:00:05`，用 \r 原地刷新；
/// 取 CR/LF 后最后一段非空行的首 token，去掉千分位逗号后解析为字节。
pub(super) fn last_rsync_bytes(s: &str) -> Option<u64> {
    let line = s.rsplit(['\r', '\n']).find(|seg| !seg.trim().is_empty())?;
    let tok = line.split_whitespace().next()?;
    let digits: String = tok.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u64>().ok()
}

/// 跨会话拷贝-直连优先模式（目标会话侧）：临时把一次性公钥追加进这台主机的
/// authorized_keys，建立"源主机可以免密连过来"的单向信任。带 `restrict`（OpenSSH 7.2+
/// 组合开关：禁端口/agent/X11 转发 + 禁 PTY/login shell）收紧这把临时密钥的能力——
/// 即便撤销失败遗留，能做的事也严格限定在文件传输，不会变成一把可以任意登录的钥匙。
pub(crate) async fn trust_temp_key(
    handle: &Handle<ClientHandler>,
    pub_key_line: &str,
) -> anyhow::Result<()> {
    let home_out = exec_capture(handle, "printf '%s\\n' \"$HOME\"").await?;
    let home = home_out
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if home.is_empty() {
        anyhow::bail!("探测不到远端 HOME");
    }
    let ssh_dir = format!("{home}/.ssh");
    let auth_keys = format!("{ssh_dir}/authorized_keys");
    let lock = format!("{ssh_dir}/.ishell-relay.lock");
    // 先建 ~/.ssh（flock 的锁文件要落在这里），再在文件锁保护下追加公钥——与并发的
    // untrust_temp_key 互斥。多个直连拷贝并发写同一台目标主机时，untrust 的 grep→mv
    // 读改写若和另一次 trust 的追加/另一次 untrust 交错，会丢标记（残留）或互相覆盖；
    // 用同一把 flock 串行化两者即可根治。flock 缺失（极少见）时 `|| true` 退化为无锁执行
    //——单次操作本身仍正确（追加是原子的），只是失去跨并发操作的串行保证。
    // 追加前确保独占一行：若原 authorized_keys 末行缺少换行符，直接追加会把临时公钥拼在用户
    // 最后一条合法公钥后面，随后的 `grep -vF {marker}` 会把合并后的整行删掉、直接锁死 SSH！
    let body = format!(
        "mkdir -p -m 700 {ssh_dir} && ( flock 9 2>/dev/null || true; \
         touch {ak} && chmod 600 {ak} && \
         if [ -s {ak} ] && [ \"$(tail -c 1 {ak} 2>/dev/null | wc -l)\" -eq 0 ]; then printf '\\n' >> {ak}; fi && \
         printf '%s\\n' {line} >> {ak} ) 9>{lock}",
        ssh_dir = sh_quote(&ssh_dir),
        ak = sh_quote(&auth_keys),
        line = sh_quote(pub_key_line),
        lock = sh_quote(&lock),
    );
    let cmd = format!("sh -c {}", sh_quote(&body));
    let (code, err) = exec_status(handle, &cmd).await?;
    if code != 0 {
        anyhow::bail!("写入 authorized_keys 失败（码 {code}）：{}", err.trim());
    }
    Ok(())
}

/// 撤销 `trust_temp_key` 追加的那一行：按 marker 注释精确匹配删除（不按整行文本匹配，
/// 避免公钥内容里出现 shell 特殊字符时 `grep -v` 出问题）。尽力而为——失败只在调用方
/// 记日志，不向上抛，因为清理失败不应该掩盖"传输本身成功/失败"这个对用户更重要的结果。
pub(crate) async fn untrust_temp_key(
    handle: &Handle<ClientHandler>,
    marker: &str,
) -> anyhow::Result<()> {
    let home_out = exec_capture(handle, "printf '%s\\n' \"$HOME\"").await?;
    let home = home_out
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if home.is_empty() {
        anyhow::bail!("探测不到远端 HOME");
    }
    let ssh_dir = format!("{home}/.ssh");
    let auth_keys = format!("{ssh_dir}/authorized_keys");
    let lock = format!("{ssh_dir}/.ishell-relay.lock");
    // 临时文件名带随机后缀：即使 flock 缺失退化为无锁，并发 untrust 也不会互相踩同一个
    // 临时文件（叠加下面的 flock 是双保险）。
    let tmp_path = format!("{auth_keys}.ishell_tmp.{}", super::rand_hex(6));
    let cmd = format!("sh -c {}", sh_quote(&untrust_cmd(marker, &auth_keys, &tmp_path, &lock)));
    // 结果**必须**看：这一步失败意味着那把带 `restrict` 的临时公钥留在了目标机的
    // authorized_keys 里。以前这里是 `let _ = ...`，无论远端怎么答都当成撤销成功，UI 也照报
    // 「已撤销」——残留是静默的，用户没有任何机会知道该去手工清。
    //
    // 失败重试一次：`exec_status` 要新开一条 exec 通道，撞上 sshd 的 MaxSessions（并发拷贝
    // 时很常见）是典型的瞬时失败，退一步再来通常就成了。两次都不成才往上报。
    let mut last_err = String::new();
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        }
        match exec_status(handle, &cmd).await {
            Ok((0, _)) => return Ok(()),
            Ok((code, err)) => last_err = format!("退出码 {code}：{}", err.trim()),
            Err(e) => last_err = e.to_string(),
        }
    }
    anyhow::bail!("{last_err}")
}

/// 拼出 `untrust_temp_key` 那条 shell 命令。单独抽出来是为了能直接测——它有两条容易
/// 回退的性质（grep 退出码 1 也要换入、换入前必须先 600），藏在一次 SSH 往返后面没有
/// 任何东西拦得住改坏。
pub(super) fn untrust_cmd(marker: &str, auth_keys: &str, tmp_path: &str, lock: &str) -> String {
    // 与 trust_temp_key 用同一把 flock 串行化，避免并发直连拷贝对同一台目标主机的
    // authorized_keys 做读改写时互相覆盖/丢标记（见 trust_temp_key 注释）。
    //
    // 注意一：不能写成 `grep ... && mv ... || true`——`grep -v` 在“每一行都匹配 marker”
    // （比如这个临时公钥恰好是 authorized_keys 里唯一一行，常见于纯密码认证账户第一次
    // 建立信任的场景）时不会有任何输出，退出码是 1（非 0），`&&` 直接短路、`mv` 被跳过，
    // 公钥这一行就永远删不掉——即便走的是正常撤销路径也会遗留。grep 退出码 0/1 都表示
    // 命令本身成功执行（1 只是“没有匹配到应保留的行”，输出为空文件也是合法结果），
    // 只有 2+ 才是真正的执行错误（比如文件不可读），此时不应该用这个空/错误的临时文件
    // 覆盖原文件。
    //
    // 注意二（**换入前必须 `chmod 600 {tmp}`**）：`> {tmp}` 由 shell 创建，权限是
    // `0666 & ~umask`；`mv` 在同目录内就是 `rename(2)`，**保留的是 tmp 的 mode**。少了这行，
    // 每撤销一次临时信任就把用户的 `~/.ssh/authorized_keys` 从 0600 放宽一次：umask 022 下
    // 变 0644（本该只有自己能读的文件变成全局可读），umask 002 下变 0664——**group 可写**，
    // 于是 sshd 的 `StrictModes yes`（默认）会拒绝该账号的**全部**公钥认证，日志里是
    // `Authentication refused: bad ownership or modes for file .../authorized_keys`，
    // 等于把人锁在门外。对称地，trust_temp_key 追加之前也是先 `chmod 600` 的。
    //
    // 权限设在 **tmp 上、rename 之前**而不是 `mv` 之后再 chmod：rename 是原子的，这样
    // authorized_keys 一秒都不会以过宽的权限存在（同 `store::crypto::write_key_file` 的思路）。
    // `chmod` 失败就不换入、直接清理 tmp——宁可留着那行临时公钥等下一次撤销/24h 兜底，
    // 也不能把一个权限不对的文件 rename 成 authorized_keys。
    format!(
        "( flock 9 2>/dev/null || true; \
         if [ ! -f {ak} ]; then exit 0; fi; \
         grep -vF {marker} {ak} > {tmp} 2>/dev/null; code=$?; \
         if [ \"$code\" -le 1 ]; then chmod 600 {tmp} && mv {tmp} {ak} || {{ rm -f {tmp}; exit 1; }}; \
         else rm -f {tmp}; exit \"$code\"; fi ) 9>{lock}",
        marker = sh_quote(marker),
        ak = sh_quote(auth_keys),
        tmp = sh_quote(tmp_path),
        lock = sh_quote(lock),
    )
}

/// 跨会话拷贝-直连优先模式（源会话侧）：把一次性私钥投放到本主机、直接 scp/rsync 到目标
/// 主机，字节完全不经过运行 iShell 的机器。主机密钥策略固定 `accept-new`——这是程序化的
/// 一次性操作，没有人工确认目标指纹的界面，工具描述里会明确告知调用方这一点。
pub(crate) async fn direct_relay_copy(
    handle: Arc<Handle<ClientHandler>>,
    sftp: Arc<russh_sftp::client::SftpSession>,
    op_id: u64,
    src_path: String,
    dest_user: String,
    dest_host: String,
    dest_port: u16,
    dest_path: String,
    priv_key_pem: Vec<u8>,
    cancel: Arc<AtomicBool>,
    key_tracker: KeyCleanupTracker,
    sink: &UiSink,
) {
    // 源类型必须先探一次：copy_between_sessions 的契约是「仅支持单个文件」，中转那侧靠
    // relay_read_file 的 metadata.is_dir() 挡住目录，但**直连这侧此前什么都不查**——而
    // 首选的 rsync 是递归的，目录源会被原样传成 `dest_path.ishell-direct-tmp-X` 目录，
    // 紧接着 `[ ! -d dest ]` 成立、mv 改名成功、exit 0，AI 收到 method="direct" 的成功。
    // 同一个工具、同一个入参，走直连是成功、走中转是报错——契约得由两条路径共同兑现。
    // 这里报失败即可，App 层会转中转，由中转给出那句标准的「仅支持单个文件」。
    match sftp.metadata(&src_path).await {
        Ok(m) if m.is_dir() => {
            sink.send(WorkerEvent::DirectRelayDone {
                op_id,
                ok: false,
                message: "源是一个目录，直连不支持（仅支持单个文件）".into(),
            });
            return;
        }
        Ok(_) => {}
        Err(e) => {
            sink.send(WorkerEvent::DirectRelayDone {
                op_id,
                ok: false,
                message: format!("源文件不存在或无法访问：{e}"),
            });
            return;
        }
    }
    if cancel.load(Ordering::Relaxed) {
        sink.send(WorkerEvent::DirectRelayDone {
            op_id,
            ok: false,
            message: crate::i18n::tr("已取消", "Canceled").into(),
        });
        return;
    }
    let tmp_dir = format!("/tmp/.ishell_relay_{op_id}_{}", rand_hex(8));
    if !matches!(
        exec_status(&handle, &format!("mkdir -m 700 {}", sh_quote(&tmp_dir))).await,
        Ok((0, _))
    ) {
        sink.send(WorkerEvent::DirectRelayDone {
            op_id,
            ok: false,
            message: "创建临时密钥目录失败".into(),
        });
        return;
    }
    let mut key_guard = TmpKeyGuard::new(handle.clone(), tmp_dir.clone(), &key_tracker);
    if cancel.load(Ordering::Relaxed) {
        key_guard.cleanup().await;
        sink.send(WorkerEvent::DirectRelayDone {
            op_id,
            ok: false,
            message: crate::i18n::tr("已取消", "Canceled").into(),
        });
        return;
    }
    let tmp_key = format!("{tmp_dir}/key");
    if let Err(e) = sftp_overwrite(&sftp, &tmp_key, &priv_key_pem).await {
        key_guard.cleanup().await;
        sink.send(WorkerEvent::DirectRelayDone {
            op_id,
            ok: false,
            message: format!("投放临时密钥失败：{e}"),
        });
        return;
    }
    let _ = exec_status(&handle, &format!("chmod 600 {}", sh_quote(&tmp_key))).await; // 纵深防御（目录已 700）

    let dest_tmp = format!("{dest_path}.ishell-direct-tmp-{}", rand_hex(6));
    let dest_host_fmt = if dest_host.contains(':') && !dest_host.starts_with('[') {
        format!("[{dest_host}]")
    } else {
        dest_host.clone()
    };
    let dest_spec = sh_quote(&format!("{dest_user}@{dest_host_fmt}:{dest_tmp}"));
    let host_spec = sh_quote(&format!("{dest_user}@{dest_host}"));
    let src = sh_quote(&src_path);
    let ssh_opt = format!(
        "ssh -p {dest_port} -i {} -o StrictHostKeyChecking=accept-new -o BatchMode=yes -o ConnectTimeout=15",
        sh_quote(&tmp_key),
    );
    let has_rsync = matches!(
        exec_status(&handle, "sh -c 'command -v rsync >/dev/null 2>&1'").await,
        Ok((0, _))
    );
    let xfer = if has_rsync {
        // -L（--copy-links）：与 scp / SFTP 中转一致，解引用指向普通文件的符号链接拷贝真实字节，
        // 避免 rsync -a 默认保留软链在目标机落成断链却报直连成功。
        format!(
            "rsync -aL -s --info=progress2 -e {} -- {src} {dest_spec}",
            sh_quote(&ssh_opt)
        )
    } else {
        if dest_tmp
            .chars()
            .any(|c| !(c.is_alphanumeric() || "/._-+@~".contains(c)))
        {
            key_guard.cleanup().await;
            sink.send(WorkerEvent::DirectRelayDone {
                op_id,
                ok: false,
                message: "源主机缺少 rsync 且目标路径含特殊字符，转中转".into(),
            });
            return;
        }
        format!(
            "scp -P {dest_port} -i {} -o StrictHostKeyChecking=accept-new -o BatchMode=yes -o ConnectTimeout=15 -- {src} {dest_spec}",
            sh_quote(&tmp_key),
        )
    };
    let commit = format!(
        "{ssh_opt} -- {host_spec} {}",
        sh_quote(&format!(
            "sh -c {}",
            sh_quote(&format!(
                "[ ! -d {} ] && mv -f {} {}",
                sh_quote(&dest_path),
                sh_quote(&dest_tmp),
                sh_quote(&dest_path)
            ))
        )),
    );
    let discard = format!(
        "{ssh_opt} -- {host_spec} {}",
        sh_quote(&format!("rm -f {}", sh_quote(&dest_tmp))),
    );
    let mkpath = format!(
        "{ssh_opt} -- {host_spec} {}",
        sh_quote(&format!(
            "mkdir -p {}",
            sh_quote(&remote_parent(&dest_path))
        )),
    );
    let inner_cmd = format!(
        "{{ {mkpath} && {xfer} && {commit}; }} || {{ {discard} >/dev/null 2>&1; exit 1; }}"
    );
    let cmd = format!("sh -c {}", sh_quote(&inner_cmd));

    fn announce_started(sink: &UiSink, op_id: u64) {
        sink.send(WorkerEvent::DirectRelayStarted { op_id });
    }
    if cancel.load(Ordering::Relaxed) {
        key_guard.cleanup().await;
        sink.send(WorkerEvent::DirectRelayDone {
            op_id,
            ok: false,
            message: "直连尝试在发起前已被放弃（短超时到点，转中转）".into(),
        });
        return;
    }
    let run = exec_direct_progress(&handle, &cmd, op_id, sink, &cancel, Some(announce_started)).await;
    key_guard.cleanup().await;
    match run {
        Ok((0, _)) => sink.send(WorkerEvent::DirectRelayDone {
            op_id,
            ok: true,
            message: "直连完成".into(),
        }),
        Ok((code, err)) => {
            let reason = err.trim();
            sink.send(WorkerEvent::DirectRelayDone {
                op_id,
                ok: false,
                message: format!(
                    "直连失败（码 {code}）：{}",
                    if reason.is_empty() {
                        "源主机无法连到目标主机"
                    } else {
                        reason
                    }
                ),
            });
        }
        Err(e) => sink.send(WorkerEvent::DirectRelayDone {
            op_id,
            ok: false,
            message: format!("直连执行失败：{e}"),
        }),
    }
}

#[cfg(test)]
mod untrust_cmd_tests {
    use super::untrust_cmd;

    fn cmd() -> String {
        untrust_cmd(
            "ishell-relay-abc123",
            "/home/u/.ssh/authorized_keys",
            "/home/u/.ssh/authorized_keys.ishell_tmp.deadbeef",
            "/home/u/.ssh/.ishell-relay.lock",
        )
    }

    /// **数据丢失/锁门守门人**：换入前必须把临时文件收紧到 600，且必须发生在 `mv` **之前**。
    ///
    /// `> tmp` 由 shell 按 umask 建文件，`mv` 同目录内就是 `rename(2)`、保留 tmp 的 mode。
    /// 少了这一步，每撤销一次临时信任就把 authorized_keys 放宽一次：umask 022 → 0644
    /// （本该私有的文件变全局可读），umask 002 → 0664（group 可写）→ sshd StrictModes
    /// 拒绝该账号的全部公钥认证。别把这条断言删了。
    #[test]
    fn chmod_600_happens_before_the_rename() {
        let c = cmd();
        let chmod = c.find("chmod 600").expect("换入前必须 chmod 600 临时文件");
        let mv = c.find("mv ").expect("应当用 mv 原子换入");
        assert!(
            chmod < mv,
            "chmod 必须在 mv 之前（rename 是原子的，这样 authorized_keys 一秒都不会以过宽权限存在）：\n{c}"
        );
        // chmod 的对象必须是临时文件，不是 authorized_keys 本身
        assert!(
            c.contains("chmod 600 '/home/u/.ssh/authorized_keys.ishell_tmp.deadbeef'"),
            "chmod 的对象应当是临时文件：\n{c}"
        );
    }

    /// grep 退出码 1（“没有任何一行需要保留”，即临时公钥是文件里唯一一行）也必须换入，
    /// 否则那行公钥永远删不掉。只有 2+ 才是真错误。
    #[test]
    fn grep_exit_one_still_swaps_in() {
        let c = cmd();
        assert!(
            c.contains(r#"[ "$code" -le 1 ]"#),
            "grep 退出码 0/1 都应视为执行成功并换入：\n{c}"
        );
        assert!(
            !c.contains("&& mv") || c.contains("chmod 600"),
            "不得退回 `grep && mv` 的短路写法：\n{c}"
        );
    }

    /// 任何一步失败都要清掉临时文件，不能在用户的 ~/.ssh 里留垃圾。
    #[test]
    fn tmp_is_cleaned_up_on_every_failure_path() {
        let c = cmd();
        // 换入链失败（chmod 或 mv 任一失败）→ rm；grep 真错误（2+）→ rm
        assert_eq!(
            c.matches("rm -f").count(),
            2,
            "换入失败与 grep 出错两条路径都必须清理临时文件：\n{c}"
        );
    }

    /// marker / 路径一律经 sh_quote，含空格或引号也不会破坏命令结构。
    #[test]
    fn all_interpolated_values_are_quoted() {
        let c = untrust_cmd(
            "it's a marker",
            "/home/a b/.ssh/authorized_keys",
            "/home/a b/.ssh/tmp",
            "/home/a b/.ssh/lock",
        );
        assert!(
            c.contains(r#"'it'\''s a marker'"#),
            "marker 未正确转义：\n{c}"
        );
        assert!(
            c.contains("'/home/a b/.ssh/authorized_keys'"),
            "路径未加引号：\n{c}"
        );
    }

    /// authorized_keys 不存在时（已被清理或尚未创建）必须静默 exit 0，不得误报失败。
    #[test]
    fn untrust_cmd_handles_missing_authorized_keys() {
        let c = cmd();
        assert!(
            c.contains("if [ ! -f '/home/u/.ssh/authorized_keys' ]; then exit 0; fi;"),
            "缺少对 authorized_keys 不存在时的提前正常退出：\n{c}"
        );
    }
}
