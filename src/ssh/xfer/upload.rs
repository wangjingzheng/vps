//! SFTP 上传。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use crate::proto::{ConflictPolicy, WorkerEvent};

use super::super::sftp::{create_remote_dir_all, is_sftp_not_found, join_remote, remote_parent};
use super::super::UiSink;
use super::util::{local_basename, remote_nonexistent, xfer_backoff, XFER_RETRIES};

#[allow(clippy::too_many_arguments)] // 跟 download()（同样 8 个参数）一致，未拆结构体
pub(super) async fn upload(
    sftp: &Arc<russh_sftp::client::SftpSession>,
    id: u64,
    local: String,
    remote_dir: String,
    remote_name: Option<String>,
    policy: ConflictPolicy,
    sink: &UiSink,
    cancel: Arc<AtomicBool>,
) {
    // 远端文件名默认按本地路径取（Windows 兼容，处理反斜杠/盘符）；调用方要求改名时
    // （AI/MCP copy_to_remote）用 remote_name 覆盖，不需要为此另建符号链接绕路。
    let name = remote_name.unwrap_or_else(|| local_basename(&local));
    let is_dir = tokio::fs::metadata(&local)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false);

    // 冲突处理：远端目标已存在时，按策略 跳过 / 重命名 / 覆盖。
    // metadata 探测失败不能一律当成"目标不存在"：权限不足、网络超时、SFTP 会话异常
    // 都会导致探测失败，但目标完全可能真实存在——把这些情况误判为"不存在"会直接跳过
    // 冲突检测、覆盖一个本该被保护的文件。只有明确的 NoSuchFile 才当作真的不存在。
    let name = match sftp.symlink_metadata(&join_remote(&remote_dir, &name)).await {
        Ok(_) => match policy {
            ConflictPolicy::Skip => {
                sink.send(WorkerEvent::TransferDone {
                    id,
                    ok: true,
                    skipped: true,
                    message: match crate::i18n::current() {
                        crate::i18n::Lang::Zh => format!("已跳过（远端已存在）：{name}"),
                        crate::i18n::Lang::En => format!("Skipped (exists): {name}"),
                    },
                    refresh_dir: None,
                });
                return;
            }
            ConflictPolicy::Rename => {
                match remote_nonexistent(sftp, &remote_dir, &name, is_dir).await {
                    Ok(n) => n,
                    Err(e) => {
                        sink.send(WorkerEvent::TransferDone {
                            id,
                            ok: false,
                            skipped: false,
                            message: match crate::i18n::current() {
                                crate::i18n::Lang::Zh => format!("寻找可用文件名失败：{e}"),
                                crate::i18n::Lang::En => {
                                    format!("Failed to find an available name: {e}")
                                }
                            },
                            // 目录状态未知（可能已不存在），刷新一致化
                            refresh_dir: Some(remote_dir.clone()),
                        });
                        return;
                    }
                }
            }
            ConflictPolicy::Overwrite => name,
        },
        Err(e) if is_sftp_not_found(&e) => name, // 确实不存在：直接用原名
        Err(e) => {
            // 探测失败、原因不明：不能假装"不存在"直接写入，可能正是要保护的那个已有文件。
            sink.send(WorkerEvent::TransferDone {
                id,
                ok: false,
                skipped: false,
                message: match crate::i18n::current() {
                    crate::i18n::Lang::Zh => format!("检查远端目标是否存在失败：{e}"),
                    crate::i18n::Lang::En => format!("Failed to check remote target: {e}"),
                },
                // 同上：刷新目标目录，暴露「目录已消失/权限变化」等真实状态
                refresh_dir: Some(remote_dir.clone()),
            });
            return;
        }
    };

    let mut upload_skipped: usize = 0;
    let res: anyhow::Result<()> = async {
        // 收集待上传文件：(本地路径, 远程路径, 大小)；目录则递归并记录要创建的远端目录
        let mut files: Vec<(std::path::PathBuf, String, u64)> = Vec::new();
        let mut mkdirs: Vec<String> = Vec::new();
        if is_dir {
            let local_root = std::path::PathBuf::from(&local);
            let root_remote = join_remote(&remote_dir, &name);
            mkdirs.push(root_remote.clone());
            let mut stack = vec![local_root.clone()];
            while let Some(dir) = stack.pop() {
                let mut rd = tokio::fs::read_dir(&dir).await?;
                while let Some(entry) = rd.next_entry().await? {
                    let p = entry.path();
                    let rel = p
                        .strip_prefix(&local_root)
                        .unwrap_or(&p)
                        .to_string_lossy()
                        .replace('\\', "/");
                    let rpath = format!("{root_remote}/{rel}");
                    let ft = entry.file_type().await?;
                    if ft.is_dir() {
                        mkdirs.push(rpath);
                        stack.push(p);
                    } else if ft.is_file() {
                        let sz = entry.metadata().await.map(|m| m.len()).unwrap_or(0);
                        files.push((p, rpath, sz));
                    } else {
                        upload_skipped += 1;
                    }
                }
            }
        } else {
            let sz = tokio::fs::metadata(&local)
                .await
                .map(|m| m.len())
                .unwrap_or(0);
            files.push((
                std::path::PathBuf::from(&local),
                join_remote(&remote_dir, &name),
                sz,
            ));
        }

        let total: u64 = files.iter().map(|f| f.2).sum();
        sink.send(WorkerEvent::TransferStart {
            id,
            name: name.clone(),
            total,
            dir: crate::proto::TransferDir::Upload,
            local: None,
        });

        // 先按深度建好远端目录（父先于子）；仅当目标确为已存在目录时忽略创建错误，
        // 避免空目录上传到只读目录或撞上同名普通文件时静默报成功。
        mkdirs.sort_by_key(|d| d.matches('/').count());
        for d in &mkdirs {
            if let Err(e) = sftp.create_dir(d.clone()).await {
                let is_existing_dir = sftp
                    .metadata(d)
                    .await
                    .map(|m| m.is_dir())
                    .unwrap_or(false);
                if !is_existing_dir {
                    return Err(e.into());
                }
            }
        }

        // 逐文件上传：每个文件可断点续传 + 瞬时失败自动重试。
        let mut done_base = 0u64; // 已完成文件累计字节
        let last = AtomicU64::new(0); // 上次上报点（跨文件单调）
        for (lpath, rpath, sz) in files {
            // 本次传输开始前锁定本地文件的大小 + mtime：重试续传时用它验证本地文件在
            // 重试期间没有被改动过——否则续传偏移量建立在一份"已经不是这份内容"的假设上，
            // 可能拼出「旧前缀 + 新后缀」的混合文件（本地源文件被并发修改这种场景，
            // 单靠远端大小续传无法察觉）。
            let pinned_mtime = tokio::fs::metadata(&lpath)
                .await
                .ok()
                .and_then(|m| m.modified().ok());
            // 符号链接解析 + 「目标是不是目录」的判定：每个文件只做一次，放在重试循环
            // **之外**——这两次探测与重试次数无关，而且下面清理临时文件时算出来的路径
            // 必须和 upload_file_once 内部用的是同一个。目标是目录属于永久性错误，
            // 重试没有任何意义，直接失败。
            let (target, orig_perm) = resolve_upload_target(sftp, &rpath).await?;
            let mut attempt = 0u32;
            // 仅在本次上传已成功截断创建 .ishell-part 后才允许重试续传，
            // 防止第 0 次在截断前瞬断时，第 1 次重试误把上次取消遗留的旧版本 .ishell-part 当成本次前缀。
            let mut part_ready = false;
            loop {
                match upload_file_once_inner(
                    sftp,
                    &lpath,
                    &target,
                    orig_perm,
                    &cancel,
                    done_base,
                    id,
                    sink,
                    &last,
                    attempt > 0 && part_ready,
                    sz,
                    pinned_mtime,
                    &mut part_ready,
                )
                .await
                {
                    Ok(()) => break,
                    Err(e) => {
                        if cancel.load(Ordering::Relaxed) || attempt >= XFER_RETRIES {
                            // 彻底放弃这个文件：清掉它的分段临时文件。留着没有意义——
                            // 续传只在**本次**传输的重试之间生效（见 upload_file_once 的
                            // allow_resume），下一次上传第一件事就是把它截断重写；留着只是
                            // 在用户的远端目录里堆垃圾。目标文件全程未被触碰，无需还原。
                            let _ = sftp.remove_file(&upload_part_path(&target)).await;
                            return Err(e);
                        }
                        attempt += 1;
                        tokio::time::sleep(xfer_backoff(attempt)).await;
                    }
                }
            }
            done_base += sz;
            sink.send(WorkerEvent::TransferProgress {
                id,
                done: done_base,
            });
        }
        Ok(())
    }
    .await;
    match res {
        Ok(_) => sink.send(WorkerEvent::TransferDone {
            id,
            ok: true,
            skipped: upload_skipped > 0,
            message: if upload_skipped > 0 {
                match crate::i18n::current() {
                    crate::i18n::Lang::Zh => {
                        format!("已上传 {name}（已跳过 {upload_skipped} 个符号链接/特殊项）")
                    }
                    crate::i18n::Lang::En => {
                        format!("Uploaded {name} (skipped {upload_skipped} symlink/special item(s))")
                    }
                }
            } else {
                match crate::i18n::current() {
                    crate::i18n::Lang::Zh => format!("已上传 {name}"),
                    crate::i18n::Lang::En => format!("Uploaded {name}"),
                }
            },
            refresh_dir: Some(remote_dir),
        }),
        Err(e) => {
            let message = if cancel.load(Ordering::Relaxed) {
                crate::i18n::tr("已取消", "Canceled").to_string()
            } else {
                match crate::i18n::current() {
                    crate::i18n::Lang::Zh => {
                        format!("上传失败：{}", crate::ssh::dedup_status(&e.to_string()))
                    }
                    crate::i18n::Lang::En => format!(
                        "Upload failed: {}",
                        crate::ssh::dedup_status(&e.to_string())
                    ),
                }
            };
            sink.send(WorkerEvent::TransferDone {
                id,
                ok: false,
                skipped: false,
                message,
                // 失败（非用户取消）：目标目录可能已被外部删除/改动、或残留部分写入，
                // 刷新做一致化，避免面板继续显示陈旧缓存（含此前乐观插入的占位）。
                refresh_dir: if cancel.load(Ordering::Relaxed) {
                    None
                } else {
                    Some(remote_dir.clone())
                },
            });
        }
    }
}

/// 将运行 MCP 代理的调用方机器提供的原始字节流写入远端单文件。
///
/// 这条路径故意不落地 iShell 宿主机：代理进程直接读取工作机文件，字节经受权限保护的
/// MCP Unix socket（或其 SSH 反向转发）流入现有 SFTP 会话。`size` 是协议承诺值，EOF
/// 过早或多余字节都会报错，避免网络中断时把截断内容当成成功文件。
pub(super) async fn upload_from_mcp(
    sftp: &Arc<russh_sftp::client::SftpSession>,
    id: u64,
    mut source: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
    size: u64,
    remote_path: String,
    sink: &UiSink,
    cancel: Arc<AtomicBool>,
) {
    use russh_sftp::protocol::OpenFlags;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // 与 `upload()` 同一套目标解析：跟随符号链接、拒绝目录、记下原权限。
    // 事务写是「建新 inode 再 rename 顶上去」，不接这套就会：覆盖后权限变 umask 默认、
    // symlink 被换成普通文件、目录被换成文件并留下孤儿 .bak。
    let (target, orig_perm) = match resolve_upload_target(sftp, &remote_path).await {
        Ok(v) => v,
        Err(error) => {
            sink.send(WorkerEvent::TransferDone {
                id,
                ok: false,
                skipped: false,
                message: format!("Upload failed: {error}"),
                refresh_dir: Some(remote_parent(&remote_path)),
            });
            return;
        }
    };

    let name = target
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("file")
        .to_string();
    sink.send(WorkerEvent::TransferStart {
        id,
        name,
        total: size,
        dir: crate::proto::TransferDir::Upload,
        local: None,
    });

    // 目标父目录不存在时先递归建好（copy_from_remote_to_caller/copy_between_sessions 的
    // 中转落盘承诺"目录不存在自动创建"；copy_to_remote 一并受益）。先探一次 metadata，仅在
    // 确实缺失时才逐级建，避免对已存在的深路径做无谓的多次 create_dir 往返。best-effort：
    // 建目录若因权限等失败，紧接着 open_with_flags 会以清晰错误报出，不在这里抢先判定。
    let parent = remote_parent(&target);
    if sftp.metadata(&parent).await.is_err() {
        create_remote_dir_all(sftp, &parent).await;
    }

    // 事务写：先把调用方字节流写进**临时文件**，全部校验通过后才原子换入最终路径。
    // 直接以 TRUNCATE 打开最终路径的旧写法，一旦断线 / 超时 / 源文件变化中途失败，就会在远端
    // 留下一个空/半截文件、破坏原有内容——事务写保证「失败即原文件分毫未动」。
    let tmp = format!("{target}.ishell-mcp-tmp-{}", super::rand_hex(6));
    let result: anyhow::Result<()> = async {
        // 1) 写入临时文件（绝不触碰最终路径）
        let mut remote = sftp
            .open_with_flags(
                &tmp,
                OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::TRUNCATE,
            )
            .await?;
        // 权限必须在写内容之前落到临时文件上：个别服务器的 SETSTAT 会把文件截断成 0
        // （见 upload_file_once / sftp_write.rs）。此刻文件刚被 TRUNCATE、本来就是空的。
        if let Some(mode) = orig_perm {
            let _ = sftp
                .set_metadata(&tmp, super::super::sftp::perm_only_attrs(mode))
                .await;
        }
        let mut buffer = vec![0_u8; 128 * 1024];
        let mut written = 0_u64;
        let mut last_reported = 0_u64;
        while written < size {
            if cancel.load(Ordering::Relaxed) {
                anyhow::bail!("canceled");
            }
            let wanted = (size - written).min(buffer.len() as u64) as usize;
            // 源读取挂死（FUSE/网络盘）不能把 MCP 连接占满 24h：单次读超过此时限即失败。
            let read =
                tokio::time::timeout(MCP_SOURCE_READ_IDLE, source.read(&mut buffer[..wanted]))
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!("调用方文件流读取超时（{MCP_SOURCE_IDLE_SECS}s 无数据）")
                    })??;
            if read == 0 {
                anyhow::bail!("调用方文件流提前结束：期望 {size} 字节，实际收到 {written} 字节");
            }
            remote.write_all(&buffer[..read]).await?;
            written += read as u64;
            if written.saturating_sub(last_reported) >= 256 * 1024 || written == size {
                last_reported = written;
                sink.send(WorkerEvent::TransferProgress { id, done: written });
            }
        }
        // 再读一个字节，拒绝声明大小之外的尾随数据，防止下一次协议复用时发生串流。
        let mut trailing = [0_u8; 1];
        let extra = tokio::time::timeout(MCP_SOURCE_READ_IDLE, source.read(&mut trailing))
            .await
            .map_err(|_| {
                anyhow::anyhow!("调用方文件流读取超时（{MCP_SOURCE_IDLE_SECS}s 无数据）")
            })??;
        if extra != 0 {
            anyhow::bail!("调用方文件流超过声明的 {size} 字节");
        }
        remote.flush().await?;
        remote.shutdown().await?;
        drop(remote);
        // 2) 换入前校验 tmp 落盘字节数（个别服务器会静默截断；不符则中止，原文件未动；
        // 服务端若不返回 size 字段则跳过校验，与 upload_file_once 保持一致）
        if let Some(tmp_size) = sftp.metadata(&tmp).await.ok().and_then(|m| m.size) {
            if tmp_size != size {
                anyhow::bail!("临时文件落盘校验失败：应为 {size} 字节，实际 {tmp_size} 字节");
            }
        }
        // 3) 原子换入：放到独立 tokio::spawn 中执行，即使外层 CancelTransfer / 断线硬 drop
        //    upload future，正在进行的 `rename(target->bak) + rename(tmp->target) + 回滚` 也会
        //    原子收尾，绝不出现 target 停在 .bak 导致原文件凭空消失。
        let sftp_swap = sftp.clone();
        let tmp_swap = tmp.clone();
        let target_swap = target.clone();
        let swap_res = tokio::spawn(async move {
            let bak = format!("{target_swap}.ishell-mcp-bak-{}", super::rand_hex(6));
            let backed_up = match sftp_swap.rename(&target_swap, &bak).await {
                Ok(()) => true,
                Err(e) if is_sftp_not_found(&e) => false, // 原文件不存在：全新写入，无需备份
                Err(e) => {
                    anyhow::bail!("无法确认原文件状态（备份步骤失败，非「文件不存在」）：{e}")
                }
            };
            if let Err(e) = sftp_swap.rename(&tmp_swap, &target_swap).await {
                // 换入失败：尽力从备份还原原文件
                let restored = backed_up && sftp_swap.rename(&bak, &target_swap).await.is_ok();
                if backed_up && !restored {
                    anyhow::bail!("换入失败且未能还原，原文件备份在 {bak}：{e}");
                }
                anyhow::bail!("换入失败，原文件未改动：{e}"); // 新建：目标仍不存在；有备份：已还原
            }
            if backed_up {
                let _ = sftp_swap.remove_file(&bak).await; // 换入成功：删除备份
            }
            Ok::<(), anyhow::Error>(())
        })
        .await
        .map_err(|e| anyhow::anyhow!("原子换入任务异常：{e}"))?;
        swap_res?;
        Ok(())
    }
    .await;
    if result.is_err() {
        // 写入 / 校验失败：清理半截临时文件（换入成功后 tmp 已不存在，remove 失败无害）
        let _ = sftp.remove_file(&tmp).await;
    }

    match result {
        Ok(()) => sink.send(WorkerEvent::TransferDone {
            id,
            ok: true,
            skipped: false,
            message: format!("Uploaded {target}"),
            refresh_dir: Some(remote_parent(&target)),
        }),
        Err(error) => sink.send(WorkerEvent::TransferDone {
            id,
            ok: false,
            skipped: false,
            message: format!("Upload failed: {error}"),
            // 失败也刷新目标父目录：写入/换入可能已部分生效，且目标目录可能已不存在
            refresh_dir: Some(remote_parent(&target)),
        }),
    }
}

/// 调用方上传源（MCP socket / 中转管道）单次 read 的空闲上限。卡住的 FUSE/网络盘
/// 若按文件操作 deadline（最长 24h）一直占着 worker，会把 MCP 连接信号量吃光。
const MCP_SOURCE_IDLE_SECS: u64 = 60;
const MCP_SOURCE_READ_IDLE: std::time::Duration =
    std::time::Duration::from_secs(MCP_SOURCE_IDLE_SECS);

/// 解析一个上传目标：跟随符号链接到真实路径，并确认它不是目录。
///
/// **符号链接**：替换必须发生在链接指向的真实文件上（链接本身保留）。旧的直写路径是
/// 写穿链接、改的是目标文件；事务写若不解析，rename 会把链接本身换成一个普通文件，
/// 语义完全变了。与编辑器保存 `sftp_write_atomic` 的处理一致。链接损坏（canonicalize
/// 失败）时就地按普通文件处理——换入后该路径变成普通文件，但至少不留残缺文件。
///
/// **目录**：直接拒绝，不能用一个文件顶替它。旧的直写路径在 `open` 时会自然失败；事务写
/// 不显式挡住的话，rename 会先把整个目录挪到 `.bak`、再把文件放进原位——数据虽然还在
/// 备份里，但用户的目录已经被换成了文件，比报一句错糟糕得多。
///
/// 探测失败（多半是目标不存在，这是新建文件的正常情形）不视为错误：让后续的写入/换入
/// 自然报错即可。**绝不**据此认定"文件不存在"去跳过备份——那是 `upload_file_once` 里
/// 用 rename 结果判定备份的原因。
/// 一并返回目标**原有的权限位**（不存在则 None）。事务写是「建新文件再 rename 顶上去」，
/// 而 `rename` 保留的是**新文件**的 mode——不把原权限带过去，每上传覆盖一次就把远端文件的
/// 权限重置成服务器 umask 的默认值：0755 的部署脚本变 0644 直接不能执行，0600 的配置文件
/// 变成全局可读。旧的「直接 open 目标再截断」写法不换 inode，所以从来不用操心这件事，
/// 改成事务写就必须自己接上。这里顺手取，不额外多花往返：为了判断链接/目录本来就 stat 过了。
pub(super) async fn resolve_upload_target(
    sftp: &russh_sftp::client::SftpSession,
    rpath: &str,
) -> anyhow::Result<(String, Option<u32>)> {
    let link_meta = sftp.symlink_metadata(rpath).await;
    let target = match &link_meta {
        Ok(m) if m.is_symlink() => sftp
            .canonicalize(rpath)
            .await
            .unwrap_or_else(|_| rpath.to_string()),
        _ => rpath.to_string(),
    };
    // 目录判定与权限都要看**解析之后**的路径：指向目录的链接同样不能被文件顶替，
    // 而写穿链接时该继承的是**真实文件**的权限、不是链接自己的。
    let (is_dir, perm) = match &link_meta {
        Ok(m) if m.is_symlink() => match sftp.metadata(&target).await {
            Ok(t) => (t.is_dir(), t.permissions),
            Err(_) => (false, None),
        },
        Ok(m) => (m.is_dir(), m.permissions),
        Err(_) => (false, None),
    };
    if is_dir {
        anyhow::bail!(
            "{}",
            match crate::i18n::current() {
                crate::i18n::Lang::Zh =>
                    format!("远端同名路径是一个目录，不能用文件覆盖：{target}"),
                crate::i18n::Lang::En => format!(
                    "Remote path is a directory; refusing to replace it with a file: {target}"
                ),
            }
        );
    }
    Ok((target, perm))
}

/// 单个文件上传的**分段临时文件**路径：`<远端目标>.ishell-part`。
///
/// 刻意是**确定性**的（不带随机后缀）：同一次传输的多次重试要能接着上一次的残段续写，
/// 随机名每次都从零开始，等于把断点续传废掉。与下载侧 `<local>.ishellpart` 同一思路。
///
/// 不怕上一轮遗留的同名残段被误当成本次的进度：首次尝试一律 TRUNCATE 从 0 重写
/// （`allow_resume == false`），只有本次传输的重试才会去读它的长度。
pub(super) fn upload_part_path(rpath: &str) -> String {
    format!("{rpath}.ishell-part")
}

/// 上传单个文件（**事务写**）：字节先全部写进 `<目标>.ishell-part`，校验落盘长度无误后，
/// 才把原文件挪到 `.bak`、换入临时文件、删备份——**成功换入之前绝不触碰目标文件**。
///
/// 这里曾经是直接 `open(目标, CREATE|WRITE|TRUNCATE)` 再流式写：目标在第一个字节写进去
/// 之前就已经被截断成 0，此后任何一次断线/取消/本地读错/服务器出错，都会把用户的远端
/// 文件留成一个空的或半截的文件，**原内容不可恢复**。同一个文件里的 `upload_from_mcp`、
/// 编辑器保存的 `sftp_write_atomic`、以及下载侧的 `download_file` 三条路径早就都改成事务
/// 写了，唯独用户日常最常走的这条没跟上。别改回去。
///
/// 续传语义随之调整：续的是**临时文件**的长度，不再是目标文件的长度——目标文件在整个
/// 过程中都保持原样，拿它的长度当偏移毫无意义。
///
/// `target` 必须是 [`resolve_upload_target`] 的返回值（符号链接已解析、已确认不是目录），
/// 由调用方在重试循环**之外**求一次：那两次探测每个文件只该付一遍，而且换入用的临时文件
/// 必须和调用方清理时算出来的是同一个路径。
#[cfg(test)]
#[allow(clippy::too_many_arguments)] // 与同文件的 upload()/download() 一致，未拆结构体
pub(super) async fn upload_file_once(
    sftp: &Arc<russh_sftp::client::SftpSession>,
    lpath: &std::path::Path,
    target: &str,
    // 目标原有的权限位（新建文件为 None），见 resolve_upload_target
    orig_perm: Option<u32>,
    cancel: &Arc<AtomicBool>,
    done_base: u64,
    id: u64,
    sink: &UiSink,
    last: &AtomicU64,
    allow_resume: bool,
    pinned_size: u64,
    pinned_mtime: Option<std::time::SystemTime>,
) -> anyhow::Result<()> {
    let mut part_ready = allow_resume;
    upload_file_once_inner(
        sftp,
        lpath,
        target,
        orig_perm,
        cancel,
        done_base,
        id,
        sink,
        last,
        allow_resume,
        pinned_size,
        pinned_mtime,
        &mut part_ready,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn upload_file_once_inner(
    sftp: &Arc<russh_sftp::client::SftpSession>,
    lpath: &std::path::Path,
    target: &str,
    orig_perm: Option<u32>,
    cancel: &Arc<AtomicBool>,
    done_base: u64,
    id: u64,
    sink: &UiSink,
    last: &AtomicU64,
    allow_resume: bool,
    pinned_size: u64,
    pinned_mtime: Option<std::time::SystemTime>,
    part_ready: &mut bool,
) -> anyhow::Result<()> {
    use russh_sftp::protocol::OpenFlags;
    use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

    let local_meta = tokio::fs::metadata(lpath).await.ok();
    let local_size = local_meta.as_ref().map(|m| m.len()).unwrap_or(0);
    // 续传只允许发生在**本次传输的失败重试**（allow_resume）：此时远端内容必然是
    // 本进程刚写入的本地前缀，按大小续写安全。首次尝试一律 TRUNCATE 从 0 全量写——
    // 盲按「远端大小 ≤ 本地大小」续传会把无关同名文件误判为已传前缀
    //（大小恰好相等时一个字节不写就报成功；远端较小时保留错误前缀再续尾部）。
    // 但即使是本次传输的重试，也不能假设本地源文件在两次尝试之间纹丝不动——如果本地
    // 文件被并发修改了（大小或 mtime 变化），远端已写入的那段前缀就不再对应现在要读取的
    // 内容，继续按偏移续写会拼出「旧前缀 + 新后缀」的混合文件。这里用传输开始时锁定的
    // 大小/mtime 校验，任何一项对不上就放弃续传、退回全量重传（更安全，虽然慢一点）。
    let local_unchanged = local_size == pinned_size
        && pinned_mtime.is_some_and(|pinned| {
            local_meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .is_some_and(|now| now == pinned)
        });
    let part = upload_part_path(target);
    // 续传读的是**临时文件**的长度（目标文件全程不动，它的长度与本次进度无关）。
    let start = if allow_resume && local_unchanged {
        let part_size = sftp
            .metadata(&part)
            .await
            .ok()
            .and_then(|m| m.size)
            .unwrap_or(0);
        if part_size > 0 && part_size <= local_size {
            part_size
        } else {
            0
        }
    } else {
        0
    };

    // 1) 写临时文件。续传(start>0)保留已传字节；从头(start==0)则 TRUNCATE，
    //    避免上一轮/上一次遗留的残段留下旧尾部。
    let flags = if start > 0 {
        OpenFlags::CREATE | OpenFlags::WRITE
    } else {
        OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::TRUNCATE
    };
    let mut rf = match sftp.open_with_flags(&part, flags).await {
        Ok(f) => f,
        Err(e) if start == 0 && super::super::sftp::is_sftp_permission_denied(&e) => {
            // 若上次中断留下了只读（0444/0400）的 .ishell-part，先删再新建
            let _ = sftp.remove_file(&part).await;
            sftp.open_with_flags(&part, flags).await?
        }
        Err(e) => return Err(e.into()),
    };
    if start == 0 {
        *part_ready = true;
    }
    // 权限**在写内容之前**落到分段文件上（防部分服务器写后 SETSTAT 截断），但保留属主写位
    // `| 0o200`——否则覆盖 0444/0400 文件时，中途重试再次打开 .ishell-part 会报 PermissionDenied。
    // 若原文件不含属主写位，在校验完毕换入后再补设精确只读位。
    if start == 0 {
        if let Some(mode) = orig_perm {
            let _ = sftp
                .set_metadata(&part, super::super::sftp::perm_only_attrs(mode | 0o200))
                .await;
        }
    }
    rf.seek(std::io::SeekFrom::Start(start)).await?;
    let mut lf = tokio::fs::File::open(lpath).await?;
    if start > 0 {
        lf.seek(std::io::SeekFrom::Start(start)).await?;
    }

    let mut buf = vec![0u8; 128 * 1024];
    let mut pos = start;
    loop {
        if cancel.load(Ordering::Relaxed) {
            anyhow::bail!("canceled");
        }
        let n = lf.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        rf.write_all(&buf[..n]).await?;
        pos += n as u64;
        let done = done_base + pos;
        if done.saturating_sub(last.load(Ordering::Relaxed)) >= 256 * 1024 {
            last.store(done, Ordering::Relaxed);
            sink.send(WorkerEvent::TransferProgress { id, done });
        }
    }
    rf.flush().await?;
    rf.shutdown().await?;
    drop(rf); // 换入前确保句柄已关（部分服务端要 CLOSE 才真正落盘）

    // 2) 换入前校验临时文件落盘长度。比对的是**本次实际写出的字节数** `pos`，而不是
    //    枚举阶段记下的 `pinned_size`：本地文件在传输期间被改大/改小是允许的（旧实现
    //    也是读到 EOF 为止），这里要保证的是「服务器确实原样收下了我们发出去的每一个
    //    字节」——个别服务端会静默截断，那正是这道闸要挡的。
    //
    //    只在**确实拿到了 size** 时才判定。服务器不回报 size（退化实现返回 None）时跳过
    //    这道校验直接换入：拿不到长度就无从比对，把「没测到」当成「不相符」会让这类
    //    服务器上的每一次上传都失败——那是比不校验严重得多的回归。不像编辑器保存那样
    //    退回「整文件读回比对」：上传动辄几个 GB，为校验再下载一遍完全不成比例。
    if let Some(part_size) = sftp.metadata(&part).await.ok().and_then(|m| m.size) {
        if part_size != pos {
            anyhow::bail!(
                "{}",
                match crate::i18n::current() {
                    crate::i18n::Lang::Zh => format!(
                        "临时文件落盘校验失败：应为 {pos} 字节，实际 {part_size} 字节，已中止换入（目标文件未改动）"
                    ),
                    crate::i18n::Lang::En => format!(
                        "temp file verify failed: expected {pos} bytes, got {part_size}; swap aborted (target unchanged)"
                    ),
                }
            );
        }
    }

    // 3) 原子换入：放进独立 tokio::spawn 任务中执行，屏蔽外层 CancelTransfer 的硬 drop，
    //    确保 `rename(target->bak) + rename(part->target) + 回滚` 不会在半途被打断令原文件消失。
    let sftp_swap = sftp.clone();
    let part_swap = part.clone();
    let target_swap = target.to_string();
    let swap_res = tokio::spawn(async move {
        let bak = format!("{target_swap}.ishell-bak-{}", super::rand_hex(6));
        let backed_up = match sftp_swap.rename(&target_swap, &bak).await {
            Ok(()) => true,
            Err(e) if is_sftp_not_found(&e) => false,
            Err(e) => anyhow::bail!(
                "{}",
                match crate::i18n::current() {
                    crate::i18n::Lang::Zh => format!(
                        "无法确认原文件状态（备份步骤失败，非「文件不存在」）：{e}，已中止换入，原文件未改动。\
                         覆盖已有文件需要对**所在目录**有写权限（要在里面建临时文件再改名），\
                         只对文件本身可写是不够的——权限不足多半就是这个原因"
                    ),
                    crate::i18n::Lang::En => format!(
                        "could not determine original file state (backup failed, not \"not found\"): {e}; swap aborted, original unchanged"
                    ),
                }
            ),
        };
        if let Err(e) = sftp_swap.rename(&part_swap, &target_swap).await {
            let restored = backed_up && sftp_swap.rename(&bak, &target_swap).await.is_ok();
            anyhow::bail!(
                "{}",
                match (crate::i18n::current(), backed_up, restored) {
                    (crate::i18n::Lang::Zh, false, _) => format!("换入失败，原文件未改动：{e}"),
                    (crate::i18n::Lang::Zh, true, true) => format!("换入失败，已还原原文件：{e}"),
                    (crate::i18n::Lang::Zh, true, false) =>
                        format!("换入失败且未能还原，原文件备份在 {bak}：{e}"),
                    (crate::i18n::Lang::En, false, _) =>
                        format!("swap failed, original unchanged: {e}"),
                    (crate::i18n::Lang::En, true, true) =>
                        format!("swap failed, original restored: {e}"),
                    (crate::i18n::Lang::En, true, false) =>
                        format!("swap failed and not restored; original is at {bak}: {e}"),
                }
            );
        }
        if backed_up {
            let _ = sftp_swap.remove_file(&bak).await; // 换入成功：清理备份
        }
        // 原文件若不含属主写位（如 0444/0400），换入后再精确还原（perm_only_attrs 不带 size）
        if let Some(mode) = orig_perm {
            if mode & 0o200 == 0 {
                let _ = sftp_swap
                    .set_metadata(&target_swap, super::super::sftp::perm_only_attrs(mode))
                    .await;
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .map_err(|e| anyhow::anyhow!("原子换入任务异常：{e}"))?;
    swap_res?;
    Ok(())
}

/// 上传事务写的**真·SFTP** 集成测试。
///
/// 这条路径的核心承诺是「换入成功之前绝不触碰目标文件」，而它只有在一个真实 SFTP 服务器上
/// 才成立得了——rename 语义、TRUNCATE 时机、备份/还原都在服务端。纯单元测试碰不到，所以
/// 这里连一个真的 sshd。默认 `#[ignore]`（CI/开发机没有服务器时 `cargo test` 照样全绿），
/// 需要时用环境变量指定服务器再显式跑：
///
/// ```text
/// ISHELL_TEST_SSH_HOST=127.0.0.1 ISHELL_TEST_SSH_PORT=22 \
/// ISHELL_TEST_SSH_USER=me ISHELL_TEST_SSH_KEY=/path/to/id_ed25519 \
///   cargo test --  --ignored live_sftp
/// ```
#[cfg(test)]
mod live_sftp_tests {
    use super::*;

    struct TestHandler;
    impl russh::client::Handler for TestHandler {
        type Error = russh::Error;
        // 测试连的是自己指定的那台机器，指纹校验没有意义
        async fn check_server_key(
            &mut self,
            _key: &russh::keys::ssh_key::PublicKey,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    struct Env {
        sftp: Arc<russh_sftp::client::SftpSession>,
        dir: String,
        /// 持有连接句柄，drop 了通道就断；也用来跑 shell 命令（见 `exec`）
        handle: russh::client::Handle<TestHandler>,
    }

    impl Env {
        fn path(&self, name: &str) -> String {
            format!("{}/{name}", self.dir)
        }
        /// 在测试服务器上跑一条 shell 命令，返回 (退出码, stdout)。
        /// 用来验证那些「最终效果在服务器上」的东西——比如一条命令跑完之后文件的权限位。
        async fn exec(&self, cmd: &str) -> (i32, String) {
            use russh::ChannelMsg;
            let mut ch = self.handle.channel_open_session().await.expect("开通道");
            ch.exec(true, cmd).await.expect("exec");
            let mut out = Vec::new();
            let mut code = -1;
            while let Some(msg) = ch.wait().await {
                match msg {
                    ChannelMsg::Data { data } => out.extend_from_slice(&data),
                    ChannelMsg::ExitStatus { exit_status } => code = exit_status as i32,
                    _ => {}
                }
            }
            (code, String::from_utf8_lossy(&out).into_owned())
        }
        async fn read(&self, path: &str) -> Option<Vec<u8>> {
            self.sftp.read(path).await.ok()
        }
        async fn exists(&self, path: &str) -> bool {
            self.sftp.metadata(path).await.is_ok()
        }
    }

    /// 连服务器并建一个一次性工作目录；环境变量没配齐就返回 None（测试自行跳过）。
    async fn connect() -> Option<Env> {
        let host = std::env::var("ISHELL_TEST_SSH_HOST").ok()?;
        let port: u16 = std::env::var("ISHELL_TEST_SSH_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(22);
        let user = std::env::var("ISHELL_TEST_SSH_USER").ok()?;
        let key_path = std::env::var("ISHELL_TEST_SSH_KEY").ok()?;

        // 每个测试各开一条连接，9 条背靠背地打到同一台 sshd 上，偶尔会撞上 MaxStartups
        // （默认 10:30:100）被随机丢掉——那是**测试夹具**的问题，不是被测代码的。退避重试几次，
        // 免得一次无关的丢连接把整批门禁测试报成失败、白白浪费一轮排查。
        let mut handle = {
            let mut attempt = 0u32;
            loop {
                let cfg = Arc::new(russh::client::Config::default());
                match russh::client::connect(cfg, (host.as_str(), port), TestHandler).await {
                    Ok(h) => break h,
                    Err(e) if attempt < 5 => {
                        attempt += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(
                            200 * (1 << attempt.min(4)),
                        ))
                        .await;
                        eprintln!("连接测试 sshd 失败（第 {attempt} 次重试）：{e}");
                    }
                    Err(e) => panic!("连接测试 sshd 失败（已重试 5 次）：{e}"),
                }
            }
        };
        let key = russh::keys::load_secret_key(&key_path, None).expect("读取测试私钥");
        let ok = handle
            .authenticate_publickey(
                &user,
                russh::keys::PrivateKeyWithHashAlg::new(
                    Arc::new(key),
                    Some(russh::keys::HashAlg::Sha512),
                ),
            )
            .await
            .expect("公钥认证")
            .success();
        assert!(ok, "测试 sshd 公钥认证失败");

        let channel = handle.channel_open_session().await.expect("开通道");
        channel.request_subsystem(true, "sftp").await.expect("sftp");
        let sftp = Arc::new(
            russh_sftp::client::SftpSession::new(channel.into_stream())
                .await
                .expect("sftp 会话"),
        );
        let dir = format!("/tmp/ishell-upload-it-{}", super::super::rand_hex(8));
        sftp.create_dir(dir.clone()).await.expect("建测试目录");
        Some(Env { sftp, dir, handle })
    }

    fn sink() -> (crate::ssh::UiSink, std::sync::mpsc::Receiver<WorkerEvent>) {
        let (tx, rx) = std::sync::mpsc::sync_channel(64);
        let (sys_tx, _sys_rx) = tokio::sync::watch::channel(None);
        (
            crate::ssh::UiSink::new(tx, egui::Context::default(), Arc::new(sys_tx)),
            rx,
        )
    }

    /// 造一个本地临时文件，返回路径（同一测试内唯一）。
    fn local_file(tag: &str, bytes: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "ishell-upload-it-{tag}-{}",
            super::super::rand_hex(6)
        ));
        std::fs::write(&p, bytes).expect("写本地临时文件");
        p
    }

    async fn upload_one(
        env: &Env,
        lpath: &std::path::Path,
        target: &str,
        cancel: bool,
    ) -> anyhow::Result<()> {
        let (s, _rx) = sink();
        let flag = Arc::new(AtomicBool::new(cancel));
        let last = AtomicU64::new(0);
        let sz = std::fs::metadata(lpath).map(|m| m.len()).unwrap_or(0);
        let perm = env
            .sftp
            .metadata(target)
            .await
            .ok()
            .and_then(|m| m.permissions);
        upload_file_once(
            &env.sftp, lpath, target, perm, &flag, 0, 1, &s, &last, false, sz, None,
        )
        .await
    }

    macro_rules! env_or_skip {
        () => {
            match connect().await {
                Some(e) => e,
                None => {
                    eprintln!("跳过：未设置 ISHELL_TEST_SSH_* 环境变量");
                    return;
                }
            }
        };
    }

    /// **这就是那个 bug 的守门人**：上传中途失败时，远端目标文件必须分毫未动。
    ///
    /// 旧实现是 `open(目标, CREATE|WRITE|TRUNCATE)` 再流式写——目标在第一个字节写进去之前
    /// 就已经被截断成 0 字节了，此后任何失败都会把用户的文件留成空的/半截的，原内容不可
    /// 恢复。这里用「一开始就置位的 cancel」精确复现那一刻：旧代码到这里目标已经没了，
    /// 新代码连碰都没碰过它。别把这条断言删了。
    #[tokio::test]
    #[ignore = "需要真实 sshd，见模块文档"]
    async fn live_sftp_failed_upload_leaves_target_untouched() {
        let env = env_or_skip!();
        let target = env.path("precious.txt");
        let original = b"ORIGINAL CONTENT THAT MUST SURVIVE";
        crate::ssh::sftp::sftp_overwrite(&env.sftp, &target, original)
            .await
            .expect("预置原文件");

        let src = local_file("cancel", &vec![b'x'; 512 * 1024]);
        let res = upload_one(&env, &src, &target, true).await;
        assert!(res.is_err(), "取消状态下上传应当失败");

        assert_eq!(
            env.read(&target).await.as_deref(),
            Some(&original[..]),
            "上传失败后原文件被改动了——事务写被破坏"
        );
        let _ = std::fs::remove_file(&src);
    }

    /// 正常覆盖：内容替换成功，且不留下临时文件/备份文件。
    #[tokio::test]
    #[ignore = "需要真实 sshd，见模块文档"]
    async fn live_sftp_overwrite_swaps_in_and_leaves_no_litter() {
        let env = env_or_skip!();
        let target = env.path("swap.txt");
        crate::ssh::sftp::sftp_overwrite(&env.sftp, &target, b"old")
            .await
            .expect("预置原文件");

        let src = local_file("swap", b"brand new content");
        upload_one(&env, &src, &target, false).await.expect("上传");

        assert_eq!(
            env.read(&target).await.as_deref(),
            Some(&b"brand new content"[..])
        );
        assert!(
            !env.exists(&upload_part_path(&target)).await,
            "换入后不该留下 .ishell-part"
        );
        let names = env.sftp.read_dir(&env.dir).await.expect("列目录");
        for e in names {
            assert!(
                !e.file_name().contains("ishell-bak"),
                "换入成功后备份必须删掉：{}",
                e.file_name()
            );
        }
        let _ = std::fs::remove_file(&src);
    }

    /// **SETSTAT 只能带权限位**——这条测试同时钉住陷阱与修法。
    ///
    /// `FileAttributes { permissions: Some(m), ..Default::default() }` 看着像「只设权限」，
    /// 实际上 russh-sftp 的 `Default` 会把 size/uid/gid/atime/mtime 一并填成 `Some(0)`，
    /// 序列化时四个标志位全开 → 服务端先 `truncate(path, 0)` 把文件清空、再 `chown` 到 root
    /// 报 EPERM。一次「改权限」变成「清空文件 + 报权限错误」。
    ///
    /// 前半段如实记录这个行为（库哪天把 Default 改成全 None，这里会失败，那时就该来简化
    /// `perm_only_attrs`）；后半段验证 `perm_only_attrs` 干净地只改权限。
    #[tokio::test]
    #[ignore = "需要真实 sshd，见模块文档"]
    async fn live_sftp_setstat_must_carry_permissions_only() {
        let env = env_or_skip!();

        // A) 库的 Default：文件被清空（外加一个权限错误）
        let trap = env.path("setstat-trap.txt");
        crate::ssh::sftp::sftp_overwrite(&env.sftp, &trap, b"0123456789")
            .await
            .expect("预置内容");
        let res = env
            .sftp
            .set_metadata(
                trap.clone(),
                russh_sftp::protocol::FileAttributes {
                    permissions: Some(0o644),
                    ..Default::default()
                },
            )
            .await;
        let len_after = env
            .sftp
            .metadata(&trap)
            .await
            .ok()
            .and_then(|m| m.size)
            .unwrap_or(u64::MAX);
        assert!(
            res.is_err() || len_after == 0,
            "russh-sftp 的 FileAttributes::default() 似乎不再捎带 size/uid/gid 了——\
             可以去简化 sftp::perm_only_attrs 并更新它的注释"
        );

        // B) perm_only_attrs：内容分毫不动，权限确实改到位
        let good = env.path("setstat-good.txt");
        crate::ssh::sftp::sftp_overwrite(&env.sftp, &good, b"0123456789")
            .await
            .expect("预置内容");
        env.sftp
            .set_metadata(good.clone(), crate::ssh::sftp::perm_only_attrs(0o640))
            .await
            .expect("只带权限位的 SETSTAT 不该失败");
        assert_eq!(
            env.read(&good).await.as_deref(),
            Some(&b"0123456789"[..]),
            "只改权限却把内容弄没了"
        );
        assert_eq!(
            env.sftp
                .metadata(&good)
                .await
                .expect("读回")
                .permissions
                .expect("服务器应回报权限")
                & 0o777,
            0o640
        );
    }

    /// **权限守门人**：覆盖已有文件必须保住它原来的权限位。
    ///
    /// 事务写是「建新文件再 rename 顶上去」，`rename` 保留的是新文件的 mode。不专门把原权限
    /// 带过去，每覆盖一次就把远端文件重置成服务器 umask 的默认值——0755 的部署脚本变 0644
    /// 直接跑不了，0600 的配置变成全局可读。旧的直写路径不换 inode，白得这个性质；改成事务写
    /// 之后是自己接上的，接口一动就容易掉。别把这条断言删了。
    #[tokio::test]
    #[ignore = "需要真实 sshd，见模块文档"]
    async fn live_sftp_overwrite_preserves_the_target_mode() {
        let env = env_or_skip!();
        let target = env.path("deploy.sh");
        crate::ssh::sftp::sftp_overwrite(&env.sftp, &target, b"#!/bin/sh\necho old\n")
            .await
            .expect("预置脚本");
        env.sftp
            .set_metadata(target.clone(), crate::ssh::sftp::perm_only_attrs(0o755))
            .await
            .expect("置 0755");
        let before = env
            .sftp
            .metadata(&target)
            .await
            .expect("读回权限")
            .permissions
            .expect("服务器应回报权限");
        assert_eq!(
            before & 0o777,
            0o755,
            "测试前置没设上，后面的断言就没意义了"
        );

        let src = local_file("mode", b"#!/bin/sh\necho new\n");
        upload_one(&env, &src, &target, false).await.expect("上传");

        let after = env
            .sftp
            .metadata(&target)
            .await
            .expect("读回权限")
            .permissions
            .expect("服务器应回报权限");
        assert_eq!(
            after & 0o777,
            0o755,
            "覆盖上传把目标的权限位弄丢了（0755 → {:o}）——可执行脚本会就此跑不了",
            after & 0o777
        );
        assert_eq!(
            env.read(&target).await.as_deref(),
            Some(&b"#!/bin/sh\necho new\n"[..]),
            "内容也得换过去"
        );
        let _ = std::fs::remove_file(&src);
    }

    /// 目标不存在（新建）：正常写入，且不留临时文件。
    #[tokio::test]
    #[ignore = "需要真实 sshd，见模块文档"]
    async fn live_sftp_new_file_is_created() {
        let env = env_or_skip!();
        let target = env.path("fresh.txt");
        let src = local_file("fresh", b"hello");
        upload_one(&env, &src, &target, false).await.expect("上传");
        assert_eq!(env.read(&target).await.as_deref(), Some(&b"hello"[..]));
        assert!(!env.exists(&upload_part_path(&target)).await);
        let _ = std::fs::remove_file(&src);
    }

    /// 目标是**目录**：必须直接拒绝，且那个目录连同里面的内容都不能被动。
    ///
    /// 旧的直写路径在 open 时会自然失败；事务写若不显式挡住，rename 会把整个目录挪到
    /// .bak、再把文件放进原位——数据虽然还在备份里，但用户的目录已经被换成了文件。
    #[tokio::test]
    #[ignore = "需要真实 sshd，见模块文档"]
    async fn live_sftp_refuses_to_replace_a_directory() {
        let env = env_or_skip!();
        let target = env.path("adir");
        env.sftp.create_dir(target.clone()).await.expect("建目录");
        let inside = format!("{target}/keepme.txt");
        crate::ssh::sftp::sftp_overwrite(&env.sftp, &inside, b"keep")
            .await
            .expect("目录里放个文件");

        let err = resolve_upload_target(&env.sftp, &target)
            .await
            .expect_err("目标是目录时必须报错");
        assert!(
            format!("{err}").contains("目录") || format!("{err}").contains("directory"),
            "错误信息应说明目标是目录：{err}"
        );
        assert!(
            env.sftp.metadata(&target).await.expect("目录还在").is_dir(),
            "目录被换掉了"
        );
        assert_eq!(env.read(&inside).await.as_deref(), Some(&b"keep"[..]));
    }

    /// 目标是**符号链接**：写穿到链接指向的真实文件，链接本身仍然是链接。
    ///
    /// 旧的直写路径是 open 链接 → 改的是目标文件。事务写若不先解析链接，rename 会把链接
    /// 本身换成一个普通文件，语义就变了。
    #[tokio::test]
    #[ignore = "需要真实 sshd，见模块文档"]
    async fn live_sftp_writes_through_a_symlink() {
        let env = env_or_skip!();
        let real = env.path("real.txt");
        let link = env.path("link.txt");
        crate::ssh::sftp::sftp_overwrite(&env.sftp, &real, b"old real")
            .await
            .expect("预置真实文件");
        // russh-sftp 的 `symlink(path, target)` 到底哪个是链接、哪个是被指向者，各服务端
        // 实现历来有分歧（OpenSSH 的 SSH_FXP_SYMLINK 当年就把两个字段发反了）。这里不猜：
        // 两种顺序各试一次，谁真的在 `link` 处造出了符号链接就用谁。
        let mut made = env.sftp.symlink(link.clone(), real.clone()).await.is_ok()
            && env
                .sftp
                .symlink_metadata(&link)
                .await
                .map(|m| m.is_symlink())
                .unwrap_or(false);
        if !made {
            let _ = env.sftp.remove_file(&link).await;
            made = env.sftp.symlink(real.clone(), link.clone()).await.is_ok()
                && env
                    .sftp
                    .symlink_metadata(&link)
                    .await
                    .map(|m| m.is_symlink())
                    .unwrap_or(false);
        }
        assert!(made, "两种参数顺序都没能建出符号链接，测试环境有问题");

        let (target, _perm) = resolve_upload_target(&env.sftp, &link)
            .await
            .expect("解析链接");
        let src = local_file("link", b"new real");
        upload_one(&env, &src, &target, false).await.expect("上传");

        assert_eq!(
            env.read(&real).await.as_deref(),
            Some(&b"new real"[..]),
            "应当写穿到链接指向的真实文件"
        );
        assert!(
            env.sftp
                .symlink_metadata(&link)
                .await
                .expect("链接还在")
                .is_symlink(),
            "链接本身被换成普通文件了"
        );
        let _ = std::fs::remove_file(&src);
    }

    /// **authorized_keys 权限的真·行为门禁**（对应提交 41ce50c）。
    ///
    /// 既有的 `untrust_cmd_tests` 只断言命令**文本**里 `chmod 600` 排在 `mv` 前面——那挡得住
    /// 「有人把 chmod 删了」，挡不住「命令看着对、跑完服务器上却是 0644」。这条直接在真 sshd
    /// 上跑一遍那条命令，然后 stat 结果。
    ///
    /// 背景：`> tmp` 由 shell 按 umask 建文件，`mv` 同目录内就是 `rename(2)`、**保留 tmp 的
    /// mode**。少了换入前那步 chmod，每撤销一次临时信任就把用户的 authorized_keys 放宽一次：
    /// umask 022 → 0644（本该私有的文件变全局可读），umask 002 → 0664（group 可写）→
    /// sshd 的 StrictModes 拒绝该账号的**全部**公钥认证，等于把人锁在门外。
    #[tokio::test]
    #[ignore = "需要真实 sshd，见模块文档"]
    async fn live_sftp_untrust_keeps_authorized_keys_at_600() {
        use super::super::direct::untrust_cmd;

        let env = env_or_skip!();
        let ak = env.path("authorized_keys");
        let marker = "ishell-relay-testmarker";
        // 两行：一行是我们要撤销的临时公钥（带 marker），一行是用户自己的、必须留下
        let content = format!("ssh-ed25519 AAAAuser userkey\nssh-ed25519 AAAAtmp {marker}\n");
        crate::ssh::sftp::sftp_overwrite(&env.sftp, &ak, content.as_bytes())
            .await
            .expect("预置 authorized_keys");
        env.sftp
            .set_metadata(ak.clone(), crate::ssh::sftp::perm_only_attrs(0o600))
            .await
            .expect("置 0600");

        let cmd = untrust_cmd(
            marker,
            &ak,
            &format!("{ak}.ishell_tmp.test"),
            &env.path(".ishell-relay.lock"),
        );
        let (_code, _) = env.exec(&cmd).await;

        // 1) 内容：marker 那行没了，用户自己那行还在
        let after = String::from_utf8_lossy(&env.read(&ak).await.expect("读回")).into_owned();
        assert!(!after.contains(marker), "临时公钥那行没删掉：{after:?}");
        assert!(
            after.contains("userkey"),
            "把用户自己的公钥也删了：{after:?}"
        );

        // 2) 权限：必须还是 0600
        let (_, mode) = env.exec(&format!("stat -c %a {ak}")).await;
        assert_eq!(
            mode.trim(),
            "600",
            "撤销临时信任把 authorized_keys 的权限放宽成了 {}——umask 002 的机器上这会让 \
             sshd 的 StrictModes 拒绝该账号的全部公钥认证",
            mode.trim()
        );

        // 3) 不留临时文件
        let (code, _) = env.exec(&format!("test -e {ak}.ishell_tmp.test")).await;
        assert_ne!(code, 0, "临时文件没清理干净");
    }

    /// `plan_copy_move` 的真·SFTP 行为：「目标在不在」判错了，「跳过 / 重命名」就全是空话。
    ///
    /// 被测函数住在 `util.rs`，但活的 SFTP 夹具在这个模块里，就近放这儿。
    #[tokio::test]
    #[ignore = "需要真实 sshd，见模块文档"]
    async fn live_sftp_copy_move_plan_respects_policy() {
        use super::super::util::{plan_copy_move, CopyDest};
        use crate::proto::ConflictPolicy as P;

        let env = env_or_skip!();
        let dst = env.path("dst");
        env.sftp.create_dir(dst.clone()).await.expect("建目标目录");
        crate::ssh::sftp::sftp_overwrite(&env.sftp, &format!("{dst}/a.txt"), b"OLD")
            .await
            .expect("预置冲突项");
        let srcs = vec![env.path("a.txt"), env.path("b.txt")];
        for src in &srcs {
            crate::ssh::sftp::sftp_overwrite(&env.sftp, src, b"NEW")
                .await
                .expect("预置源文件");
        }

        // 覆盖：一次探测都不做，全部照常移入——默认值的行为一个字都不能变
        let p = plan_copy_move(&env.sftp, &srcs, &dst, P::Overwrite)
            .await
            .expect("覆盖策略不该失败");
        assert_eq!(
            p,
            vec![
                (srcs[0].clone(), CopyDest::Into),
                (srcs[1].clone(), CopyDest::Into)
            ]
        );

        // 跳过：冲突的那项跳过，不冲突的照做
        let p = plan_copy_move(&env.sftp, &srcs, &dst, P::Skip)
            .await
            .expect("跳过策略");
        assert_eq!(p[0].1, CopyDest::Skip, "目标已存在的项应当跳过");
        assert_eq!(p[1].1, CopyDest::Into, "目标不存在的项应当照常");

        // 重命名：冲突的换个不冲突的名字，且那个新名字确实还没被占
        let p = plan_copy_move(&env.sftp, &srcs, &dst, P::Rename)
            .await
            .expect("重命名策略");
        match &p[0].1 {
            CopyDest::Renamed(n) => {
                assert_eq!(n, "a (1).txt");
                assert!(
                    !env.exists(&format!("{dst}/{n}")).await,
                    "换出来的名字必须是没被占的"
                );
            }
            other => panic!("目标已存在的项应当换名，实际是 {other:?}"),
        }
        assert_eq!(p[1].1, CopyDest::Into);
    }

    /// 重试续传：临时文件里已有前缀时，第二次尝试只补剩下的，最终内容完整。
    #[tokio::test]
    #[ignore = "需要真实 sshd，见模块文档"]
    async fn live_sftp_resume_completes_the_file() {
        let env = env_or_skip!();
        let target = env.path("resume.bin");
        let content: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let src = local_file("resume", &content);
        let meta = std::fs::metadata(&src).expect("本地元数据");
        let sz = meta.len();
        let mtime = meta.modified().ok();

        // 预置一个「已传了一半」的分段文件
        let part = upload_part_path(&target);
        crate::ssh::sftp::sftp_overwrite(&env.sftp, &part, &content[..120_000])
            .await
            .expect("预置半截分段");

        let (s, _rx) = sink();
        let flag = Arc::new(AtomicBool::new(false));
        let last = AtomicU64::new(0);
        upload_file_once(
            &env.sftp, &src, &target, None, &flag, 0, 1, &s, &last, true, sz, mtime,
        )
        .await
        .expect("续传上传");

        assert_eq!(
            env.read(&target).await.as_deref(),
            Some(&content[..]),
            "续传拼出来的内容与源文件不一致"
        );
        assert!(!env.exists(&part).await, "换入后分段文件应当已被 rename 走");
        let _ = std::fs::remove_file(&src);
    }

    /// 在只读目录里用**编辑器保存**（`WriteFile`）写 `config.yaml`：`existing` 为原文件的
    /// 权限位（None = 不存在）。返回 (保存结果事件, ⚠ 提示, 之后的内容, 之后的权限位, 目录列表)。
    async fn editor_save_into_read_only_dir(
        env: &Env,
        existing: Option<u32>,
    ) -> (Option<WorkerEvent>, Vec<String>, Option<Vec<u8>>, String, String) {
        let dir = env.path("locked");
        let target = format!("{dir}/config.yaml");
        env.sftp.create_dir(dir.clone()).await.expect("建目录");
        if let Some(mode) = existing {
            crate::ssh::sftp::sftp_overwrite(
                &env.sftp,
                &target,
                b"ORIGINAL CONTENT, LONGER THAN THE NEW ONE",
            )
            .await
            .expect("预置原文件");
            env.exec(&format!("chmod {mode:o} '{target}'")).await;
        }
        env.exec(&format!("chmod 555 '{dir}'")).await;

        let (s, rx) = sink();
        crate::ssh::sftp::handle_fs_op(
            &env.sftp,
            crate::proto::UiCommand::WriteFile {
                id: 7,
                path: target.clone(),
                content: "REPLACEMENT".into(),
                encoding: "UTF-8".into(),
                eol: crate::proto::Eol::Lf,
                expect_mtime: 0,
                force: true,
            },
            &s,
        )
        .await;

        let mode = env.exec(&format!("stat -c %a '{target}' 2>/dev/null")).await.1;
        env.exec(&format!("chmod 755 '{dir}'")).await; // 让清理能删掉
        let listing = env.exec(&format!("ls -A '{dir}'")).await.1;
        let mut result = None;
        let mut notices = Vec::new();
        for e in rx.try_iter() {
            match e {
                WorkerEvent::Status(t) if t.starts_with('⚠') => notices.push(t),
                WorkerEvent::FileSaved { .. } | WorkerEvent::FileSaveFailed { .. } => {
                    result = Some(e)
                }
                _ => {}
            }
        }
        (
            result,
            notices,
            env.read(&target).await,
            mode.trim().to_string(),
            listing.trim().to_string(),
        )
    }

    /// 目录不可写、文件可写：编辑器保存退化成原地覆盖写——内容对（新内容更短，尾巴要截掉）、
    /// 权限位不变、不留临时文件、带「非原子」标记和 ⚠ 提示。
    #[tokio::test]
    #[ignore = "需要真实 sshd，见模块文档"]
    async fn live_sftp_editor_save_in_read_only_dir_writes_in_place() {
        let env = env_or_skip!();
        let (result, notices, content, mode, listing) =
            editor_save_into_read_only_dir(&env, Some(0o640)).await;
        assert!(
            matches!(result, Some(WorkerEvent::FileSaved { in_place: true, size: 11, .. })),
            "应当报「已保存（原地覆盖）」：{result:?}"
        );
        assert_eq!(content.as_deref(), Some(&b"REPLACEMENT"[..]));
        assert_eq!(mode, "640", "原地写不该改权限位");
        assert_eq!(listing, "config.yaml", "留下了临时文件");
        assert_eq!(notices.len(), 1, "提示：{notices:?}");
    }

    /// 钉子不是门禁（只读文件带不带 truncate 都打不开）：目录和文件都不可写时保存失败，
    /// 原文件分毫未动。
    #[tokio::test]
    #[ignore = "需要真实 sshd，见模块文档"]
    async fn live_sftp_editor_save_read_only_file_stays_intact() {
        let env = env_or_skip!();
        let (result, notices, content, _, listing) =
            editor_save_into_read_only_dir(&env, Some(0o444)).await;
        assert!(matches!(result, Some(WorkerEvent::FileSaveFailed { .. })), "{result:?}");
        assert_eq!(
            content.as_deref(),
            Some(&b"ORIGINAL CONTENT, LONGER THAN THE NEW ONE"[..])
        );
        assert_eq!(listing, "config.yaml");
        assert!(notices.is_empty());
    }

    /// 钉子不是门禁：目录不可写时新建文件照旧失败，什么都不留下。
    #[tokio::test]
    #[ignore = "需要真实 sshd，见模块文档"]
    async fn live_sftp_editor_save_new_file_in_read_only_dir_fails() {
        let env = env_or_skip!();
        let (result, _, content, _, listing) = editor_save_into_read_only_dir(&env, None).await;
        assert!(matches!(result, Some(WorkerEvent::FileSaveFailed { .. })), "{result:?}");
        assert_eq!(content, None);
        assert_eq!(listing, "");
    }
}
