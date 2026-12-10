//! 本机文件系统操作：把 SSH worker 那套 SFTP 文件命令（列目录/读写/增删改/复制移动）复刻到
//! 本地文件系统，产出与 SFTP 侧**完全相同**的 `WorkerEvent`。文件面板、编辑器、看图/文档查看器
//! 因此对本机会话零改动地工作——它们只认协议事件，不关心字节来自 SFTP 还是本地 FS。
//!
//! 与 SSH 侧的差异都源于「本地」：无会话级重连（失败一律 `retryable:false`）；写文件不需要
//! SFTP 那套「SETSTAT 截断」的防御，本地 `rename` 天然原子；`"."` 解析到本机家目录而非进程 cwd。

use std::path::{Path, PathBuf};

use crate::proto::{ConflictPolicy, Eol, FileEntry, UiCommand, WorkerEvent};
use crate::ssh::UiSink;
use crate::textcodec::decode_text;

/// 本机文件命令的统一入口：worker 把非终端类命令都交给它。能处理的就地执行并回报事件，
/// 其余（传输/端口转发/进程/PDF 等尚不支持的）静默忽略。
pub(super) async fn handle(cmd: UiCommand, sink: &UiSink) {
    match cmd {
        UiCommand::ListDir { path, gen } => list_dir_event(&path, gen, sink).await,
        UiCommand::ReadFile {
            id,
            path,
            force,
            encoding,
        } => read_file(&path, force, encoding.as_deref(), id, sink).await,
        UiCommand::WriteFile {
            id,
            path,
            content,
            encoding,
            eol,
            expect_mtime,
            force,
        } => {
            write_file(
                id,
                &path,
                content,
                &encoding,
                eol,
                expect_mtime,
                force,
                sink,
            )
            .await
        }
        UiCommand::ReadImage { path } => read_image(&path, sink).await,
        UiCommand::ReadDoc { id, path } => read_doc(id, &path, sink).await,
        UiCommand::TailFile { path, offset } => tail_file(&path, offset, sink).await,
        UiCommand::Mkdir(path) => mkdir(&path, sink).await,
        UiCommand::CreateFile(path) => create_file(&path, sink).await,
        UiCommand::Chmod { path, mode } => chmod(&path, mode, sink).await,
        UiCommand::Rename { from, to } => rename(&from, &to, sink).await,
        UiCommand::DeleteMany { paths } => delete_many(paths, sink).await,
        UiCommand::CopyMove {
            srcs,
            dest_dir,
            do_move,
            policy,
        } => copy_move(srcs, &dest_dir, do_move, policy, sink).await,
        // 系统监控侧栏的进程详情 / 结束进程：本机直接读 /proc、本机 kill。
        UiCommand::ProcDetail(pid) => super::sys::proc_detail(pid, sink).await,
        UiCommand::KillProc(pid) => super::sys::kill_proc(pid, sink).await,
        // 「下载/上传」对本机会话没有意义（源和目标是同一个文件系统，复制粘贴就够了），
        // 但 UI 侧的右键菜单并没有按会话类型隐藏这两项。默默吞掉会让传输面板留下一条
        // 永远停在 0% 的记录，而 `file_actions` 的去重又会对之后每次重试回答「已在下载中」
        // ——这条记录再也清不掉。所以必须明确回一个失败，让它正常收尾。
        UiCommand::Download { id, .. } | UiCommand::Upload { id, .. } => {
            sink.send(WorkerEvent::TransferDone {
                id,
                ok: false,
                skipped: false,
                message: crate::i18n::tr(
                    "本机会话无需传输：请直接用复制/粘贴",
                    "Local session needs no transfer: use copy/paste instead",
                )
                .into(),
                refresh_dir: None,
            });
        }
        UiCommand::PdfInfo { id, .. } => {
            sink.send(WorkerEvent::FileLoadFailed {
                id,
                message: crate::i18n::tr(
                    "本机会话暂不支持内置 PDF 预览",
                    "Built-in PDF preview is not supported in local sessions",
                )
                .into(),
            });
        }
        UiCommand::PdfPage { path, page, .. } => {
            sink.send(WorkerEvent::PdfPage {
                path,
                page,
                data: Vec::new(),
            });
        }
        UiCommand::PdfSearch { path, query, .. } => {
            sink.send(WorkerEvent::PdfSearch {
                path,
                query,
                hits: Vec::new(),
                message: Some(
                    crate::i18n::tr(
                        "本机会话暂不支持 PDF 搜索",
                        "PDF search is not supported in local sessions",
                    )
                    .into(),
                ),
            });
        }
        UiCommand::UploadFromMcp { id, .. } | UiCommand::RelayWriteFile { id, .. } => {
            sink.send(WorkerEvent::TransferDone {
                id,
                ok: false,
                skipped: false,
                message: crate::i18n::tr(
                    "本机会话不支持此远端传输操作",
                    "Remote transfer operation is not supported in local sessions",
                )
                .into(),
                refresh_dir: None,
            });
        }
        UiCommand::DownloadToMcp {
            id,
            download_sink,
            ..
        } => {
            let msg: String = crate::i18n::tr(
                "本机会话不支持远端流式下载",
                "Remote stream download is not supported in local sessions",
            )
            .into();
            let _ = download_sink.send(Err(msg.clone()));
            sink.send(WorkerEvent::TransferDone {
                id,
                ok: false,
                skipped: false,
                message: msg,
                refresh_dir: None,
            });
        }
        UiCommand::RelayReadFile { id, .. } => {
            let msg: String = crate::i18n::tr(
                "本机会话不支持跨会话中转读取",
                "Relay read is not supported in local sessions",
            )
            .into();
            sink.send(WorkerEvent::RelaySourceResult {
                id,
                result: Err(msg.clone()),
            });
            sink.send(WorkerEvent::TransferDone {
                id,
                ok: false,
                skipped: false,
                message: msg,
                refresh_dir: None,
            });
        }
        UiCommand::TrustTempKey { op_id, .. } => {
            sink.send(WorkerEvent::TempKeyTrusted {
                op_id,
                ok: false,
                message: crate::i18n::tr(
                    "本机会话不支持临时 SSH 公钥信任",
                    "Temporary SSH key trust is not supported in local sessions",
                )
                .into(),
            });
        }
        UiCommand::UntrustTempKey { op_id, .. } => {
            sink.send(WorkerEvent::TempKeyUntrusted {
                op_id,
                ok: true,
                message: String::new(),
            });
        }
        UiCommand::DirectRelayCopy { op_id, .. } => {
            sink.send(WorkerEvent::DirectRelayDone {
                op_id,
                ok: false,
                message: crate::i18n::tr(
                    "本机会话不支持直连拷贝",
                    "Direct copy is not supported in local sessions",
                )
                .into(),
            });
        }
        UiCommand::DirectTransfer(spec) => {
            sink.send(WorkerEvent::TransferDone {
                id: spec.id,
                ok: false,
                skipped: false,
                message: crate::i18n::tr(
                    "本机会话不支持跨机直传",
                    "Direct transfer is not supported in local sessions",
                )
                .into(),
                refresh_dir: None,
            });
        }
        UiCommand::AddForward(spec) => {
            sink.send(WorkerEvent::ForwardStatus {
                id: spec.id,
                ok: false,
                message: crate::i18n::tr(
                    "本机会话不支持 SSH 端口转发",
                    "SSH port forwarding is not supported in local sessions",
                )
                .into(),
            });
        }
        // 其余控制类命令（如 CancelTransfer/RemoveForward/KbdResponse 等）：本机会话不适用，忽略。
        _ => {}
    }
}

// ————————————————————————— 列目录 —————————————————————————

async fn list_dir_event(path: &str, gen: u64, sink: &UiSink) {
    match list_dir(path).await {
        Ok((canon, entries)) => sink.send(WorkerEvent::DirListing {
            req_path: Some(path.to_string()),
            path: canon,
            entries,
            gen,
        }),
        Err(e) => sink.send(WorkerEvent::DirListFailed {
            path: path.to_string(),
            message: match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!("读取目录失败：{e}"),
                crate::i18n::Lang::En => format!("List dir failed: {e}"),
            },
            // 本地无会话级重连概念，路径错误一律不可重试。
            retryable: false,
        }),
    }
}

/// 读取本地目录，返回（规范化后的绝对路径, 条目列表）。目录在前、按名排序（与 SFTP 侧一致）。
async fn list_dir(path: &str) -> std::io::Result<(String, Vec<FileEntry>)> {
    // 初始化时文件面板发的是 "."，本地应解析到**家目录**（而非进程 cwd）——与 SFTP 把 "." 解析
    // 到远端家目录的行为对齐。其余路径来自 UI，均为规范化后的绝对路径。
    let target = resolve_dir(path);
    let canon = tokio::fs::canonicalize(&target)
        .await
        .map(|p| strip_win_verbatim(&p))
        .unwrap_or_else(|_| strip_win_verbatim(&target));

    let mut rd = tokio::fs::read_dir(&canon).await?;
    let mut entries = Vec::new();
    while let Some(item) = rd.next_entry().await? {
        let name = item.file_name().to_string_lossy().into_owned();
        // DirEntry::metadata() 是 lstat 语义（不跟随符号链接），故能据类型判 is_link；
        // 链接的真实目标/类型下面用 stat（跟随）二次解析。取不到元数据的条目跳过（如竞态删除）。
        let Ok(meta) = item.metadata().await else {
            continue;
        };
        let is_link = meta.file_type().is_symlink();
        let (perm, owner) = perm_owner(&meta);
        entries.push(FileEntry {
            name,
            is_dir: meta.is_dir(),
            is_link,
            size: meta.len(),
            mtime: mtime_secs(&meta),
            perm,
            owner,
            link_target: None,
            link_dir: false,
        });
    }
    resolve_symlinks(&canon, &mut entries).await;
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok((canon, entries))
}

/// 跟随解析目录中的符号链接：填「规范目标路径」「目标是否目录」「文件型链接的目标大小」。
/// 本地 stat 很快，顺序解析即可；仍设一个上限，避免病态目录（海量链接）拖慢列目录。
async fn resolve_symlinks(dir: &str, entries: &mut [FileEntry]) {
    const MAX_LINKS: usize = 4096;
    let base = PathBuf::from(dir);
    let mut done = 0usize;
    for e in entries.iter_mut() {
        if !e.is_link {
            continue;
        }
        if done >= MAX_LINKS {
            break;
        }
        done += 1;
        let full = base.join(&e.name);
        // stat（跟随）成功才算「已解析」；断链则 target 留 None（UI 标红）。
        if let Ok(m) = tokio::fs::metadata(&full).await {
            e.link_dir = m.is_dir();
            if !m.is_dir() {
                e.size = m.len(); // lstat 给的是链接自身长度，对用户无意义 → 换成目标大小
            }
            e.link_target = match tokio::fs::canonicalize(&full).await {
                Ok(p) => Some(strip_win_verbatim(&p)),
                Err(_) => tokio::fs::read_link(&full)
                    .await
                    .ok()
                    .map(|p| strip_win_verbatim(&p)),
            };
        }
    }
}

// ————————————————————————— 读文件（编辑器打开） —————————————————————————

async fn read_file(path: &str, force: bool, encoding: Option<&str>, id: u64, sink: &UiSink) {
    use tokio::io::AsyncReadExt;
    let limit = if force {
        crate::limits::FILE_HARD_LIMIT as usize
    } else {
        crate::limits::FILE_SOFT_LIMIT as usize
    };
    let meta = match tokio::fs::metadata(path).await {
        Ok(m) => {
            if !m.is_file() {
                sink.send(WorkerEvent::FileLoadFailed {
                    id,
                    message: crate::i18n::tr("非普通文件，无法打开", "Not a regular file").into(),
                });
                return;
            }
            Some(m)
        }
        Err(_) => None,
    };
    let total = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let file_mtime = meta.as_ref().map(|m| mtime_secs(m) as u32).unwrap_or(0);
    sink.send(WorkerEvent::FileLoadProgress { id, done: 0, total });

    // 这段文案 GUI 编辑器与 MCP 调用方都会看到（非 force 下只在「读取途中文件长过软上限」时
    // 出现，预检超限走 FileTooLarge），所以不提任何一方的专有操作（MCP 的 force=true 参数
    // GUI 用户看不懂）；MCP 那边的逃生通道由 session_events 的 FileTooLarge 分支单独给出。
    // 上限一律从 limits 算，改限额时文案不会漂。
    let too_large = || {
        let mb = |b: u64| b / 1024 / 1024;
        let (soft, hard) = (
            mb(crate::limits::FILE_SOFT_LIMIT),
            mb(crate::limits::FILE_HARD_LIMIT),
        );
        match (crate::i18n::current(), force) {
            (crate::i18n::Lang::Zh, true) => format!("文件过大（>{hard}MB，已达强制读取的上限）"),
            (crate::i18n::Lang::Zh, false) => {
                format!("文件过大（>{soft}MB，强制读取时上限可放宽到 {hard}MB）")
            }
            (crate::i18n::Lang::En, true) => {
                format!("File too large (>{hard}MB, the hard limit even when forced)")
            }
            (crate::i18n::Lang::En, false) => {
                format!("File too large (>{soft}MB; forcing raises the limit to {hard}MB)")
            }
        }
    };
    if total > limit as u64 {
        // 非 force 超软限：列表里的旧大小可能过时，交 UI 弹确认可强制打开；force 仍超才真失败。
        if !force {
            sink.send(WorkerEvent::FileTooLarge {
                id,
                path: path.to_string(),
                size: total,
            });
        } else {
            sink.send(WorkerEvent::FileLoadFailed {
                id,
                message: too_large(),
            });
        }
        return;
    }

    // 分块读入内存并硬性限幅（不能只靠开始前那次 size 检查——文件可能在读取期间增长）。
    let res: std::io::Result<Result<Vec<u8>, ()>> = async {
        let mut f = tokio::fs::File::open(path).await?;
        let mut data: Vec<u8> =
            Vec::with_capacity((total as usize).min(limit).min(16 * 1024 * 1024));
        let mut buf = vec![0u8; 128 * 1024];
        let mut last = 0usize;
        loop {
            let n = f.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            data.extend_from_slice(&buf[..n]);
            if data.len() > limit {
                return Ok(Err(())); // 超限标记，外层转「过大」文案
            }
            if data.len() - last >= 256 * 1024 {
                last = data.len();
                sink.send(WorkerEvent::FileLoadProgress {
                    id,
                    done: data.len() as u64,
                    total: total.max(data.len() as u64),
                });
            }
        }
        Ok(Ok(data))
    }
    .await;

    match res {
        Ok(Ok(data)) => {
            let is_utf16 = data.starts_with(&[0xFF, 0xFE])
                || data.starts_with(&[0xFE, 0xFF])
                || encoding.is_some_and(|e| {
                    e.eq_ignore_ascii_case("UTF-16LE")
                        || e.eq_ignore_ascii_case("UTF-16BE")
                        || e.eq_ignore_ascii_case("UTF-16")
                });
            if !force && !is_utf16 && data.iter().take(8000).any(|b| *b == 0) {
                sink.send(WorkerEvent::FileLoadFailed {
                    id,
                    message: crate::i18n::tr("非文本文件，无法以文本方式打开", "Not a text file")
                        .into(),
                });
                return;
            }
            let size = data.len() as u64;
            let (decoded, encoding, lossy) = match encoding {
                Some(enc) => crate::textcodec::decode_as(&data, enc),
                None => decode_text(&data),
            };
            let (content, eol) = crate::textcodec::split_eol(decoded);
            sink.send(WorkerEvent::FileOpened {
                id,
                path: path.to_string(),
                content,
                encoding,
                eol,
                mtime: file_mtime,
                size,
                lossy,
            });
        }
        Ok(Err(())) => sink.send(WorkerEvent::FileLoadFailed {
            id,
            message: too_large(),
        }),
        Err(e) => sink.send(WorkerEvent::FileLoadFailed {
            id,
            message: match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!("打开失败：{e}"),
                crate::i18n::Lang::En => format!("Open failed: {e}"),
            },
        }),
    }
}

// ————————————————————————— 写文件（编辑器保存） —————————————————————————

#[allow(clippy::too_many_arguments)]
async fn write_file(
    id: u64,
    path: &str,
    content: String,
    encoding: &str,
    eol: Eol,
    expect_mtime: u32,
    force: bool,
    sink: &UiSink,
) {
    // 外部改动检测：非 force 且打开时记过 mtime，若当前 mtime 不同则拒绝写、回报冲突。
    if !force && expect_mtime != 0 {
        let cur = tokio::fs::metadata(path)
            .await
            .ok()
            .map(|m| mtime_secs(&m) as u32)
            .unwrap_or(0);
        if cur != 0 && cur != expect_mtime {
            sink.send(WorkerEvent::FileSaveConflict {
                id,
                path: path.to_string(),
            });
            return;
        }
    }

    // 内部统一 LF → 按原文件行尾还原；再按原编码编码，避免破坏非 UTF-8 文件 / 改动行尾。
    // 目标编码表示不了的字符：不写（见 encode_for_save）。
    let bytes = match crate::textcodec::encode_for_save(content, eol, encoding) {
        Ok(b) => b,
        Err(message) => {
            sink.send(WorkerEvent::FileSaveFailed {
                id,
                path: path.to_string(),
                message,
            });
            return;
        }
    };

    let total = bytes.len() as u64;
    sink.send(WorkerEvent::FileSaveProgress {
        path: path.to_string(),
        done: 0,
        total,
    });
    // 与远端 write_file 对齐：父目录缺失时自动创建（copy 家族的工具描述承诺过「所在目录
    // 不存在会自动创建」）。best-effort：已存在是零成本 Ok，真正的权限问题会在随后的写入
    // 以清晰错误暴露。
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
    }
    // 目录不可写（临时文件建不出来）而文件本身可写：退化成原地覆盖写并提示。
    let outcome = match atomic_write(path, &bytes).await {
        Ok(()) => Ok(false),
        Err(SaveError::TmpDenied(denied)) => match write_in_place(path, &bytes).await {
            Ok(()) => Ok(true),
            Err((false, _)) => Err(denied.to_string()),
            Err((true, e)) => Err(match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!(
                    "目录不可写，改为直接覆盖写入时失败：{e}。文件可能只写了一部分；\
                     编辑器里的内容是完整的，请重新保存"
                ),
                crate::i18n::Lang::En => format!(
                    "directory not writable; writing in place failed: {e}. The file may be \
                     incomplete; the editor still has the full content — save again"
                ),
            }),
        },
        Err(SaveError::Other(e)) => Err(e.to_string()),
    };
    match outcome {
        Ok(in_place) => {
            if in_place {
                sink.send(WorkerEvent::Status(crate::ssh::in_place_notice(path)));
            }
            sink.send(WorkerEvent::FileSaveProgress {
                path: path.to_string(),
                done: total,
                total,
            });
            let nm = tokio::fs::metadata(path)
                .await
                .ok()
                .map(|m| mtime_secs(&m) as u32)
                .unwrap_or(0);
            sink.send(WorkerEvent::FileSaved {
                id,
                path: path.to_string(),
                mtime: nm,
                size: total,
                in_place,
            });
        }
        Err(e) => sink.send(WorkerEvent::FileSaveFailed {
            id,
            path: path.to_string(),
            message: match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!("保存失败：{e}"),
                crate::i18n::Lang::En => format!("Save failed: {e}"),
            },
        }),
    }
}

/// 本地事务性保存：写同目录临时文件 → 继承原文件权限 → `rename` 原子换入。本地 `rename`
/// 在同一文件系统上原子，无需 SFTP 那套换入前后复验（那是防个别服务器 SETSTAT 截断的）。
/// 目标是符号链接时解析到真实目标后替换（链接语义保留）。
async fn atomic_write(path: &str, data: &[u8]) -> Result<(), SaveError> {
    // 符号链接 → 写到真实目标上（链接不变）；断链/普通文件就地写。
    let target: PathBuf = match tokio::fs::symlink_metadata(path).await {
        Ok(m) if m.file_type().is_symlink() => tokio::fs::canonicalize(path)
            .await
            .unwrap_or_else(|_| PathBuf::from(path)),
        _ => PathBuf::from(path),
    };
    let parent = target
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let orig_perm = tokio::fs::metadata(&target)
        .await
        .ok()
        .map(|m| m.permissions());

    // 短临时文件名：避免目标文件名长达 235–255 字节时拼接原名触发 ENAMETOOLONG。
    let tmp = parent.join(format!(
        ".ishell-tmp-{}-{}",
        std::process::id(),
        rand_suffix()
    ));
    // 权限必须在**写入内容之前**落好：`fs::write` 建出来的是 0666 & umask（通常 0644），
    // 先写后 chmod 会让一个 0600 文件的明文有一段时间是全局可读的；且直接通过刚打开的句柄写入，
    // 这样保存用户自有只读文件（0444/0400）时不会在二次 open 时报 EACCES。
    let mut f = match create_with_perm(&tmp, orig_perm.clone()).await {
        Ok(f) => f,
        Err(e) => {
            return Err(if e.kind() == std::io::ErrorKind::PermissionDenied {
                SaveError::TmpDenied(e)
            } else {
                SaveError::Other(e)
            });
        }
    };
    {
        use tokio::io::AsyncWriteExt;
        if let Err(e) = f.write_all(data).await {
            drop(f);
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(SaveError::Other(e));
        }
        if let Err(e) = f.flush().await {
            drop(f);
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(SaveError::Other(e));
        }
        if let Err(e) = f.sync_all().await {
            drop(f);
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(SaveError::Other(e));
        }
    }
    drop(f);
    // Unix 上换入前就设好权限（0600 文件一毫秒都不会放宽）；Windows 上设只读属性会阻止
    // rename 与失败时的 remove_file，故放到 rename 之后应用。
    #[cfg(unix)]
    if let Some(perm) = orig_perm {
        if let Err(e) = tokio::fs::set_permissions(&tmp, perm).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(SaveError::Other(e));
        }
    }
    if let Err(e) = tokio::fs::rename(&tmp, &target).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(SaveError::Other(e));
    }
    #[cfg(not(unix))]
    if let Some(perm) = orig_perm {
        let _ = tokio::fs::set_permissions(&target, perm).await;
    }
    Ok(())
}

enum SaveError {
    /// 临时文件在创建这一步就被拒绝（所在目录不可写）。原文件分毫未动。
    TmpDenied(std::io::Error),
    Other(std::io::Error),
}

/// 目录不可写、事务写做不了时的退化：直接覆盖写**已存在**的普通文件。不是原子的。
/// 失败时返回 `(是否已经动过原文件, 错误)`。
///
/// 不带 truncate 打开，写完再 `set_len`：中途失败时文件里是新内容的前半段接旧内容的尾巴，
/// 而不是一个空文件。权限、属主、硬链接天然保留。
async fn write_in_place(path: &str, data: &[u8]) -> Result<(), (bool, std::io::Error)> {
    use tokio::io::AsyncWriteExt;
    // 跟随符号链接；目标不存在（新建）或不是普通文件时不退化
    match tokio::fs::metadata(path).await {
        Ok(m) if m.is_file() => {}
        Ok(_) => return Err((false, std::io::ErrorKind::InvalidInput.into())),
        Err(e) => return Err((false, e)),
    }
    let mut f = tokio::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .await
        .map_err(|e| (false, e))?;
    f.write_all(data).await.map_err(|e| (true, e))?;
    f.set_len(data.len() as u64).await.map_err(|e| (true, e))?;
    f.sync_all().await.map_err(|e| (true, e))?;
    Ok(())
}

// ————————————————————————— 看图 / 文档 —————————————————————————

async fn read_image(path: &str, sink: &UiSink) {
    match read_capped(path, 32 * 1024 * 1024).await {
        Ok(data) => sink.send(WorkerEvent::ImageOpened {
            path: path.to_string(),
            data,
        }),
        Err(e) => sink.send(WorkerEvent::Error(match crate::i18n::current() {
            crate::i18n::Lang::Zh => format!("打开失败：{e}"),
            crate::i18n::Lang::En => format!("Open failed: {e}"),
        })),
    }
}

async fn read_doc(id: u64, path: &str, sink: &UiSink) {
    const DOC_LIMIT: u64 = 20 * 1024 * 1024;
    let total = tokio::fs::metadata(path)
        .await
        .ok()
        .map(|m| m.len())
        .unwrap_or(0);
    sink.send(WorkerEvent::FileLoadProgress { id, done: 0, total });
    match read_capped(path, DOC_LIMIT as usize).await {
        Ok(data) => sink.send(WorkerEvent::DocOpened {
            id,
            path: path.to_string(),
            data,
        }),
        Err(e) => sink.send(WorkerEvent::FileLoadFailed {
            id,
            message: e.to_string(),
        }),
    }
}

/// 读整个文件但对累计字节做硬上限（分块，边读边判——防文件在读取期间增长绕过上限）。
async fn read_capped(path: &str, limit: usize) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let meta = tokio::fs::metadata(path).await?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            crate::i18n::tr("非普通文件，无法打开", "Not a regular file"),
        ));
    }
    let mut f = tokio::fs::File::open(path).await?;
    let mut data = Vec::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        if data.len() > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                match crate::i18n::current() {
                    crate::i18n::Lang::Zh => format!("文件过大（>{}MB）", limit / 1024 / 1024),
                    crate::i18n::Lang::En => format!("File too large (>{}MB)", limit / 1024 / 1024),
                },
            ));
        }
    }
    Ok(data)
}

// ————————————————————————— 跟随读取（tail -f） —————————————————————————

async fn tail_file(path: &str, offset: u64, sink: &UiSink) {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let size = match tokio::fs::metadata(path).await {
        Ok(m) if m.is_file() => m.len(),
        _ => {
            sink.send(WorkerEvent::FileTail {
                path: path.to_string(),
                from: offset,
                data: Vec::new(),
                offset,
                truncated: false,
            });
            return;
        }
    };
    if offset == u64::MAX {
        // 初始化：只报当前大小，不读数据（相当于 tail -f -n 0）
        sink.send(WorkerEvent::FileTail {
            path: path.to_string(),
            from: offset,
            data: Vec::new(),
            offset: size,
            truncated: false,
        });
        return;
    }
    if size < offset {
        // 截断/轮转：下一次从新文件的**开头**读（与 SFTP 一致）。回报 size 的话，轮转后已经
        // 写进去的内容会被整段跳过——而提示文案说的是「其后为新文件的内容」。
        sink.send(WorkerEvent::FileTail {
            path: path.to_string(),
            from: offset,
            data: Vec::new(),
            offset: 0,
            truncated: true,
        });
        return;
    }
    if size == offset {
        sink.send(WorkerEvent::FileTail {
            path: path.to_string(),
            from: offset,
            data: Vec::new(),
            offset,
            truncated: false,
        });
        return;
    }
    let want = (size - offset).min(512 * 1024) as usize;
    let read: std::io::Result<Vec<u8>> = async {
        let mut f = tokio::fs::File::open(path).await?;
        f.seek(std::io::SeekFrom::Start(offset)).await?;
        let mut buf = vec![0u8; want];
        let mut got = 0usize;
        while got < want {
            let n = f.read(&mut buf[got..]).await?;
            if n == 0 {
                break;
            }
            got += n;
        }
        buf.truncate(got);
        Ok(buf)
    }
    .await;
    match read {
        Ok(data) => {
            let n = data.len() as u64;
            sink.send(WorkerEvent::FileTail {
                path: path.to_string(),
                from: offset,
                data,
                offset: offset + n,
                truncated: false,
            });
        }
        Err(_) => sink.send(WorkerEvent::FileTail {
            path: path.to_string(),
            from: offset,
            data: Vec::new(),
            offset,
            truncated: false,
        }),
    }
}

// ————————————————————————— 增 / 改 / 删 / 复制移动 —————————————————————————

async fn mkdir(path: &str, sink: &UiSink) {
    let parent = parent_of(path);
    match tokio::fs::create_dir(path).await {
        Ok(()) => op_done(
            sink,
            match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!("已创建目录：{path}"),
                crate::i18n::Lang::En => format!("Created dir: {path}"),
            },
            Some(parent.clone()),
        ),
        // 失败也刷新父目录：回收前端乐观插入的占位条目（insert_new），并一致化陈旧缓存
        Err(e) => op_done(sink, fmt_op_err(&e), Some(parent)),
    }
}

async fn create_file(path: &str, sink: &UiSink) {
    let parent = parent_of(path);
    // O_CREAT|O_EXCL：同名直接失败，杜绝「先判断再创建」的竞态清空已有文件。
    match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
    {
        Ok(_) => op_done(
            sink,
            match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!("已创建文件：{path}"),
                crate::i18n::Lang::En => format!("Created file: {path}"),
            },
            Some(parent.clone()),
        ),
        Err(_) => op_done(
            sink,
            format!(
                "{}{}",
                crate::i18n::tr("操作失败：", "Operation failed: "),
                crate::i18n::tr(
                    "同名文件已存在或无法创建",
                    "File exists or cannot be created"
                )
            ),
            Some(parent),
        ),
    }
}

async fn chmod(path: &str, mode: u32, sink: &UiSink) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let parent = parent_of(path);
        let perm = std::fs::Permissions::from_mode(mode & 0o777);
        match tokio::fs::set_permissions(path, perm).await {
            Ok(()) => op_done(
                sink,
                match crate::i18n::current() {
                    crate::i18n::Lang::Zh => format!("已修改权限：{:o}", mode & 0o777),
                    crate::i18n::Lang::En => format!("Chmod: {:o}", mode & 0o777),
                },
                Some(parent.clone()),
            ),
            Err(e) => op_done(sink, fmt_op_err(&e), Some(parent)),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        op_err(
            sink,
            crate::i18n::tr(
                "本平台不支持修改权限",
                "chmod not supported on this platform",
            )
            .into(),
        );
    }
}

async fn rename(from: &str, to: &str, sink: &UiSink) {
    let parent = parent_of(to);
    if from == to {
        op_done(
            sink,
            match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!("已重命名为：{to}"),
                crate::i18n::Lang::En => format!("Renamed to: {to}"),
            },
            Some(parent),
        );
        return;
    }
    // POSIX rename(2) 会静默覆盖已有同名目标，且对指向同一 inode 的不同名硬链接会什么都不做却返回 Ok(())；
    // 这里仅放行「同目录下仅大小写不同且指向同一目录项」的大小写不敏感改名，其余已有目标一律拒绝。
    let is_same_dir_case_rename = {
        let fp = Path::new(from);
        let tp = Path::new(to);
        let same_parent = fp.parent() == tp.parent();
        let case_eq = fp
            .file_name()
            .and_then(|n| n.to_str())
            .zip(tp.file_name().and_then(|n| n.to_str()))
            .is_some_and(|(a, b)| a.to_lowercase() == b.to_lowercase());
        same_parent && case_eq && same_file_identity(fp, tp).await
    };
    if tokio::fs::symlink_metadata(to).await.is_ok() && !is_same_dir_case_rename {
        op_done(
            sink,
            crate::i18n::tr(
                "操作失败：目标名称已存在",
                "Operation failed: target name already exists",
            )
            .into(),
            Some(parent_of(from)),
        );
        return;
    }
    match tokio::fs::rename(from, to).await {
        Ok(()) => op_done(
            sink,
            match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!("已重命名为：{to}"),
                crate::i18n::Lang::En => format!("Renamed to: {to}"),
            },
            Some(parent.clone()),
        ),
        // 失败刷新源父目录：重命名目标在不同目录时目标侧由下次进入时再拉，此处至少
        // 保证源目录一致化（行内重命名不乐观改列表，但列表可能因其他原因陈旧）
        Err(e) => op_done(sink, fmt_op_err(&e), Some(parent_of(from))),
    }
}

async fn delete_many(paths: Vec<String>, sink: &UiSink) {
    if paths.is_empty() {
        return;
    }
    let n = paths.len();
    let mut parents: Vec<String> = Vec::new();
    for p in &paths {
        let par = parent_of(p);
        if !parents.contains(&par) {
            parents.push(par);
        }
    }
    let mut failed: Option<String> = None;
    let mut failed_count = 0usize;
    for p in &paths {
        // lstat（不跟随）：符号链接按「删链接本身」处理（remove_file），不去 remove_dir_all 目标。
        let (is_dir, is_symlink_dir) = match tokio::fs::symlink_metadata(p).await {
            Ok(m) => {
                #[cfg(windows)]
                let sym_dir = {
                    use std::os::windows::fs::FileTypeExt;
                    m.file_type().is_symlink_dir()
                };
                #[cfg(not(windows))]
                let sym_dir = false;
                (m.is_dir(), sym_dir)
            }
            Err(e) => {
                failed = Some(e.to_string());
                failed_count += 1;
                continue;
            }
        };
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut r = if is_symlink_dir {
            // Windows 目录符号链接/junction 必须用 remove_dir 删除链接本身（不跟随进目标）
            tokio::fs::remove_dir(p).await
        } else if is_dir {
            tokio::fs::remove_dir_all(p).await
        } else {
            tokio::fs::remove_file(p).await
        };
        #[cfg(windows)]
        if let Err(ref e) = r {
            if e.kind() == std::io::ErrorKind::PermissionDenied && !is_symlink_dir {
                let p_clone = PathBuf::from(p);
                let cleared = tokio::task::spawn_blocking(move || clear_readonly_tree(&p_clone))
                    .await
                    .unwrap_or_default();
                if !cleared.is_empty() {
                    r = if is_dir {
                        tokio::fs::remove_dir_all(p).await
                    } else {
                        tokio::fs::remove_file(p).await
                    };
                    if r.is_err() {
                        // 重试仍失败（如权限 ACL 或被占用）：把刚才清掉的 readonly 属性原样还原，
                        // 遵守「失败操作不改动原文件状态」约定。
                        let _ = tokio::task::spawn_blocking(move || restore_readonly_tree(&cleared))
                            .await;
                    }
                }
            }
        }
        if let Err(e) = r {
            failed = Some(e.to_string());
            failed_count += 1;
        }
    }
    let message = match &failed {
        None => match crate::i18n::current() {
            crate::i18n::Lang::Zh => format!("已删除 {n} 项"),
            crate::i18n::Lang::En => format!("Deleted {n} item(s)"),
        },
        Some(e) if failed_count == n => match crate::i18n::current() {
            crate::i18n::Lang::Zh => format!("删除失败：{}", e.trim()),
            crate::i18n::Lang::En => format!("Delete failed: {}", e.trim()),
        },
        Some(e) => match crate::i18n::current() {
            crate::i18n::Lang::Zh => format!("部分删除失败（{failed_count}/{n}）：{}", e.trim()),
            crate::i18n::Lang::En => {
                format!("Some deletions failed ({failed_count}/{n}): {}", e.trim())
            }
        },
    };
    for par in parents {
        op_done(sink, message.clone(), Some(par));
    }
}

/// 以指定权限创建一个空文件（不存在才创建，已存在则报错——临时名带随机后缀，撞名即异常）。
///
/// Unix 下用 `OpenOptions::mode` 在 `open(2)` 时就带上权限位，避免「先按 umask 建、再 chmod」
/// 中间那段窗口里文件是全局可读的。非 Unix 平台无此概念，普通创建即可。
async fn create_with_perm(
    path: &Path,
    perm: Option<std::fs::Permissions>,
) -> std::io::Result<tokio::fs::File> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(p) = &perm {
        use std::os::unix::fs::PermissionsExt;
        // `mode()` 返回的是完整 st_mode（含文件类型位）；`open` 只取权限位，
        // 但显式掩掉更能说明意图。
        opts.mode(p.mode() & 0o7777);
    }
    #[cfg(not(unix))]
    let _ = &perm;
    opts.open(path).await
}

async fn copy_move(
    srcs: Vec<String>,
    dest_dir: &str,
    do_move: bool,
    policy: ConflictPolicy,
    sink: &UiSink,
) {
    if srcs.is_empty() {
        return;
    }
    let n = srcs.len();
    let dest = PathBuf::from(dest_dir);
    let src_parent = srcs.first().map(|p| parent_of(p));
    // 目标必须是已存在目录：把源「移入目录」，杜绝把单个文件重命名成目标名导致的数据错位。
    if !tokio::fs::metadata(&dest)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false)
    {
        let err = crate::i18n::tr(
            "目标不是已存在的目录",
            "Destination is not an existing directory",
        );
        if do_move {
            // 拖拽移动时前端已乐观移除了源项，失败必须补刷源目录还原显示
            op_done(sink, fmt_op_err(err), src_parent);
        } else {
            op_err(sink, err.into());
        }
        return;
    }
    let mut failed: Option<String> = None;
    let mut succeeded = 0usize;
    let mut skipped = 0usize;
    for s in &srcs {
        let src = PathBuf::from(s);
        let Some(name) = src.file_name() else {
            failed = Some(match crate::i18n::current() {
                crate::i18n::Lang::Zh => format!("非法源路径：{s}"),
                crate::i18n::Lang::En => format!("Invalid source path: {s}"),
            });
            continue;
        };
        let target = dest.join(name);
        // 目标落在源自身或源的子孙里——两种都必须拦在递归之前：
        //   1. `target == src`（含符号链接目录别名、大小写不敏感路径、硬链接同 inode）：
        //      `fs::copy` 以 truncate 打开目标，会把源文件**清成 0 字节**。
        //   2. `target` 在 `src` 内部（含经符号链接进入源子目录）：`copy_recursive` 会
        //      无限递归直到 ENAMETOOLONG 或占满磁盘。
        let same_or_inside = {
            let mut hit = target.starts_with(&src) || same_file_identity(&src, &target).await;
            if !hit {
                let canon_dest = tokio::fs::canonicalize(&dest).await.ok();
                let canon_src_parent = match src.parent() {
                    Some(p) if !p.as_os_str().is_empty() => {
                        tokio::fs::canonicalize(p).await.ok()
                    }
                    _ => None,
                };
                if let (Some(cd), Some(csp)) = (&canon_dest, &canon_src_parent) {
                    let canon_src_entry = csp.join(name);
                    let canon_target = cd.join(name);
                    if canon_target.starts_with(&canon_src_entry) {
                        hit = true;
                    }
                }
                if !hit {
                    if let Ok(sm) = tokio::fs::symlink_metadata(&src).await {
                        if !sm.file_type().is_symlink() && sm.is_dir() {
                            // 沿 dest 及 canon_dest 向上逐级比对 inode：拦截 Linux bind mount 别名路径
                            // （canonicalize 不折叠 bind mount，rename 会报 EXDEV 进而把源和目标一起删光）。
                            for anc in dest.ancestors() {
                                if same_file_identity(&src, anc).await {
                                    hit = true;
                                    break;
                                }
                            }
                            if !hit {
                                if let Some(cd) = &canon_dest {
                                    for anc in cd.ancestors() {
                                        if same_file_identity(&src, anc).await {
                                            hit = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            if !hit {
                                if let Ok(cs) = tokio::fs::canonicalize(&src).await {
                                    if canon_dest.as_ref().is_some_and(|cd| cd.starts_with(&cs)) {
                                        hit = true;
                                    }
                                    // 目标本身是符号链接且指向源目录或其内部（`dest/name -> src` 或 `src/sub`）
                                    if !hit
                                        && tokio::fs::symlink_metadata(&target)
                                            .await
                                            .is_ok_and(|tm| tm.file_type().is_symlink())
                                    {
                                        if let Ok(ct) = tokio::fs::canonicalize(&target).await {
                                            if ct.starts_with(&cs) {
                                                hit = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            hit
        };
        if same_or_inside {
            failed = Some(
                crate::i18n::tr(
                    "目标与源相同或位于源目录内部",
                    "Destination is the source itself or inside it",
                )
                .into(),
            );
            continue;
        }
        // 目标已存在时按策略处理。放在上面那道「目标落在源自身或源内部」的守卫**之后**：
        // 那条守卫防的是数据丢失（`fs::copy(src, src)` 会把源清成 0 字节），级别高于冲突策略，
        // 不该因为选了「重命名」就绕过去。用 symlink_metadata 而不是 exists()：断链也算占位，
        // 直接往上写会写穿到一个不存在的目标。
        let target = if tokio::fs::symlink_metadata(&target).await.is_ok() {
            match policy {
                ConflictPolicy::Skip => {
                    skipped += 1;
                    continue;
                }
                ConflictPolicy::Rename => {
                    let target_str = target.to_string_lossy().into_owned();
                    let next = match tokio::task::spawn_blocking(move || {
                        crate::ssh::local_nonexistent(&target_str)
                    })
                    .await
                    {
                        Ok(p) => p,
                        Err(e) => {
                            failed = Some(format!("生成不冲突目标文件名失败：{e}"));
                            continue;
                        }
                    };
                    PathBuf::from(next)
                }
                ConflictPolicy::Overwrite => target,
            }
        } else {
            target
        };
        let r = if do_move {
            move_path(&src, &target).await
        } else {
            copy_recursive(&src, &target).await
        };
        match r {
            Ok(()) => succeeded += 1,
            Err(e) => failed = Some(e.to_string()),
        }
    }
    // 失败时刷新「源目录」，让前端乐观移除的项重新显示（文件其实还在源处）；成功刷新目标目录。
    let refresh = if failed.is_some() {
        src_parent.clone()
    } else {
        Some(dest_dir.to_string())
    };
    let (verb_zh, verb_en) = if do_move {
        ("移动", "Moved")
    } else {
        ("复制", "Copied")
    };
    let done = n - skipped;
    let message = match &failed {
        None if skipped == n => match crate::i18n::current() {
            crate::i18n::Lang::Zh => format!("已跳过 {skipped} 项（目标已存在）"),
            crate::i18n::Lang::En => format!("Skipped {skipped} item(s) (already exist)"),
        },
        None => match (crate::i18n::current(), skipped) {
            (crate::i18n::Lang::Zh, 0) => format!("已{verb_zh} {done} 项"),
            (crate::i18n::Lang::Zh, k) => format!("已{verb_zh} {done} 项，跳过 {k} 项（已存在）"),
            (crate::i18n::Lang::En, 0) => format!("{verb_en} {done} item(s)"),
            (crate::i18n::Lang::En, k) => {
                format!("{verb_en} {done} item(s), skipped {k} (already exist)")
            }
        },
        Some(e) => match crate::i18n::current() {
            crate::i18n::Lang::Zh => format!("{verb_zh}失败：{}", e.trim()),
            crate::i18n::Lang::En => format!("{verb_en} failed: {}", e.trim()),
        },
    };
    // 移动 + 有跳过项：补刷源目录还原未移动项；部分失败但已有成功项：补刷目标目录展示已落地项。
    if do_move && skipped > 0 && failed.is_none() {
        if let Some(sp) = src_parent.clone() {
            if refresh.as_deref() != Some(sp.as_str()) {
                op_done(sink, message.clone(), Some(sp));
            }
        }
    } else if failed.is_some() && succeeded > 0 && refresh.as_deref() != Some(dest_dir) {
        op_done(sink, message.clone(), Some(dest_dir.to_string()));
    }
    op_done(sink, message, refresh);
}

/// 移动：先试 `rename`（同盘原子、最快）；**仅**在跨文件系统（`EXDEV` / `CrossesDevices`）时
/// 退回「递归复制 + 删源」，其它错误（权限不足、目标非空目录等）直接返回，绝不破坏目标。
async fn move_path(src: &Path, dst: &Path) -> std::io::Result<()> {
    // 纵深防御：即使跨文件系统 / bind mount 触发 EXDEV，绝不允许复制后删掉指向同一底层项的源。
    if same_file_identity(src, dst).await {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "source and destination refer to the same filesystem entry",
        ));
    }
    match tokio::fs::rename(src, dst).await {
        Ok(()) => return Ok(()),
        Err(e) if is_cross_device_err(&e) => {}
        Err(e) => return Err(e),
    }
    copy_recursive(src, dst).await?;
    if same_file_identity(src, dst).await {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to delete source aliasing destination",
        ));
    }
    // 复制成功后删源（目录递归、文件/链接直删）。
    let is_dir = tokio::fs::symlink_metadata(src)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false);
    if is_dir {
        tokio::fs::remove_dir_all(src).await
    } else {
        tokio::fs::remove_file(src).await
    }
}

type IoFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send + 'a>>;

/// 递归复制：目录建好后逐项复制；符号链接按「复制链接本身」处理（不解引用）；普通文件字节复制。
fn copy_recursive<'a>(src: &'a Path, dst: &'a Path) -> IoFuture<'a> {
    Box::pin(async move {
        let meta = tokio::fs::symlink_metadata(src).await?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            let link_target = tokio::fs::read_link(src).await?;
            #[cfg(unix)]
            {
                // 原子替换目标：先在同目录创建临时符号链接再 rename 换入，避免先 unlink 目标后
                // symlink 失败（如 FAT/exFAT/ENOSPC/EROFS）把原有目标删丢。
                let parent = dst.parent().filter(|p| !p.as_os_str().is_empty());
                if let Some(p) = parent {
                    let tmp = p.join(format!(
                        ".ishell-sym-{}-{}",
                        std::process::id(),
                        crate::mcp_protocol::random_hex(6).unwrap_or_else(|| "tmp".into())
                    ));
                    tokio::fs::symlink(&link_target, &tmp).await?;
                    if let Err(e) = tokio::fs::rename(&tmp, dst).await {
                        let _ = tokio::fs::remove_file(&tmp).await;
                        return Err(e);
                    }
                } else {
                    tokio::fs::symlink(&link_target, dst).await?;
                }
            }
            #[cfg(not(unix))]
            {
                let _ = link_target;
                // Windows 不静默跳过符号链接（否则跨盘 move_path 会继续删除源链接造成数据丢失）
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "copying symlinks is not supported on this platform",
                ));
            }
        } else if ft.is_dir() {
            // 若目标位置已是符号链接（哪怕指向一个外部目录），绝不能让 create_dir_all 跟随
            // 写穿到链接目标——先删掉链接本身再建真实目录。
            if let Ok(dm) = tokio::fs::symlink_metadata(dst).await {
                if dm.file_type().is_symlink() {
                    remove_symlink_entry(dst, &dm.file_type()).await?;
                }
            }
            tokio::fs::create_dir_all(dst).await?;
            let mut rd = tokio::fs::read_dir(src).await?;
            while let Some(e) = rd.next_entry().await? {
                copy_recursive(&e.path(), &dst.join(e.file_name())).await?;
            }
        } else if ft.is_file() {
            // 覆盖目标为符号链接（含 Windows 目录软链）时先 unlink，防止 fs::copy 写穿或报拒绝访问
            if let Ok(dm) = tokio::fs::symlink_metadata(dst).await {
                if dm.file_type().is_symlink() {
                    remove_symlink_entry(dst, &dm.file_type()).await?;
                } else if same_file_identity(src, dst).await {
                    // 目录内硬链接到同一 inode：直接跳过，避免 fs::copy 原地 O_TRUNC 清零源文件
                    return Ok(());
                }
            }
            tokio::fs::copy(src, dst).await?;
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot copy special file (FIFO/socket/device)",
            ));
        }
        Ok(())
    })
}

// ————————————————————————— 小工具 —————————————————————————

fn op_done(sink: &UiSink, message: String, refresh_dir: Option<String>) {
    sink.send(WorkerEvent::OpDone {
        message,
        refresh_dir,
    });
}

fn op_err(sink: &UiSink, e: String) {
    sink.send(WorkerEvent::Error(fmt_op_err(e)));
}

fn fmt_op_err(e: impl std::fmt::Display) -> String {
    match crate::i18n::current() {
        crate::i18n::Lang::Zh => format!("操作失败：{e}"),
        crate::i18n::Lang::En => format!("Operation failed: {e}"),
    }
}

/// 剥离 Windows `canonicalize` 返回的 verbatim 前缀（`\\?\C:\...` / `\\?\UNC\...`），
/// 否则文件面板的盘符识别与路径拼接会全部走入 Unix 分支导致 Win32 API 拒绝。
fn strip_win_verbatim(p: &Path) -> String {
    let s = p.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}");
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    s
}

/// 删除单个符号链接本身（Windows 上目录符号链接需用 `remove_dir`，普通链接用 `remove_file`）。
async fn remove_symlink_entry(path: &Path, ft: &std::fs::FileType) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        if ft.is_symlink_dir() {
            return tokio::fs::remove_dir(path).await;
        }
    }
    #[cfg(not(windows))]
    let _ = ft;
    tokio::fs::remove_file(path).await
}

/// 判断两个路径是否指向同一个底层目录项（Unix 比对 `lstat` 的 `(dev, ino)`；
/// 非 Unix 先用 `symlink_metadata` 拦截符号链接，绝不把指向 `b` 的软链 `a` 误判为同一文件）。
async fn same_file_identity(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (
            tokio::fs::symlink_metadata(a).await,
            tokio::fs::symlink_metadata(b).await,
        ) {
            return ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
        false
    }
    #[cfg(not(unix))]
    {
        let (Ok(ma), Ok(mb)) = (
            tokio::fs::symlink_metadata(a).await,
            tokio::fs::symlink_metadata(b).await,
        ) else {
            return false;
        };
        let a_sym = ma.file_type().is_symlink();
        let b_sym = mb.file_type().is_symlink();
        if a_sym || b_sym {
            // 仅当两者皆为软链、所在父目录规范路径一致且文件名忽略大小写相同时视为同一链接项
            if !(a_sym && b_sym) {
                return false;
            }
            let (Some(pa), Some(pb), Some(na), Some(nb)) =
                (a.parent(), b.parent(), a.file_name(), b.file_name())
            else {
                return false;
            };
            if let (Ok(ca), Ok(cb)) = (
                tokio::fs::canonicalize(pa).await,
                tokio::fs::canonicalize(pb).await,
            ) {
                return ca == cb
                    && na.to_string_lossy().eq_ignore_ascii_case(&nb.to_string_lossy());
            }
            return false;
        }
        if let (Ok(ca), Ok(cb)) = (
            tokio::fs::canonicalize(a).await,
            tokio::fs::canonicalize(b).await,
        ) {
            return ca == cb;
        }
        false
    }
}

/// 判断 `rename` 失败是否属于跨文件系统（`EXDEV` / Windows `ERROR_NOT_SAME_DEVICE`）。
fn is_cross_device_err(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(unix)]
    if e.raw_os_error() == Some(libc::EXDEV) {
        return true;
    }
    #[cfg(windows)]
    if e.raw_os_error() == Some(17) {
        return true;
    }
    false
}

/// Windows 删除只读文件/目录前的辅助：递归清除普通文件与真实目录上的 readonly 标志（不跟随符号链接），
/// 返回实际被改过的路径列表，供重试仍失败时精确还原。
#[cfg(windows)]
fn clear_readonly_tree(path: &Path) -> Vec<PathBuf> {
    fn visit(path: &Path, cleared: &mut Vec<PathBuf>) {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return;
        };
        if meta.file_type().is_symlink() {
            return;
        }
        let mut perm = meta.permissions();
        if perm.readonly() {
            perm.set_readonly(false);
            if std::fs::set_permissions(path, perm).is_ok() {
                cleared.push(path.to_path_buf());
            }
        }
        if meta.is_dir() {
            if let Ok(rd) = std::fs::read_dir(path) {
                for e in rd.flatten() {
                    visit(&e.path(), cleared);
                }
            }
        }
    }
    let mut cleared = Vec::new();
    visit(path, &mut cleared);
    cleared
}

#[cfg(windows)]
fn restore_readonly_tree(paths: &[PathBuf]) {
    // 逆序还原（先子项后父目录），避免父目录先设只读拦住子项。
    for p in paths.iter().rev() {
        if let Ok(meta) = std::fs::symlink_metadata(p) {
            if !meta.file_type().is_symlink() {
                let mut perm = meta.permissions();
                perm.set_readonly(true);
                let _ = std::fs::set_permissions(p, perm);
            }
        }
    }
}

/// 初始/相对目录解析："." 或空 → 家目录（对齐 SFTP 把 "." 解析到远端家目录）；其余原样。
fn resolve_dir(path: &str) -> PathBuf {
    if path.is_empty() || path == "." {
        if let Some(home) = super::home_dir() {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(path)
}

/// 取父目录字符串（用于 OpDone 的 refresh_dir）；无父则回退根 "/"。
fn parent_of(path: &str) -> String {
    Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if cfg!(windows) {
                path.to_string()
            } else {
                "/".into()
            }
        })
}

#[cfg(unix)]
fn perm_owner(m: &std::fs::Metadata) -> (u32, String) {
    use std::os::unix::fs::MetadataExt;
    (m.mode() & 0o777, m.uid().to_string())
}
#[cfg(not(unix))]
fn perm_owner(_m: &std::fs::Metadata) -> (u32, String) {
    (0, String::new())
}

#[cfg(unix)]
fn mtime_secs(m: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    m.mtime().max(0) as u64
}
#[cfg(not(unix))]
fn mtime_secs(m: &std::fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn rand_suffix() -> String {
    let mut b = [0u8; 4];
    if getrandom::getrandom(&mut b).is_err() {
        let ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        b = ns.to_le_bytes();
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个只用于收事件的 UiSink（egui::Context 默认构造即可，测试里不会真重绘）。
    pub(super) fn test_sink() -> (UiSink, std::sync::mpsc::Receiver<WorkerEvent>) {
        let (tx, rx) = std::sync::mpsc::sync_channel(64);
        let (sys_tx, _sys_rx) = tokio::sync::watch::channel(None);
        (
            UiSink::new(tx, egui::Context::default(), std::sync::Arc::new(sys_tx)),
            rx,
        )
    }

    pub(super) fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime")
            .block_on(f)
    }

    /// 本机文件被截断/轮转后，下一次跟随读取从新文件开头读起（与 SFTP 一致）。回报新大小的
    /// 话，轮转后已经写进新文件的内容整段被跳过。
    #[test]
    fn a_truncated_local_file_is_followed_from_its_start() {
        let tmp = TmpDir::new("tail-trunc");
        let file = tmp.0.join("app.log");
        std::fs::write(&file, b"new\n").expect("w");
        let (sink, rx) = test_sink();
        block_on(tail_file(&file.to_string_lossy(), 100, &sink));
        let got = rx.try_iter().find_map(|e| match e {
            WorkerEvent::FileTail {
                from,
                offset,
                truncated,
                ..
            } => Some((from, offset, truncated)),
            _ => None,
        });
        assert_eq!(got, Some((100, 0, true)));
    }

    /// 临时目录，Drop 时清理。不引 tempfile 依赖。
    pub(super) struct TmpDir(pub(super) PathBuf);
    impl TmpDir {
        pub(super) fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("ishell-test-{tag}-{}", rand_suffix()));
            std::fs::create_dir_all(&p).expect("mkdir tmp");
            Self(p)
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 数据丢失防护：把文件复制并粘贴回**它自己所在的目录**，内容必须原封不动。
    ///
    /// 修复前 `target == src`，走到 `fs::copy(src, src)`——它以 truncate 打开目标，
    /// 文件会被清成 0 字节。这条断言就是那个数据丢失的守门人，别删。
    #[test]
    fn copy_into_own_directory_does_not_truncate() {
        let tmp = TmpDir::new("samedir");
        let file = tmp.0.join("data.txt");
        let content = b"important payload that must survive";
        std::fs::write(&file, content).expect("write");

        let (sink, rx) = test_sink();
        block_on(copy_move(
            vec![file.to_string_lossy().into_owned()],
            &tmp.0.to_string_lossy(),
            false,
            ConflictPolicy::Overwrite,
            &sink,
        ));

        assert_eq!(
            std::fs::read(&file).expect("read back"),
            content,
            "同目录粘贴把源文件清空了"
        );
        // 且必须明确报错，而不是假装成功
        let msg = rx.try_iter().find_map(|e| match e {
            WorkerEvent::OpDone { message, .. } => Some(message),
            _ => None,
        });
        assert!(
            msg.is_some_and(|m| m.contains("失败") || m.to_lowercase().contains("failed")),
            "应报复制失败"
        );
    }

    /// `dest_dir` 写成 `/x/.` 这种等价拼法时守卫仍要生效（`Path::components` 会吃掉 `.`）。
    #[test]
    fn copy_into_own_directory_dot_spelling_still_guarded() {
        let tmp = TmpDir::new("dotdir");
        let file = tmp.0.join("data.txt");
        std::fs::write(&file, b"payload").expect("write");

        let (sink, _rx) = test_sink();
        block_on(copy_move(
            vec![file.to_string_lossy().into_owned()],
            &format!("{}/.", tmp.0.to_string_lossy()),
            false,
            ConflictPolicy::Overwrite,
            &sink,
        ));
        assert_eq!(std::fs::read(&file).expect("read back"), b"payload");
    }

    /// 把目录复制进它自己的子目录：必须直接拒绝，而不是递归到 ENAMETOOLONG。
    #[test]
    fn copy_dir_into_own_descendant_is_refused() {
        let tmp = TmpDir::new("nest");
        let src = tmp.0.join("proj");
        let inner = src.join("sub");
        std::fs::create_dir_all(&inner).expect("mkdir");
        std::fs::write(src.join("f.txt"), b"x").expect("write");

        let (sink, _rx) = test_sink();
        block_on(copy_move(
            vec![src.to_string_lossy().into_owned()],
            &inner.to_string_lossy(),
            false,
            ConflictPolicy::Overwrite,
            &sink,
        ));
        assert!(!inner.join("proj").exists(), "不该在自己的子目录里造出副本");
    }

    /// 冲突策略「跳过」：目标目录里已有同名项时不动它，源也留在原处。
    ///
    /// 修之前同机粘贴压根不看冲突策略，一律 `fs::copy` 直接覆盖——用户在传输窗口里明明
    /// 选了「跳过」，粘贴照样把目标文件冲掉。
    #[test]
    fn skip_policy_leaves_the_existing_target_alone() {
        let tmp = TmpDir::new("skip");
        let srcdir = tmp.0.join("src");
        let dstdir = tmp.0.join("dst");
        std::fs::create_dir_all(&srcdir).expect("mkdir src");
        std::fs::create_dir_all(&dstdir).expect("mkdir dst");
        std::fs::write(srcdir.join("a.txt"), b"NEW").expect("write src");
        std::fs::write(dstdir.join("a.txt"), b"OLD").expect("write dst");

        let (sink, rx) = test_sink();
        block_on(copy_move(
            vec![srcdir.join("a.txt").to_string_lossy().into_owned()],
            &dstdir.to_string_lossy(),
            false,
            ConflictPolicy::Skip,
            &sink,
        ));

        assert_eq!(
            std::fs::read(dstdir.join("a.txt")).expect("read dst"),
            b"OLD",
            "「跳过」策略下目标被覆盖了"
        );
        let msg = rx.try_iter().find_map(|e| match e {
            WorkerEvent::OpDone { message, .. } => Some(message),
            _ => None,
        });
        assert!(
            msg.is_some_and(|m| m.contains("跳过") || m.to_lowercase().contains("skip")),
            "应当如实告诉用户跳过了"
        );
    }

    /// 冲突策略「重命名」：换一个不冲突的名字落地，原有的同名文件分毫不动。
    #[test]
    fn rename_policy_lands_beside_the_existing_target() {
        let tmp = TmpDir::new("rename");
        let srcdir = tmp.0.join("src");
        let dstdir = tmp.0.join("dst");
        std::fs::create_dir_all(&srcdir).expect("mkdir src");
        std::fs::create_dir_all(&dstdir).expect("mkdir dst");
        std::fs::write(srcdir.join("a.txt"), b"NEW").expect("write src");
        std::fs::write(dstdir.join("a.txt"), b"OLD").expect("write dst");

        let (sink, _rx) = test_sink();
        block_on(copy_move(
            vec![srcdir.join("a.txt").to_string_lossy().into_owned()],
            &dstdir.to_string_lossy(),
            false,
            ConflictPolicy::Rename,
            &sink,
        ));

        assert_eq!(
            std::fs::read(dstdir.join("a.txt")).expect("read dst"),
            b"OLD",
            "「重命名」策略下原有文件不该被动"
        );
        assert_eq!(
            std::fs::read(dstdir.join("a (1).txt")).expect("重命名后的新文件应当存在"),
            b"NEW"
        );
    }

    /// **「东西没了」守门人**：移动时若有项被跳过，必须补刷**源目录**。
    ///
    /// 拖拽移动的那一刻，前端就乐观地把被移动项从源目录列表里删掉了
    /// （见 `ui/file_panel/list/table_tail.rs`）。跳过的项其实还留在源目录，可 worker 只刷
    /// 目标目录的话，用户看到的就是「从源目录消失了、目标目录里也没有」——和数据丢失
    /// 长得一模一样。别把这条断言删了。
    #[test]
    fn skipped_move_also_refreshes_the_source_dir() {
        let tmp = TmpDir::new("skiprefresh");
        let srcdir = tmp.0.join("src");
        let dstdir = tmp.0.join("dst");
        std::fs::create_dir_all(&srcdir).expect("mkdir src");
        std::fs::create_dir_all(&dstdir).expect("mkdir dst");
        std::fs::write(srcdir.join("a.txt"), b"NEW").expect("write src");
        std::fs::write(dstdir.join("a.txt"), b"OLD").expect("write dst");

        let (sink, rx) = test_sink();
        block_on(copy_move(
            vec![srcdir.join("a.txt").to_string_lossy().into_owned()],
            &dstdir.to_string_lossy(),
            true, // 移动
            ConflictPolicy::Skip,
            &sink,
        ));

        // 源文件确实还在（跳过了）
        assert!(srcdir.join("a.txt").exists(), "跳过的项不该离开源目录");
        let refreshed: Vec<String> = rx
            .try_iter()
            .filter_map(|e| match e {
                WorkerEvent::OpDone { refresh_dir, .. } => refresh_dir,
                _ => None,
            })
            .collect();
        assert!(
            refreshed.iter().any(|d| d == &srcdir.to_string_lossy()),
            "移动有跳过项时必须刷新源目录，实际只刷了 {refreshed:?}"
        );
    }

    /// 反面：没有跳过项时不该多发那条刷新——默认路径的事件流一个字都不该变。
    #[test]
    fn clean_move_refreshes_only_the_destination() {
        let tmp = TmpDir::new("cleanmove");
        let srcdir = tmp.0.join("src");
        let dstdir = tmp.0.join("dst");
        std::fs::create_dir_all(&srcdir).expect("mkdir src");
        std::fs::create_dir_all(&dstdir).expect("mkdir dst");
        std::fs::write(srcdir.join("a.txt"), b"NEW").expect("write src");

        let (sink, rx) = test_sink();
        block_on(copy_move(
            vec![srcdir.join("a.txt").to_string_lossy().into_owned()],
            &dstdir.to_string_lossy(),
            true,
            ConflictPolicy::Skip, // 无冲突，所以跳过策略也照常移动
            &sink,
        ));
        let refreshed: Vec<String> = rx
            .try_iter()
            .filter_map(|e| match e {
                WorkerEvent::OpDone { refresh_dir, .. } => refresh_dir,
                _ => None,
            })
            .collect();
        assert_eq!(
            refreshed,
            vec![dstdir.to_string_lossy().into_owned()],
            "无跳过项时只该刷目标目录"
        );
    }

    /// 「覆盖」仍然是覆盖——默认值的行为一个字都不能变。
    #[test]
    fn overwrite_policy_still_overwrites() {
        let tmp = TmpDir::new("ow");
        let srcdir = tmp.0.join("src");
        let dstdir = tmp.0.join("dst");
        std::fs::create_dir_all(&srcdir).expect("mkdir src");
        std::fs::create_dir_all(&dstdir).expect("mkdir dst");
        std::fs::write(srcdir.join("a.txt"), b"NEW").expect("write src");
        std::fs::write(dstdir.join("a.txt"), b"OLD").expect("write dst");

        let (sink, _rx) = test_sink();
        block_on(copy_move(
            vec![srcdir.join("a.txt").to_string_lossy().into_owned()],
            &dstdir.to_string_lossy(),
            false,
            ConflictPolicy::Overwrite,
            &sink,
        ));
        assert_eq!(
            std::fs::read(dstdir.join("a.txt")).expect("read dst"),
            b"NEW"
        );
    }

    /// 同名前缀不能误伤：`/x/proj` 复制到 `/x/project` 是合法的。
    #[test]
    fn sibling_with_shared_name_prefix_is_allowed() {
        let tmp = TmpDir::new("prefix");
        let src = tmp.0.join("proj");
        let dest = tmp.0.join("project");
        std::fs::create_dir_all(&src).expect("mkdir src");
        std::fs::create_dir_all(&dest).expect("mkdir dest");
        std::fs::write(src.join("f.txt"), b"payload").expect("write");

        let (sink, _rx) = test_sink();
        block_on(copy_move(
            vec![src.to_string_lossy().into_owned()],
            &dest.to_string_lossy(),
            false,
            ConflictPolicy::Overwrite,
            &sink,
        ));
        assert_eq!(
            std::fs::read(dest.join("proj").join("f.txt")).expect("copied"),
            b"payload"
        );
    }
}

/// 数据安全回归套件（见该文件）。
#[cfg(test)]
#[path = "data_safety_tests.rs"]
mod data_safety_tests;
