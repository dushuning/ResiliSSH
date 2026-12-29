//! 给人看的结论：失败原因、校验摘要、进度里程碑、被跳过的条目。
//! 只负责措辞和写活动日志，不决定传输怎么做。

use crate::activity;
use crate::sftp::{self, format_remote_sftp_error, DownloadError, FinalVerification, UploadError};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub fn format_upload_failure(err: &UploadError, remote_path: &str, retry_count: u32) -> String {
    let body = match err {
        UploadError::HashMismatch => crate::tr!(
            "SHA-256 校验未通过，远端文件已删除，请重新上传",
            "SHA-256 verification failed; the remote file was deleted, please upload again"
        )
        .to_string(),
        UploadError::InvalidRemotePath(msg) => {
            crate::tr!(
                format!("远端路径错误：{remote_path} — {msg}"),
                format!("Remote path error: {remote_path} — {msg}")
            )
        }
        UploadError::RemoteLargerThanLocal { remote, local } => {
            crate::tr!(
                format!(
                    "远端路径错误：{remote_path} — 远端文件（{remote} 字节）大于本地文件（{local} 字节）"
                ),
                format!(
                    "Remote path error: {remote_path} — remote file ({remote} bytes) is larger than the local file ({local} bytes)"
                )
            )
        }
        UploadError::ResumeBoundaryMismatch { offset } => {
            crate::tr!(
                format!(
                    "远端路径错误：{remote_path} — 续传边界校验失败（offset={offset}），建议清除断点后重试"
                ),
                format!(
                    "Remote path error: {remote_path} — resume boundary verification failed (offset={offset}); clear the checkpoint and retry"
                )
            )
        }
        UploadError::SftpProtocol(error) => {
            format_remote_sftp_error(&error.to_string(), remote_path)
        }
        UploadError::Sftp(detail) => {
            if sftp::is_remote_path_message(detail) {
                detail.clone()
            } else {
                format_remote_sftp_error(detail, remote_path)
            }
        }
        _ => err.to_string(),
    };
    crate::tr!(
        format!("{body}（已累计自动重试 {retry_count} 次）"),
        format!("{body} (auto-retried {retry_count} times)")
    )
}

pub fn format_download_failure(err: &DownloadError, remote_path: &str, retry_count: u32) -> String {
    let body = match err {
        DownloadError::HashMismatch => crate::tr!(
            "SHA-256 校验未通过，本地文件已删除，请重新下载",
            "SHA-256 verification failed; the local file was deleted, please download again"
        )
        .to_string(),
        DownloadError::InvalidRemotePath(msg) | DownloadError::RemoteNotAFile(msg) => {
            crate::tr!(
                format!("远端路径错误：{remote_path} — {msg}"),
                format!("Remote path error: {remote_path} — {msg}")
            )
        }
        DownloadError::SftpProtocol(error) => {
            format_remote_sftp_error(&error.to_string(), remote_path)
        }
        DownloadError::Sftp(detail) => {
            if sftp::is_remote_path_message(detail) {
                detail.clone()
            } else {
                format_remote_sftp_error(detail, remote_path)
            }
        }
        _ => err.to_string(),
    };
    crate::tr!(
        format!("{body}（已累计自动重试 {retry_count} 次）"),
        format!("{body} (auto-retried {retry_count} times)")
    )
}

/// 结果页和回执上的校验说明。必须如实反映实际做过的校验：没有做整文件哈希时不能写「SHA-256 一致」。
pub fn completed_verify_summary(
    strict_chunk_verify: bool,
    verification: FinalVerification,
) -> String {
    match (verification, strict_chunk_verify) {
        (FinalVerification::WholeFileHash(_), true) => crate::tr!(
            "校验通过 · 逐块校验 + SHA-256 一致",
            "Verified · per-chunk check + SHA-256 match"
        ),
        (FinalVerification::WholeFileHash(_), false) => {
            crate::tr!("校验通过 · SHA-256 一致", "Verified · SHA-256 match")
        }
        // 只在服务器算不了哈希、且一口气传完时出现（见 sftp::transfer_common::CleanRun）。
        (FinalVerification::ChunksOnly, _) => crate::tr!(
            "校验通过 · 逐块校验（服务器不支持整文件哈希）",
            "Verified · per-chunk check (server cannot hash the whole file)"
        ),
    }
    .to_string()
}

/// 日志页里最多列出几个被跳过的条目；再多只报数量，完整清单在日志文件里（每个一行）。
pub const SKIPPED_ENTRIES_SHOWN: usize = 5;

/// 把「存在但不会传输」的条目写进活动日志：界面只提示数量，这里给出具体是哪些。
pub fn report_skipped_entries(skipped: &[String]) {
    if skipped.is_empty() {
        return;
    }
    let shown = skipped
        .iter()
        .take(SKIPPED_ENTRIES_SHOWN)
        .cloned()
        .collect::<Vec<_>>();
    let more = skipped.len() - shown.len();
    let suffix = if more > 0 {
        crate::tr!(
            format!(" 等 {} 项", skipped.len()),
            format!(" and {more} more")
        )
    } else {
        String::new()
    };
    activity::warn(
        activity::Category::Transfer,
        crate::tr!(
            format!(
                "以下条目不会传输（符号链接、特殊文件或无法识别的文件名）：{}{suffix}",
                shown.join("、")
            ),
            format!(
                "These entries will not be transferred (symbolic links, special files or undecodable names): {}{suffix}",
                shown.join(", ")
            )
        ),
    );
}

/// 把进度折算成里程碑写进活动日志：每 10% 一条，不逐块刷屏；
/// 首个进度（续传起点）只作为基准，不会一口气补记之前已完成的里程碑。
pub struct ProgressMilestones {
    /// 中英文动词分开存：里程碑在传输过程中逐条生成，需按生成时刻的界面语言取用。
    pub verb_zh: &'static str,
    pub verb_en: &'static str,
    pub last_decile: AtomicU64,
    pub verifying_logged: AtomicBool,
}

/// 尚未收到首个进度时的哨兵值。
pub const MILESTONE_UNSET: u64 = u64::MAX;

pub const MILESTONE_STEPS: u64 = 10;

impl ProgressMilestones {
    pub fn new(verb_zh: &'static str, verb_en: &'static str) -> Self {
        Self {
            verb_zh,
            verb_en,
            last_decile: AtomicU64::new(MILESTONE_UNSET),
            verifying_logged: AtomicBool::new(false),
        }
    }

    pub fn observe(&self, transferred: u64, total: u64, status: &str) {
        if status == "verifying" {
            if !self.verifying_logged.swap(true, Ordering::Relaxed) {
                activity::info(
                    activity::Category::Verify,
                    crate::tr!(
                        "数据已全部传完，开始全文件 SHA-256 校验",
                        "All data transferred, starting full-file SHA-256 verification"
                    ),
                );
            }
            return;
        }
        if total == 0 {
            return;
        }
        let decile = transferred.saturating_mul(MILESTONE_STEPS) / total;
        let prev = self.last_decile.load(Ordering::Relaxed);
        if prev == MILESTONE_UNSET {
            self.last_decile.store(decile, Ordering::Relaxed);
            return;
        }
        if decile > prev && decile < MILESTONE_STEPS {
            self.last_decile.store(decile, Ordering::Relaxed);
            activity::info(
                activity::Category::Transfer,
                crate::tr!(
                    format!(
                        "已{} {}%（{} / {}）",
                        self.verb_zh,
                        decile * MILESTONE_STEPS,
                        activity::format_bytes(transferred),
                        activity::format_bytes(total)
                    ),
                    format!(
                        "{} {}% ({} / {})",
                        self.verb_en,
                        decile * MILESTONE_STEPS,
                        activity::format_bytes(transferred),
                        activity::format_bytes(total)
                    )
                ),
            );
        }
    }
}
