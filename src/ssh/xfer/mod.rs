//! SSH 文件传输：从 ssh God Object 拆出，行为不变。

mod direct;
mod download;
mod upload;
pub(in crate::ssh) mod util;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use russh::client::Handle;
use tokio::sync::mpsc::UnboundedSender;

use crate::proto::{ConflictPolicy, WorkerEvent};

use super::auth::{open_sftp, ClientHandler};
use super::UiSink;

use direct::direct_transfer;
pub(in crate::ssh) use direct::KeyCleanupTracker;
pub(crate) use direct::{direct_relay_copy, trust_temp_key, untrust_temp_key};
use download::{download, download_to_mcp, relay_read_file};
use upload::{upload, upload_from_mcp};

/// 同一会话同时进行的最大传输数（不同会话各自独立）。
pub(super) const MAX_CONCURRENT_XFER: usize = 6;

/// 待执行/进行中的传输任务描述。
pub(super) enum PendingXfer {
    Download {
        id: u64,
        remote: String,
        local: String,
        policy: ConflictPolicy,
    },
    Upload {
        id: u64,
        local: String,
        remote_dir: String,
        remote_name: Option<String>,
        policy: ConflictPolicy,
    },
    UploadFromMcp {
        id: u64,
        source: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
        size: u64,
        remote_path: String,
    },
    /// AI/MCP `copy_from_remote` 的对称方向：把远端单文件流式回传给调用方机器，不落地
    /// iShell 宿主机磁盘（`UploadFromMcp` 的反向）。
    DownloadToMcp {
        id: u64,
        remote_path: String,
        download_sink:
            tokio::sync::oneshot::Sender<Result<crate::proto::DownloadStreamSource, String>>,
    },
    /// 跨会话拷贝-中转模式（源会话侧）：读远端单文件灌进内存管道。
    RelayReadFile {
        id: u64,
        remote_path: String,
        writer: tokio::io::DuplexStream,
    },
    /// 跨会话拷贝-中转模式（目标会话侧）：管道字节写入远端单文件（复用 `upload_from_mcp`）。
    RelayWriteFile {
        id: u64,
        remote_path: String,
        size: u64,
        reader: tokio::io::DuplexStream,
    },
    /// 跨主机直传：在本（源）主机上 rsync/scp 直推到目标主机
    Direct(Box<crate::proto::DirectSpec>),
}

impl PendingXfer {
    pub(super) fn id(&self) -> u64 {
        match self {
            PendingXfer::Download { id, .. }
            | PendingXfer::Upload { id, .. }
            | PendingXfer::UploadFromMcp { id, .. }
            | PendingXfer::DownloadToMcp { id, .. }
            | PendingXfer::RelayReadFile { id, .. }
            | PendingXfer::RelayWriteFile { id, .. } => *id,
            PendingXfer::Direct(d) => d.id,
        }
    }
}

/// 单个传输的取消句柄：
/// - `flag` 供传输内部（含 download 已 detach 的分块子任务）协作式中止；
/// - `stop` 一次性信号，触发后直接 drop 整个传输 future——能立即中止卡在
///   SFTP `flush`/`shutdown`（pipelined 写的真正落地处）里的上传，标志位无法覆盖这里。
pub(super) struct XferCancel {
    pub(super) flag: Arc<AtomicBool>,
    pub(super) stop: Option<tokio::sync::oneshot::Sender<()>>,
}

/// 服务器拒开新 channel（撞 `MaxSessions`/资源上限）时，russh 报 `Error::ChannelOpenFailure`——
/// 连接仍活着、只是暂时没有 channel 槽，是**瞬时**状况；连接真死则是别的错误变体（IO/断连/
/// 发送端关闭）。据此区分「该退避重试」与「该立即失败」。
fn is_channel_exhaustion(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<russh::Error>(),
        Some(russh::Error::ChannelOpenFailure(_))
    )
}

/// 有界退避重试地打开一条 SFTP 会话。
///
/// 每个传输都新开一条 SSH channel（见 `auth::open_sftp`）。并发下载多文件时（最多
/// `MAX_CONCURRENT_XFER` 路），叠加 shell/列目录等基线 channel、以及**已完成传输的 channel
/// 关闭尚未被服务器回收的那点往返延迟**，瞬时并发 channel 数会偶尔撞上 SSH 服务器的
/// `MaxSessions` 上限（OpenSSH 默认 10），此时 `channel_open_session` 立即返回
/// `ChannelOpenFailure(ConnectFailed)`。实测：纯多文件并发下载（无额外基线）就有约 2% 的传输
/// 因此失败，基线 channel 越多越频繁——这正是「同时下载很多个文件时偶尔出错、但网络毫无问题」
/// 的根因。
///
/// 修法：**仅对这类 channel 耗尽**做有界退避重试（等在途 channel 关闭腾出槽位即可），而不是让
/// 这个文件直接报「SFTP 不可用」。其余错误（连接真死等）立即返回，避免一批下载对着死连接空等
/// 数秒。期间用户取消也立即放弃。open_sftp 失败时不残留副作用（通道未建立），重试安全。
async fn open_sftp_resilient(
    handle: &Handle<ClientHandler>,
    cancel: &Arc<AtomicBool>,
) -> anyhow::Result<russh_sftp::client::SftpSession> {
    const MAX_ATTEMPTS: u32 = 6;
    let mut attempt = 0u32;
    loop {
        match open_sftp(handle).await {
            Ok(s) => return Ok(s),
            Err(e) => {
                // 只对「服务器暂时给不出 channel」退避重试；连接真死等其余错误立即失败。
                if cancel.load(Ordering::Relaxed)
                    || attempt >= MAX_ATTEMPTS
                    || !is_channel_exhaustion(&e)
                {
                    return Err(e);
                }
                // 150ms·2^n 退避（封顶 ~2s）：给在途 channel 的关闭留出被服务器回收的时间。
                let ms = 150u64.saturating_mul(1 << attempt.min(4)).min(2000);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                attempt += 1;
            }
        }
    }
}

/// 启动一个传输任务：登记取消句柄，spawn 后台任务，完成时通过 `done_tx` 通知主循环。
pub(super) fn start_xfer(
    handle: &Arc<Handle<ClientHandler>>,
    sink: &UiSink,
    done_tx: &UnboundedSender<u64>,
    cancels: &mut HashMap<u64, XferCancel>,
    key_tracker: &KeyCleanupTracker,
    p: PendingXfer,
) {
    let cancel = Arc::new(AtomicBool::new(false));
    let id = p.id();
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    cancels.insert(
        id,
        XferCancel {
            flag: cancel.clone(),
            stop: Some(stop_tx),
        },
    );
    let h = handle.clone();
    let s = sink.clone();
    let s_cancel = sink.clone();
    let cancel_work = cancel.clone();
    let dtx = done_tx.clone();
    let kt = key_tracker.clone();
    tokio::spawn(async move {
        // 实际传输；被取消时整个 future 在 select 中被 drop，正在进行的 SFTP 写/flush 立即中止
        let work = async move {
            match open_sftp_resilient(&h, &cancel_work).await {
                Ok(sftp) => {
                    let sftp = Arc::new(sftp);
                    match p {
                        PendingXfer::Download {
                            id,
                            remote,
                            local,
                            policy,
                        } => {
                            download(h.clone(), sftp, id, remote, local, policy, &s, cancel_work)
                                .await
                        }
                        PendingXfer::Upload {
                            id,
                            local,
                            remote_dir,
                            remote_name,
                            policy,
                        } => {
                            upload(
                                &sftp,
                                id,
                                local,
                                remote_dir,
                                remote_name,
                                policy,
                                &s,
                                cancel_work,
                            )
                            .await
                        }
                        PendingXfer::UploadFromMcp {
                            id,
                            source,
                            size,
                            remote_path,
                        } => {
                            upload_from_mcp(
                                &sftp,
                                id,
                                source,
                                size,
                                remote_path,
                                &s,
                                cancel_work,
                            )
                            .await
                        }
                        PendingXfer::DownloadToMcp {
                            id,
                            remote_path,
                            download_sink,
                        } => {
                            download_to_mcp(sftp, id, remote_path, download_sink, &s, cancel_work)
                                .await
                        }
                        PendingXfer::RelayReadFile {
                            id,
                            remote_path,
                            writer,
                        } => relay_read_file(sftp, id, remote_path, writer, &s, cancel_work).await,
                        PendingXfer::RelayWriteFile {
                            id,
                            remote_path,
                            size,
                            reader,
                        } => {
                            upload_from_mcp(
                                &sftp,
                                id,
                                Box::new(reader),
                                size,
                                remote_path,
                                &s,
                                cancel_work,
                            )
                            .await
                        }
                        PendingXfer::Direct(spec) => {
                            direct_transfer(h.clone(), sftp, *spec, &s, cancel_work, kt).await
                        }
                    }
                }
                Err(e) => {
                    let msg = match crate::i18n::current() {
                        crate::i18n::Lang::Zh => format!("SFTP 不可用：{e}"),
                        crate::i18n::Lang::En => format!("SFTP unavailable: {e}"),
                    };
                    match p {
                        PendingXfer::RelayReadFile { id, .. } => {
                            s.send(WorkerEvent::RelaySourceResult {
                                id,
                                result: Err(msg),
                            });
                        }
                        PendingXfer::DownloadToMcp {
                            id, download_sink, ..
                        } => {
                            let _ = download_sink.send(Err(msg.clone()));
                            s.send(WorkerEvent::TransferDone {
                                id,
                                ok: false,
                                skipped: false,
                                message: msg,
                                refresh_dir: None,
                            });
                        }
                        _ => s.send(WorkerEvent::TransferDone {
                            id,
                            ok: false,
                            skipped: false,
                            message: msg,
                            refresh_dir: None,
                        }),
                    }
                }
            }
        };
        tokio::select! {
            biased; // 先看传输是否已完成，避免「刚好完成」时还报成取消
            _ = work => {}
            _ = &mut stop_rx => {
                // 通知可能已 detach 的子任务（download 分块）也尽快停下
                cancel.store(true, Ordering::Relaxed);
                s_cancel.send(WorkerEvent::TransferDone {
                    id, ok: false, skipped: false, message: crate::i18n::tr("已取消", "Canceled").into(), refresh_dir: None,
                });
            }
        }
        let _ = dtx.send(id);
    });
}
/// 生成 n 字节的随机十六进制串（用于临时文件名，避免可预测路径被 symlink 抢占）。
pub(super) fn rand_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    if getrandom::getrandom(&mut b).is_err() {
        // getrandom 失败（极罕见）：用 pid + 单调计数器 + 栈地址(ASLR) 混出非常量回退，
        // 避免退化为固定全零名——临时文件名靠它防 /tmp 共享目录上的可预测 symlink 抢占。
        use std::sync::atomic::{AtomicU64, Ordering};
        static CTR: AtomicU64 = AtomicU64::new(0);
        let mut x = (std::process::id() as u64)
            ^ CTR.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)
            ^ (&b as *const _ as u64);
        for byte in b.iter_mut() {
            // splitmix64 扩展
            x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            *byte = ((z ^ (z >> 31)) & 0xff) as u8;
        }
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}
