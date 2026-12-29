//! 开始传输前的预检：远端（或本地）现在是什么状态、这次传输会做什么。
//! 结论决定界面上的提示和确认：新建、续传、覆盖、已经相同、空间不足、无法安全替换等。

use crate::activity;
use crate::checkpoint::list_checkpoints;
use crate::command_error::CommandError;
use crate::connection::{build_connection_config, ConnectionRequest};
use crate::download_checkpoint::list_download_checkpoints;
use crate::resume::{file_name_of, path_matches_checkpoint, FAILURE_HASH_MISMATCH};
use crate::sftp::{
    self, bytes_needed, local_free_bytes, local_sha256, remote_file_name, remote_free_bytes,
    remote_parent_status, remote_sha256, resolve_local_path, resolve_remote_path,
    resolve_upload_target, DownloadError,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Deserialize)]
pub struct ProbeUploadRequest {
    /// 连接参数在 JSON 里与本结构的字段平铺在一起，定义只有 ConnectionRequest 一份。
    #[serde(flatten)]
    pub connection: ConnectionRequest,
    pub local_path: String,
    pub remote_path: String,
}

#[derive(Clone, Serialize)]
pub struct RemoteUploadProbe {
    pub resolved_remote_path: String,
    pub remote_exists: bool,
    pub remote_size: u64,
    pub local_size: u64,
    pub verified_bytes: u64,
    pub verified_sha256: Option<String>,
    pub action: String,
    pub message: String,
}

#[derive(Debug, Deserialize)]
pub struct ProbeDownloadRequest {
    /// 连接参数在 JSON 里与本结构的字段平铺在一起，定义只有 ConnectionRequest 一份。
    #[serde(flatten)]
    pub connection: ConnectionRequest,
    pub local_path: String,
    pub remote_path: String,
}

#[derive(Clone, Serialize)]
pub struct RemoteDownloadProbe {
    pub resolved_local_path: String,
    pub resolved_remote_path: String,
    pub remote_exists: bool,
    pub remote_size: u64,
    pub local_size: u64,
    pub verified_bytes: u64,
    pub verified_sha256: Option<String>,
    pub action: String,
    pub message: String,
}

/// 预检结论：目标已存在且服务器无法安全替换它。前端据此在开始前拦下（见 src/app/transfer.ts）。
pub const PROBE_ACTION_REPLACE_UNAVAILABLE: &str = "replace_unavailable";

enum Preflight {
    Identical { message: String, sha256: String },
    InsufficientSpace(String),
}

impl Preflight {
    fn into_action(self, verified_sha256: &mut Option<String>) -> (&'static str, String) {
        match self {
            Self::Identical { message, sha256 } => {
                *verified_sha256 = Some(sha256);
                ("identical", message)
            }
            Self::InsufficientSpace(message) => ("insufficient_space", message),
        }
    }
}

/// 上传预检中优先于续传/覆盖判断的两种结论：远端已是同一个文件（无需上传），
/// 或远端空间不足（传到一半才失败不如现在就告诉用户）。都不成立时返回 None 走原流程。
#[expect(
    clippy::too_many_arguments,
    reason = "两个方向的预检合并时改为传结构体；届时此标注会因不再触发而报错，提醒删除"
)]
fn upload_preflight(
    session: &ssh2::Session,
    sftp: &ssh2::Sftp,
    local_path: &std::path::Path,
    remote_path: &str,
    local_size: u64,
    remote_size: u64,
    reusable_bytes: u64,
    verified_bytes: u64,
) -> Option<Preflight> {
    if let Some(hash) = matching_sha256(
        session,
        remote_path,
        local_path,
        local_size,
        remote_size,
        verified_bytes,
    ) {
        activity::info(
            activity::Category::Verify,
            crate::tr!(
                format!("远端 {remote_path} 与本地文件 SHA-256 一致，无需上传"),
                format!("{remote_path} already matches the local file (SHA-256); skipping upload")
            ),
        );
        return Some(Preflight::Identical {
            message: crate::tr!(
                "远端已有完全相同的文件（SHA-256 一致），无需上传",
                "The server already has an identical file (SHA-256 match); no upload needed"
            )
            .into(),
            sha256: hash,
        });
    }

    let free = remote_free_bytes(session, sftp, remote_path)?;
    let dir = remote_path
        .rsplit_once('/')
        .map_or("/", |(d, _)| if d.is_empty() { "/" } else { d });
    let needed = bytes_needed(local_size, reusable_bytes.max(verified_bytes));
    if free < needed {
        let message = crate::tr!(
            format!(
                "远端磁盘空间不足：{dir} 剩余 {}，还需要 {}",
                activity::format_bytes(free),
                activity::format_bytes(needed)
            ),
            format!(
                "Not enough space on the server: {} free in {dir}, {} needed",
                activity::format_bytes(free),
                activity::format_bytes(needed)
            )
        );
        activity::error(activity::Category::Transfer, message.clone());
        return Some(Preflight::InsufficientSpace(message));
    }
    None
}

/// 两端是否已是同一个文件。大小一致且没有进行中的续传才值得比对哈希——正在续传的文件
/// 两端大小本来就不同；任何一端算不出哈希（如服务器不允许执行命令）都按「不同」处理，照常传输。
pub(crate) fn matching_sha256(
    session: &ssh2::Session,
    remote_path: &str,
    local_path: &std::path::Path,
    source_size: u64,
    target_size: u64,
    verified_bytes: u64,
) -> Option<String> {
    let resuming = verified_bytes > 0 && verified_bytes < source_size;
    if source_size == 0 || target_size != source_size || resuming {
        return None;
    }
    let remote = remote_sha256(session, remote_path)?;
    (local_sha256(local_path)? == remote).then_some(remote)
}

/// 下载预检，与 upload_preflight 对称：本地已是同一个文件则无需下载；本地磁盘不够则现在就拦下。
fn download_preflight(
    session: &ssh2::Session,
    remote_path: &str,
    local_path: &std::path::Path,
    remote_size: u64,
    local_size: u64,
    reusable_bytes: u64,
    verified_bytes: u64,
) -> Option<Preflight> {
    if let Some(hash) = matching_sha256(
        session,
        remote_path,
        local_path,
        remote_size,
        local_size,
        verified_bytes,
    ) {
        activity::info(
            activity::Category::Verify,
            crate::tr!(
                format!(
                    "本地 {} 与远端文件 SHA-256 一致，无需下载",
                    local_path.display()
                ),
                format!(
                    "{} already matches the remote file (SHA-256); skipping download",
                    local_path.display()
                )
            ),
        );
        return Some(Preflight::Identical {
            message: crate::tr!(
                "本地已有完全相同的文件（SHA-256 一致），无需下载",
                "An identical file already exists locally (SHA-256 match); no download needed"
            )
            .into(),
            sha256: hash,
        });
    }

    let free = local_free_bytes(local_path)?;
    let needed = bytes_needed(remote_size, reusable_bytes.max(verified_bytes));
    if free < needed {
        let dir = local_path
            .parent()
            .map_or_else(|| "/".into(), |d| d.display().to_string());
        let message = crate::tr!(
            format!(
                "本地磁盘空间不足：{dir} 剩余 {}，还需要 {}",
                activity::format_bytes(free),
                activity::format_bytes(needed)
            ),
            format!(
                "Not enough local disk space: {} free in {dir}, {} needed",
                activity::format_bytes(free),
                activity::format_bytes(needed)
            )
        );
        activity::error(activity::Category::Transfer, message.clone());
        return Some(Preflight::InsufficientSpace(message));
    }
    None
}

pub fn probe_remote_upload(request: ProbeUploadRequest) -> Result<RemoteUploadProbe, CommandError> {
    if request.remote_path.trim().is_empty() {
        return Err(crate::tr!("请填写远端路径", "Please enter a remote path").into());
    }

    let local_path = PathBuf::from(&request.local_path);
    if !local_path.is_file() {
        return Err(crate::tr!("本地文件不存在", "Local file does not exist").into());
    }

    let local_size = std::fs::metadata(&local_path)
        .map_err(CommandError::from)?
        .len();
    let resolved_remote_path =
        resolve_remote_path(&request.remote_path, &local_path).map_err(CommandError::from)?;

    let config = build_connection_config(&request.connection)?;
    // 复用测试连接 / 上一次预检留下的会话，成功后再留给紧接着的传输线程：
    // 从点击开始到出现进度之间不必再为每一步各做一次完整握手。
    let (session, abort) = sftp::acquire_session(&config).map_err(CommandError::from)?;
    let probe = (|| -> Result<RemoteUploadProbe, CommandError> {
        let sftp = session.sftp().map_err(CommandError::from)?;

        let actual_remote_path = resolve_upload_target(sftp, &resolved_remote_path, &local_path)
            .map_err(CommandError::from)?;

        let parent_hint = remote_parent_status(sftp, &actual_remote_path);

        // 是否存在以 stat 成功为准而不是大小：0 字节的远端文件同样会被替换，也要走覆盖确认。
        let remote_stat = match sftp.stat(std::path::Path::new(&actual_remote_path)) {
            Ok(stat) => Some(stat),
            Err(error) if sftp::is_sftp_not_found(&error) => None,
            Err(error) => return Err(CommandError::from(error)),
        };
        let remote_exists = remote_stat.is_some();
        let remote_size = remote_stat.and_then(|stat| stat.size).unwrap_or(0);

        let checkpoints = list_checkpoints();
        let matching_checkpoint = checkpoints.iter().find(|cp| {
            cp.local_path == request.local_path
                && path_matches_checkpoint(
                    &cp.remote_path,
                    &actual_remote_path,
                    &request.remote_path,
                    file_name_of(&request.local_path),
                )
                && cp.host == request.connection.host
                && cp.port == request.connection.port
                && cp.username == request.connection.username
        });
        // 新传输先写临时文件；只有旧版本留下的断点仍直接写在目标文件里（见 UploadCheckpoint::staged）。
        let staged = matching_checkpoint.is_none_or(|cp| cp.staged);
        // 已在远端、可就地复用的字节。临时文件的大小不能算数：并行传输时各连接往文件的不同位置写，
        // 文件大小很快接近完整大小，实际写进去的却只有一部分；真正占了空间的以断点记录（verified_bytes）为准。
        // 旧版断点直接写目标文件，目标现有的字节会被原地覆盖，不需要额外空间。
        let reusable_bytes = if staged { 0 } else { remote_size };
        let verified_bytes = matching_checkpoint
            .map(|cp| {
                if cp.verified_bytes > 0 {
                    cp.verified_bytes
                } else {
                    cp.uploaded_bytes
                }
            })
            .unwrap_or(0);

        let preflight = upload_preflight(
            &session,
            sftp,
            &local_path,
            &actual_remote_path,
            local_size,
            remote_size,
            reusable_bytes,
            verified_bytes,
        );

        let mut verified_sha256 = None;
        let (action, message) = if let Some(outcome) = preflight {
            outcome.into_action(&mut verified_sha256)
        // 目标已存在时，新文件要靠服务器上的 mv 原子替换旧文件。只开放 SFTP 的服务器做不到，
        // 而「先删旧文件再改名」中途断线会让两份都丢，所以引擎宁可不替换。这一点必须现在就说：
        // 以前要等整个文件传完、校验完，才在最后一步报错。只在服务器明确答复「不能执行命令」时拦，
        // 没问出结果（如超时）不拦，避免弱网下误报。
        } else if remote_exists
            && staged
            && sftp::probe_exec(&session) == sftp::ExecSupport::Unavailable
        {
            log::warn!(
                "upload_preflight_replace_unavailable target={actual_remote_path} remote_size={remote_size}"
            );
            (
                PROBE_ACTION_REPLACE_UNAVAILABLE,
                crate::tr!(
                    "远端已有同名文件，而这台服务器只开放 SFTP、不允许执行命令，无法在不冒丢失旧文件风险的前提下替换它。旧文件未被改动",
                    "A file with this name already exists, and this server only allows SFTP (no command execution), so it cannot be replaced without risking the existing file. The existing file has not been touched"
                )
                .into(),
            )
        // 以下两个分支只看「属于这次传输」的断点：用全局断点的话，另一个文件留下的失败状态
        // 会让这次传输被报成「仅需重试校验」并跳过覆盖确认，实际却是整份重传、替换远端文件。
        } else if matching_checkpoint.is_some_and(|cp| {
            // 数据已全部到位、只差校验/替换（见 can_resume_from），无论上次是断网、取消还是退出。
            cp.file_size > 0
                && cp.uploaded_bytes >= cp.file_size
                && cp.failure_reason.as_deref() != Some(FAILURE_HASH_MISMATCH)
        }) {
            (
                "verify_retry",
                crate::tr!(
                    "传输已完成，仅需重试最终校验，无需从头重传",
                    "Transfer already complete; only the final verification will be retried, no full re-upload"
                )
                .into(),
            )
        } else if matching_checkpoint
            .is_some_and(|cp| cp.failure_reason.as_deref() == Some(FAILURE_HASH_MISMATCH))
        {
            (
                "full_reupload",
                crate::tr!(
                    "上次校验未通过，将从头重传；远端原文件在新文件校验通过前保持不变",
                    "Last verification failed; the file will be uploaded again from scratch, and the existing remote file stays untouched until the new one is verified"
                )
                .into(),
            )
        } else if verified_bytes > 0 && verified_bytes < local_size {
            (
                "resume",
                // 说「已完成多少」而不是「从哪里续传」：并行传输后已完成的部分不一定是文件开头连续的一段。
                crate::tr!(
                    format!(
                        "已完成 {}，将继续传输剩余部分",
                        activity::format_bytes(verified_bytes)
                    ),
                    format!(
                        "{} already transferred; the rest will be sent",
                        activity::format_bytes(verified_bytes)
                    )
                ),
            )
        } else if remote_exists && staged {
            (
                "overwrite",
                crate::tr!(
                    format!(
                        "远端已有文件（{}），传完并校验通过后才会替换，期间旧文件保持不变",
                        activity::format_bytes(remote_size)
                    ),
                    format!(
                        "Remote file already exists ({}); it is replaced only after the upload is verified, until then the old file stays untouched",
                        activity::format_bytes(remote_size)
                    )
                ),
            )
        } else if remote_exists {
            (
                "overwrite",
                crate::tr!(
                    format!("远端已有文件（{} 字节），将覆盖重传", remote_size),
                    format!(
                        "Remote file already exists ({}); it will be overwritten",
                        activity::format_bytes(remote_size)
                    )
                ),
            )
        } else {
            (
                "new",
                crate::tr!(
                    "远端无此文件，将新建上传",
                    "Remote file does not exist; a new upload will be created"
                )
                .into(),
            )
        };

        let message = if let Some(parent_msg) = parent_hint {
            crate::tr!(
                format!("{message}。{parent_msg}"),
                format!("{message}. {parent_msg}")
            )
        } else {
            message
        };

        Ok(RemoteUploadProbe {
            resolved_remote_path: actual_remote_path,
            remote_exists,
            remote_size,
            local_size,
            verified_bytes,
            verified_sha256,
            action: action.into(),
            message,
        })
    })();
    if probe.is_ok() {
        sftp::release_session(&config, session, abort);
    }
    probe
}

pub fn probe_remote_download(
    request: ProbeDownloadRequest,
) -> Result<RemoteDownloadProbe, CommandError> {
    if request.remote_path.trim().is_empty() {
        return Err(crate::tr!("请填写远端文件路径", "Please enter a remote file path").into());
    }
    if request.local_path.trim().is_empty() {
        return Err(crate::tr!("请填写本地保存路径", "Please enter a local save path").into());
    }

    let config = build_connection_config(&request.connection)?;
    // 复用测试连接 / 上一次预检留下的会话，成功后再留给紧接着的传输线程：
    // 从点击开始到出现进度之间不必再为每一步各做一次完整握手。
    let (session, abort) = sftp::acquire_session(&config).map_err(CommandError::from)?;
    let probe = (|| -> Result<RemoteDownloadProbe, CommandError> {
        let sftp = session.sftp().map_err(CommandError::from)?;

        let remote_path = request.remote_path.trim();
        let remote_stat = sftp.stat(std::path::Path::new(remote_path)).map_err(|e| {
            let message = crate::tr!(
                format!("远端路径错误：{remote_path} — 无法访问：{e}"),
                format!("Remote path error: {remote_path} — cannot access: {e}")
            );
            CommandError::from(e).with_message(message)
        })?;
        if !remote_stat.is_file() {
            return Err(CommandError::from(DownloadError::RemoteNotAFile(remote_path.to_string())).with_message(crate::tr!(
                format!("远端路径错误：{remote_path} — 请填写服务器上的文件路径，不能是目录"),
                format!(
                    "Remote path error: {remote_path} — enter a file path on the server, not a directory"
                )
            )));
        }
        let remote_size = remote_stat.size.unwrap_or(0);

        let file_name = remote_file_name(remote_path).map_err(CommandError::from)?;
        let resolved_local_path =
            resolve_local_path(&request.local_path, &file_name).map_err(CommandError::from)?;
        let local_size = match std::fs::metadata(&resolved_local_path) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(CommandError::from(error)),
        };

        let checkpoints = list_download_checkpoints();
        let matching_checkpoint = checkpoints.iter().find(|cp| {
            path_matches_checkpoint(
                &cp.local_path,
                &resolved_local_path,
                &request.local_path,
                &file_name,
            ) && cp.remote_path.trim() == remote_path
                && cp.host == request.connection.host
                && cp.port == request.connection.port
                && cp.username == request.connection.username
        });
        // 与上传对称：新下载先写临时文件，可续传的字节在临时文件里；旧版断点仍在正式文件里。
        let staged = matching_checkpoint.is_none_or(|cp| cp.staged);
        // 与上传预检相同：临时文件的大小不代表已写入的数据量，以断点记录为准。
        let reusable_bytes = if staged { 0 } else { local_size };
        let verified_bytes = matching_checkpoint
            .map(|cp| {
                if cp.verified_bytes > 0 {
                    cp.verified_bytes
                } else {
                    cp.downloaded_bytes
                }
            })
            .unwrap_or(0);

        let local_exists = local_size > 0;
        let preflight = download_preflight(
            &session,
            remote_path,
            std::path::Path::new(&resolved_local_path),
            remote_size,
            local_size,
            reusable_bytes,
            verified_bytes,
        );
        let mut verified_sha256 = None;
        let (action, message) = if let Some(outcome) = preflight {
            outcome.into_action(&mut verified_sha256)
        // 与上传预检相同：只看属于这次下载的断点，别的文件留下的失败状态不能影响这里的结论。
        } else if matching_checkpoint.is_some_and(|cp| {
            // 数据已全部到位、只差校验/替换（见 can_resume_from），无论上次是断网、取消还是退出。
            cp.file_size > 0
                && cp.downloaded_bytes >= cp.file_size
                && cp.failure_reason.as_deref() != Some(FAILURE_HASH_MISMATCH)
        }) {
            (
                "verify_retry",
                crate::tr!(
                    "传输已完成，仅需重试最终校验，无需从头重下",
                    "Transfer already complete; only the final verification will be retried, no full re-download"
                )
                .into(),
            )
        } else if matching_checkpoint
            .is_some_and(|cp| cp.failure_reason.as_deref() == Some(FAILURE_HASH_MISMATCH))
        {
            (
                "full_redownload",
                crate::tr!(
                    "上次校验未通过，将从头重下；本地原文件在新文件校验通过前保持不变",
                    "Last verification failed; the file will be downloaded again from scratch, and the existing local file stays untouched until the new one is verified"
                )
                .into(),
            )
        } else if verified_bytes > 0 && verified_bytes < remote_size {
            (
                "resume",
                // 说「已完成多少」而不是「从哪里续传」：并行传输后已完成的部分不一定是文件开头连续的一段。
                crate::tr!(
                    format!(
                        "已完成 {}，将继续传输剩余部分",
                        activity::format_bytes(verified_bytes)
                    ),
                    format!(
                        "{} already transferred; the rest will be sent",
                        activity::format_bytes(verified_bytes)
                    )
                ),
            )
        } else if local_exists && staged {
            (
                "overwrite",
                crate::tr!(
                    format!(
                        "本地已有同名文件（{}），下载并校验通过后才会替换，期间旧文件保持不变",
                        activity::format_bytes(local_size)
                    ),
                    format!(
                        "A local file with this name already exists ({}); it is replaced only after the download is verified, until then it stays untouched",
                        activity::format_bytes(local_size)
                    )
                ),
            )
        } else if local_exists {
            (
                "overwrite",
                crate::tr!(
                    format!("本地已有文件（{} 字节），将覆盖重下", local_size),
                    format!(
                        "Local file already exists ({}); it will be overwritten",
                        activity::format_bytes(local_size)
                    )
                ),
            )
        } else {
            (
                "new",
                crate::tr!(
                    "本地无此文件，将新建下载",
                    "Local file does not exist; a new download will be created"
                )
                .into(),
            )
        };

        Ok(RemoteDownloadProbe {
            resolved_local_path,
            resolved_remote_path: remote_path.to_string(),
            remote_exists: true,
            remote_size,
            local_size,
            verified_bytes,
            verified_sha256,
            action: action.into(),
            message,
        })
    })();
    if probe.is_ok() {
        sftp::release_session(&config, session, abort);
    }
    probe
}
