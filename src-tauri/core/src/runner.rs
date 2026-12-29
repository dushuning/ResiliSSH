//! 运行一次传输：接上无响应检测和防睡眠，把引擎的回调变成给外壳的进度通知，
//! 结束后按结果收尾（断点留不留、写历史、写活动日志）。上传和下载共用这一份。
//!
//! 以前这段逻辑在图形界面的「开始上传」「开始下载」命令里各写了一遍，各约 380 行，
//! 除了方向词以外只有四处不同：开始日志里两端路径的顺序、上传多一步清理被取代任务的临时文件、
//! 调用的引擎函数、断点的存取函数。这四处由 `Direction` 的两个实现提供，其余只有一份。
//!
//! 外壳（图形界面）通过 `TransferObserver` 接收进度和结果，自己决定怎么显示；
//! 这里不认识窗口，所以整条「开始 → 进度 → 完成 / 取消 / 失败」的流程可以脱离界面测试。

use crate::checkpoint::{CheckpointStatus, UploadCheckpoint};
use crate::checkpoint_store::{self, StoredCheckpoint};
use crate::download_checkpoint::DownloadCheckpoint;
use crate::history::{self, TransferRecord};
use crate::report::{
    completed_verify_summary, format_download_failure, format_upload_failure, ProgressMilestones,
};
use crate::resume::keep_checkpoint_if_resumable;
use crate::sftp::{
    self, AbortHandles, ConnectionConfig, DownloadError, FinalVerification, TransferCallbacks,
    TransferFailure, UploadError,
};
use crate::stall::{spawn_stall_watchdog, ProgressHeartbeat};
use crate::{activity, power, staging_cleanup, tr};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 多久没有任何进度就认定连接卡死（不通也不断），主动断开让引擎重连。
const TRANSFER_STALL_TIMEOUT_SECS: u64 = 45;

/// 传输所处的阶段。字符串形式是发给界面的约定（见 `as_str`），界面按它切换显示。
pub mod status {
    pub const VERIFYING: &str = "verifying";
    pub const COMMITTING: &str = "committing";
    pub const CHUNK_VERIFYING: &str = "chunk_verifying";
    pub const COMPLETED: &str = "completed";
    pub const CANCELLED: &str = "cancelled";
    pub const FAILED: &str = "failed";
    pub const RETRYING: &str = "retrying";
    pub const STALLED: &str = "stalled";
}

/// 给外壳的一次进度或结果通知。
#[derive(Debug, Clone)]
pub struct TransferUpdate {
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    /// 阶段，取值见 `status` 模块以及引擎自己的传输阶段名。
    pub status: String,
    pub message: String,
    pub retry_count: u32,
    /// 仅「完成」时给出：实际做了哪种校验。
    pub verify_summary: Option<String>,
    pub verified_sha256: Option<String>,
    /// 仅普通进度时给出：已完成的字节区间，界面据此画分块地图。
    pub done_ranges: Option<Vec<(u64, u64)>>,
    /// 仅「失败」时给出：结构化的失败原因。
    pub failure: Option<TransferFailure>,
}

/// 引擎即将重连时的通知。
#[derive(Debug, Clone)]
pub struct RetryNotice {
    pub delay_ms: u64,
    pub message: String,
    pub retry_count: u32,
}

/// 外壳接收进度和结果的接口。所有方法都可能在传输线程或看门狗线程上被调用。
pub trait TransferObserver: Send + Sync + 'static {
    /// 这一次普通进度要不要。引擎每读写几十 KB 就有一次进度，外壳通常只需要每秒几次；
    /// 返回 false 时这次进度连数据都不会准备（复制区间表并不便宜）。阶段变化不经过这里，一定送达。
    fn wants_progress(&self, _status: &str) -> bool {
        true
    }
    fn update(&self, update: TransferUpdate);
    fn retry(&self, notice: RetryNotice);
    /// 值得打扰用户的结果（完成、失败）；批量中的单个文件不会调用。
    fn notify(&self, title: &str, body: &str);
}

/// 一次传输的运行参数。
pub struct RunOptions {
    pub config: ConnectionConfig,
    /// 用户填写的两端路径；引擎会按需解析成完整路径并写回断点。
    pub local_path: String,
    pub remote_path: String,
    /// 是否接着已有进度传（为 false 时引擎从头开始）。
    pub resume: bool,
    /// 可靠模式：每写完一轮立即校验。
    pub strict_chunk_verify: bool,
    pub connections: usize,
    /// 逐个文件写历史、发通知。批量传输为 false：几百个文件会把历史挤满、把通知中心刷屏，
    /// 整批结束时由外壳统一记一条。
    pub report_per_file: bool,
    /// 被这次上传取代的任务留在服务器上的临时文件所属的目标路径（见 `job::UploadPlan::commit`）。
    pub stale_remote_part: Option<String>,
}

/// 取消和打断的句柄：外壳保留一份，用来响应用户的取消。
#[derive(Clone, Default)]
pub struct TransferControls {
    pub cancel: Arc<AtomicBool>,
    pub aborts: Arc<AbortHandles>,
}

/// 上传与下载之间真正不同的那几处。
pub trait Direction: 'static {
    type Checkpoint: StoredCheckpoint + Clone + Send + 'static;
    type Error: std::fmt::Display;

    /// 写进历史记录和日志的方向名。
    const NAME: &'static str;
    /// 界面文案里的方向词。
    const VERB_ZH: &'static str;
    const NOUN_EN: &'static str;
    const DONE_EN: &'static str;

    fn transferred(checkpoint: &Self::Checkpoint) -> u64;
    fn verified(checkpoint: &Self::Checkpoint) -> u64;
    fn file_size(checkpoint: &Self::Checkpoint) -> u64;
    fn retry_count(checkpoint: &Self::Checkpoint) -> u32;
    fn done_ranges(checkpoint: &Self::Checkpoint) -> Vec<(u64, u64)>;
    fn mark_failed(checkpoint: &mut Self::Checkpoint);
    fn record(checkpoint: &Self::Checkpoint) -> TransferRecord;

    /// 开始日志里的「从哪到哪」：上传是 本地 → 服务器，下载反过来。
    fn route(local: &str, host: &str, remote: &str) -> String;

    /// 连接上服务器之前的额外步骤（只有上传需要：清理被取代任务的临时文件）。
    fn before_run(_options: &RunOptions) {}

    fn run(
        options: &RunOptions,
        controls: &TransferControls,
        force_overwrite: Arc<AtomicBool>,
        strict: Arc<AtomicBool>,
        checkpoint: Arc<Mutex<Self::Checkpoint>>,
        callbacks: EngineCallbacks,
    ) -> Result<FinalVerification, Self::Error>;

    fn is_cancelled(error: &Self::Error) -> bool;
    fn failure(error: &Self::Error) -> TransferFailure;
    fn describe_failure(error: &Self::Error, checkpoint: &Self::Checkpoint) -> String;
}

/// 引擎的三个回调，两个方向签名相同。
pub struct EngineCallbacks {
    pub on_progress: sftp::ProgressCallback,
    pub on_retry: sftp::RetryCallback,
    pub on_activity: Box<dyn Fn() + Send + Sync>,
}

pub struct Upload;
pub struct Download;

impl Direction for Upload {
    type Checkpoint = UploadCheckpoint;
    type Error = UploadError;
    const NAME: &'static str = "upload";
    const VERB_ZH: &'static str = "上传";
    const NOUN_EN: &'static str = "Upload";
    const DONE_EN: &'static str = "Uploaded";

    fn transferred(cp: &UploadCheckpoint) -> u64 {
        cp.uploaded_bytes
    }
    fn verified(cp: &UploadCheckpoint) -> u64 {
        cp.verified_bytes
    }
    fn file_size(cp: &UploadCheckpoint) -> u64 {
        cp.file_size
    }
    fn retry_count(cp: &UploadCheckpoint) -> u32 {
        cp.retry_count
    }
    fn done_ranges(cp: &UploadCheckpoint) -> Vec<(u64, u64)> {
        cp.done_ranges.ranges().to_vec()
    }
    fn mark_failed(cp: &mut UploadCheckpoint) {
        cp.status = CheckpointStatus::Failed;
    }
    fn record(cp: &UploadCheckpoint) -> TransferRecord {
        TransferRecord {
            direction: Self::NAME,
            local_path: cp.local_path.clone(),
            remote_path: cp.remote_path.clone(),
            host: cp.host.clone(),
            port: cp.port,
            username: cp.username.clone(),
            file_size: cp.file_size,
            retry_count: cp.retry_count,
        }
    }
    fn route(local: &str, host: &str, remote: &str) -> String {
        format!("{local} → {host}:{remote}")
    }
    fn before_run(options: &RunOptions) {
        if let Some(stale) = options.stale_remote_part.as_deref() {
            staging_cleanup::remove_remote_staging(&options.config, stale);
        }
    }
    fn run(
        options: &RunOptions,
        controls: &TransferControls,
        force_overwrite: Arc<AtomicBool>,
        strict: Arc<AtomicBool>,
        checkpoint: Arc<Mutex<UploadCheckpoint>>,
        callbacks: EngineCallbacks,
    ) -> Result<FinalVerification, UploadError> {
        sftp::upload_with_resume(
            options.config.clone(),
            Path::new(&options.local_path),
            &options.remote_path,
            controls.cancel.clone(),
            force_overwrite,
            strict,
            controls.aborts.clone(),
            checkpoint,
            TransferCallbacks {
                on_progress: callbacks.on_progress,
                on_retry: callbacks.on_retry,
                on_activity: callbacks.on_activity,
            },
            options.connections,
        )
    }
    fn is_cancelled(error: &UploadError) -> bool {
        matches!(error, UploadError::Cancelled)
    }
    fn failure(error: &UploadError) -> TransferFailure {
        error.failure()
    }
    fn describe_failure(error: &UploadError, cp: &UploadCheckpoint) -> String {
        format_upload_failure(error, &cp.remote_path, cp.retry_count)
    }
}

impl Direction for Download {
    type Checkpoint = DownloadCheckpoint;
    type Error = DownloadError;
    const NAME: &'static str = "download";
    const VERB_ZH: &'static str = "下载";
    const NOUN_EN: &'static str = "Download";
    const DONE_EN: &'static str = "Downloaded";

    fn transferred(cp: &DownloadCheckpoint) -> u64 {
        cp.downloaded_bytes
    }
    fn verified(cp: &DownloadCheckpoint) -> u64 {
        cp.verified_bytes
    }
    fn file_size(cp: &DownloadCheckpoint) -> u64 {
        cp.file_size
    }
    fn retry_count(cp: &DownloadCheckpoint) -> u32 {
        cp.retry_count
    }
    fn done_ranges(cp: &DownloadCheckpoint) -> Vec<(u64, u64)> {
        cp.done_ranges.ranges().to_vec()
    }
    fn mark_failed(cp: &mut DownloadCheckpoint) {
        cp.status = CheckpointStatus::Failed;
    }
    fn record(cp: &DownloadCheckpoint) -> TransferRecord {
        TransferRecord {
            direction: Self::NAME,
            local_path: cp.local_path.clone(),
            remote_path: cp.remote_path.clone(),
            host: cp.host.clone(),
            port: cp.port,
            username: cp.username.clone(),
            file_size: cp.file_size,
            retry_count: cp.retry_count,
        }
    }
    fn route(local: &str, host: &str, remote: &str) -> String {
        format!("{host}:{remote} → {local}")
    }
    fn run(
        options: &RunOptions,
        controls: &TransferControls,
        force_overwrite: Arc<AtomicBool>,
        strict: Arc<AtomicBool>,
        checkpoint: Arc<Mutex<DownloadCheckpoint>>,
        callbacks: EngineCallbacks,
    ) -> Result<FinalVerification, DownloadError> {
        sftp::download_with_resume(
            options.config.clone(),
            &options.remote_path,
            &options.local_path,
            controls.cancel.clone(),
            force_overwrite,
            strict,
            controls.aborts.clone(),
            checkpoint,
            TransferCallbacks {
                on_progress: callbacks.on_progress,
                on_retry: callbacks.on_retry,
                on_activity: callbacks.on_activity,
            },
            options.connections,
        )
    }
    fn is_cancelled(error: &DownloadError) -> bool {
        matches!(error, DownloadError::Cancelled)
    }
    fn failure(error: &DownloadError) -> TransferFailure {
        error.failure()
    }
    fn describe_failure(error: &DownloadError, cp: &DownloadCheckpoint) -> String {
        format_download_failure(error, &cp.remote_path, cp.retry_count)
    }
}

/// 按传输阶段同步无响应检测的心跳：整文件校验和提交期间没有字节进度，关闭检测；
/// 逐块校验只是推迟下一次检查；正常传输每次进度都算一次心跳。
fn sync_heartbeat(heartbeat: &ProgressHeartbeat, bytes: u64, status: &str) {
    match status {
        status::VERIFYING | status::COMMITTING => heartbeat.set_active(false),
        status::CHUNK_VERIFYING => {
            heartbeat.set_active(true);
            heartbeat.defer_next_check();
        }
        _ => {
            heartbeat.set_active(true);
            heartbeat.touch(bytes);
        }
    }
}

/// 运行一次传输直到结束（完成、取消或失败），在调用它的线程上阻塞。
/// 结果通过 `observer` 通知，同时返回是否成功，便于不需要界面的调用方（测试）直接判断。
pub fn run_transfer<D: Direction>(
    options: RunOptions,
    controls: TransferControls,
    checkpoint: Arc<Mutex<D::Checkpoint>>,
    observer: Arc<dyn TransferObserver>,
) -> bool {
    let (initial_bytes, host) = checkpoint
        .lock()
        .map(|cp| (D::transferred(&cp), D::record(&cp).host))
        .unwrap_or((0, String::new()));
    let route = D::route(&options.local_path, &host, &options.remote_path);
    activity::info(
        activity::Category::Transfer,
        tr!(
            format!("开始{} {route}", D::VERB_ZH),
            format!("{} started {route}", D::NOUN_EN)
        ),
    );

    let milestones = Arc::new(ProgressMilestones::new(D::VERB_ZH, D::DONE_EN));
    let heartbeat = Arc::new(ProgressHeartbeat::new(initial_bytes));
    let snapshot = {
        let checkpoint = checkpoint.clone();
        move || {
            checkpoint
                .lock()
                .map(|cp| (D::transferred(&cp), D::file_size(&cp), D::retry_count(&cp)))
                .unwrap_or((0, 0, 0))
        }
    };

    let watchdog = spawn_stall_watchdog(
        heartbeat.clone(),
        controls.cancel.clone(),
        controls.aborts.clone(),
        Duration::from_secs(TRANSFER_STALL_TIMEOUT_SECS),
        {
            let observer = observer.clone();
            let snapshot = snapshot.clone();
            move |stalled_bytes| {
                let (_, total, retry_count) = snapshot();
                activity::warn(
                    activity::Category::Network,
                    tr!(
                        format!(
                            "超过 {TRANSFER_STALL_TIMEOUT_SECS} 秒没有任何进度，主动断开并重连"
                        ),
                        format!(
                            "No progress for {TRANSFER_STALL_TIMEOUT_SECS} seconds, disconnecting to reconnect"
                        )
                    ),
                );
                observer.update(TransferUpdate {
                    transferred_bytes: stalled_bytes,
                    total_bytes: total,
                    status: status::STALLED.into(),
                    message: tr!(
                        format!(
                            "传输超过 {TRANSFER_STALL_TIMEOUT_SECS} 秒无响应，正在中断并重连..."
                        ),
                        format!(
                            "Transfer had no response for {TRANSFER_STALL_TIMEOUT_SECS} seconds, reconnecting..."
                        )
                    ),
                    retry_count,
                    verify_summary: None,
                    verified_sha256: None,
                    done_ranges: None,
                    failure: None,
                });
            }
        },
    );

    // 持有到传输结束：包括断线后的无限重连等待，期间同样不该让电脑睡过去。
    let _sleep_guard = power::SleepGuard::acquire(D::NAME);
    D::before_run(&options);

    let strict = Arc::new(AtomicBool::new(options.strict_chunk_verify));
    let callbacks = EngineCallbacks {
        on_progress: Box::new({
            let observer = observer.clone();
            let heartbeat = heartbeat.clone();
            let milestones = milestones.clone();
            let checkpoint = checkpoint.clone();
            move |transferred, total, phase, retry_count| {
                // 心跳和里程碑每次都要更新；给外壳的通知才可以省。
                sync_heartbeat(&heartbeat, transferred, phase);
                milestones.observe(transferred, total, phase);
                // 「完成」只在收尾时通知一次（带校验摘要）。这里再通知一次的话，批量传输会把
                // 第二条算到下一个文件头上，传完后命令也会被触发两次。
                if phase == status::COMPLETED || !observer.wants_progress(phase) {
                    return;
                }
                let retry_hint = if retry_count > 0 {
                    tr!(
                        format!(" · 重试 {retry_count} 次"),
                        format!(" · {retry_count} retries")
                    )
                } else {
                    String::new()
                };
                observer.update(TransferUpdate {
                    transferred_bytes: transferred,
                    total_bytes: total,
                    status: phase.to_string(),
                    message: tr!(
                        format!("已{} {transferred} / {total} 字节{retry_hint}", D::VERB_ZH),
                        format!("{} {transferred} / {total} bytes{retry_hint}", D::DONE_EN)
                    ),
                    retry_count,
                    verify_summary: None,
                    verified_sha256: None,
                    done_ranges: Some(
                        checkpoint
                            .lock()
                            .map(|cp| D::done_ranges(&cp))
                            .unwrap_or_default(),
                    ),
                    failure: None,
                });
            }
        }),
        on_retry: Box::new({
            let observer = observer.clone();
            let heartbeat = heartbeat.clone();
            let checkpoint = checkpoint.clone();
            let snapshot = snapshot.clone();
            move |retry_count, delay_ms, reason| {
                let (transferred, total, _) = snapshot();
                sync_heartbeat(&heartbeat, transferred, status::RETRYING);
                // 重连之前把当前进度落盘：接下来可能等很久，期间应用被关掉也不该丢进度。
                if let Ok(cp) = checkpoint.lock() {
                    let _ = checkpoint_store::save(&*cp);
                }
                let message = tr!(
                    format!("{reason}（第 {retry_count} 次重试）"),
                    format!("{reason} (attempt {retry_count})")
                );
                activity::warn(activity::classify_failure(reason), message.clone());
                observer.retry(RetryNotice {
                    delay_ms,
                    message: message.clone(),
                    retry_count,
                });
                observer.update(TransferUpdate {
                    transferred_bytes: transferred,
                    total_bytes: total,
                    status: status::RETRYING.into(),
                    message,
                    retry_count,
                    verify_summary: None,
                    verified_sha256: None,
                    done_ranges: None,
                    failure: None,
                });
            }
        }),
        on_activity: Box::new({
            let heartbeat = heartbeat.clone();
            move || heartbeat.defer_next_check()
        }),
    };

    let result = D::run(
        &options,
        &controls,
        Arc::new(AtomicBool::new(!options.resume)),
        strict,
        checkpoint.clone(),
        callbacks,
    );

    watchdog.stop();
    heartbeat.set_active(false);

    let Ok(mut cp) = checkpoint.lock() else {
        return result.is_ok();
    };
    let record_history = |cp: &D::Checkpoint, outcome: &str, message: &str| {
        if options.report_per_file {
            history::record_result(D::record(cp), outcome, message);
        }
    };
    match result {
        Ok(verification) => {
            // 完成后断点不再需要；删不掉只是多留一个文件（列表会过滤掉已完成的），记一笔即可。
            if let Err(error) = checkpoint_store::remove::<D::Checkpoint>(cp.id()) {
                log::warn!(
                    "{}_checkpoint_cleanup_failed id={} error={error}",
                    D::NAME,
                    cp.id()
                );
                let _ = checkpoint_store::save(&*cp);
            }
            let retry_count = D::retry_count(&cp);
            let retry_hint = if retry_count > 0 {
                tr!(
                    format!("（共重试 {retry_count} 次）"),
                    format!(" ({retry_count} retries in total)")
                )
            } else {
                String::new()
            };
            let message = tr!(
                format!("{}完成{retry_hint}", D::VERB_ZH),
                format!("{} complete{retry_hint}", D::NOUN_EN)
            );
            let verify_summary =
                completed_verify_summary(options.strict_chunk_verify, verification);
            let total = D::file_size(&cp);
            activity::success(activity::Category::Verify, verify_summary.clone());
            activity::success(
                activity::Category::Transfer,
                format!("{message} · {}", activity::format_bytes(total)),
            );
            record_history(&cp, status::COMPLETED, &message);
            if options.report_per_file {
                observer.notify("ResiliSSH", &message);
            }
            observer.update(TransferUpdate {
                transferred_bytes: total,
                total_bytes: total,
                status: status::COMPLETED.into(),
                message,
                retry_count,
                verify_summary: Some(verify_summary),
                verified_sha256: verification.sha256(),
                done_ranges: None,
                failure: None,
            });
            true
        }
        Err(error) if D::is_cancelled(&error) => {
            keep_checkpoint_if_resumable(&*cp, D::transferred(&cp));
            let retry_count = D::retry_count(&cp);
            let message = tr!(
                format!(
                    "{}已取消，可稍后继续（已重试 {retry_count} 次）",
                    D::VERB_ZH
                ),
                format!(
                    "{} cancelled, you can continue later ({retry_count} retries so far)",
                    D::NOUN_EN
                )
            );
            let (saved, total) = (
                activity::format_bytes(D::verified(&cp)),
                activity::format_bytes(D::file_size(&cp)),
            );
            activity::info(
                activity::Category::Transfer,
                tr!(
                    format!("{}已取消，断点保存在 {saved} / {total}", D::VERB_ZH),
                    format!(
                        "{} cancelled, checkpoint saved at {saved} / {total}",
                        D::NOUN_EN
                    )
                ),
            );
            record_history(&cp, status::CANCELLED, &message);
            observer.update(TransferUpdate {
                transferred_bytes: D::transferred(&cp),
                total_bytes: D::file_size(&cp),
                status: status::CANCELLED.into(),
                message,
                retry_count,
                verify_summary: None,
                verified_sha256: None,
                done_ranges: None,
                failure: None,
            });
            false
        }
        Err(error) => {
            D::mark_failed(&mut cp);
            keep_checkpoint_if_resumable(&*cp, D::transferred(&cp));
            let message = D::describe_failure(&error, &cp);
            let failure = D::failure(&error);
            log::warn!(
                "transfer_failed direction={} code={} retryable={}",
                D::NAME,
                failure.code,
                failure.retryable
            );
            activity::error(activity::classify_failure(&message), message.clone());
            record_history(&cp, status::FAILED, &message);
            if options.report_per_file {
                observer.notify(
                    &tr!(
                        format!("ResiliSSH {}失败", D::VERB_ZH),
                        format!("ResiliSSH {} failed", D::NOUN_EN)
                    ),
                    &message,
                );
            }
            observer.update(TransferUpdate {
                transferred_bytes: D::transferred(&cp),
                total_bytes: D::file_size(&cp),
                status: status::FAILED.into(),
                message,
                retry_count: D::retry_count(&cp),
                verify_summary: None,
                verified_sha256: None,
                done_ranges: None,
                failure: Some(failure),
            });
            false
        }
    }
}
