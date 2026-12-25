use super::{ConnectError, DownloadError, UploadError};
use serde::Serialize;

/// IPC 错误语义独立于 Display 文案；旧断点和历史格式不在此次迁移中改写。
#[derive(Clone, Debug, Serialize)]
pub struct TransferFailure {
    pub code: &'static str,
    pub retryable: bool,
    pub action: &'static str,
}

impl TransferFailure {
    pub(crate) fn new(code: &'static str, retryable: bool, action: &'static str) -> Self {
        Self {
            code,
            retryable,
            action,
        }
    }
}

/// 优先用 SFTP 协议状态码判定；通用 Failure 无法区分磁盘满与临时失败，保留重试策略。
pub fn protocol_failure(error: &ssh2::Error) -> TransferFailure {
    const SSH_FX_NO_SUCH_FILE: i32 = 2;
    const SSH_FX_PERMISSION_DENIED: i32 = 3;
    const SSH_FX_OP_UNSUPPORTED: i32 = 8;
    const SSH_FX_NO_SUCH_PATH: i32 = 10;
    const SSH_FX_FILE_ALREADY_EXISTS: i32 = 11;
    const SSH_FX_WRITE_PROTECT: i32 = 12;
    const SSH_FX_DIR_NOT_EMPTY: i32 = 18;
    const SSH_FX_NOT_A_DIRECTORY: i32 = 19;
    const SSH_FX_INVALID_FILENAME: i32 = 20;
    const SSH_FX_LINK_LOOP: i32 = 21;
    const SSH_FX_NO_SPACE_ON_FILESYSTEM: i32 = 14;
    const SSH_FX_QUOTA_EXCEEDED: i32 = 15;
    match error.code() {
        ssh2::ErrorCode::SFTP(SSH_FX_NO_SUCH_FILE | SSH_FX_NO_SUCH_PATH) => {
            TransferFailure::new("remote_not_found", false, "check_remote_path")
        }
        ssh2::ErrorCode::SFTP(SSH_FX_PERMISSION_DENIED | SSH_FX_WRITE_PROTECT) => {
            TransferFailure::new("remote_permission_denied", false, "check_remote_path")
        }
        ssh2::ErrorCode::SFTP(
            SSH_FX_FILE_ALREADY_EXISTS
            | SSH_FX_DIR_NOT_EMPTY
            | SSH_FX_NOT_A_DIRECTORY
            | SSH_FX_INVALID_FILENAME
            | SSH_FX_LINK_LOOP,
        ) => TransferFailure::new("invalid_remote_path", false, "check_remote_path"),
        ssh2::ErrorCode::SFTP(SSH_FX_OP_UNSUPPORTED) => {
            TransferFailure::new("remote_unsupported", false, "check_remote_path")
        }
        ssh2::ErrorCode::SFTP(SSH_FX_NO_SPACE_ON_FILESYSTEM | SSH_FX_QUOTA_EXCEEDED) => {
            TransferFailure::new("remote_storage_full", false, "check_remote_space")
        }
        _ => TransferFailure::new("protocol_failure", true, "retry"),
    }
}

/// ssh2 的 Read/Write 实现把原始协议码转换为 ErrorKind，Other 已无法无损还原；仅对它保留旧兜底。
fn remote_io_failure(error: &std::io::Error) -> TransferFailure {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::NotFound => TransferFailure::new("remote_not_found", false, "check_remote_path"),
        ErrorKind::PermissionDenied => {
            TransferFailure::new("remote_permission_denied", false, "check_remote_path")
        }
        ErrorKind::AlreadyExists | ErrorKind::InvalidInput => {
            TransferFailure::new("invalid_remote_path", false, "check_remote_path")
        }
        ErrorKind::Other => TransferFailure::new(
            "remote_io_unclassified",
            !super::errors::is_permanent_sftp_error(&error.to_string()),
            "inspect_error",
        ),
        _ => TransferFailure::new("remote_io_interrupted", true, "retry"),
    }
}

pub(crate) fn connection_failure(error: &ConnectError) -> TransferFailure {
    let code = match error {
        ConnectError::AuthRejected(_) => "authentication_rejected",
        ConnectError::HostKeyUnknown(_) => "host_key_unknown",
        ConnectError::HostKeyChanged(_) => "host_key_changed",
        ConnectError::HostKeyCheck(_) => "host_key_check_failed",
        ConnectError::JumpForwardDenied(_) => "jump_forward_denied",
        ConnectError::Jump { source, .. } => return connection_failure(source),
        _ => "connection_interrupted",
    };
    let action = match code {
        "authentication_rejected" => "check_credentials",
        "host_key_unknown" | "host_key_changed" | "host_key_check_failed" => "check_host_key",
        "jump_forward_denied" => "check_jump_host",
        _ => "retry",
    };
    TransferFailure::new(code, !error.is_permanent(), action)
}

impl UploadError {
    /// 穷尽匹配使新增引擎错误必须显式选择 IPC 语义，避免文案变化改变前端控制流。
    pub fn failure(&self) -> TransferFailure {
        let (code, action) = match self {
            Self::Connect(error) => return connection_failure(error),
            Self::SftpProtocol(error) => return protocol_failure(error),
            Self::RemoteIo(error) => return remote_io_failure(error),
            Self::VerifyReadFailed(error) => return error.failure(),
            Self::Sftp(raw) => {
                return TransferFailure::new(
                    "legacy_sftp_failure",
                    !super::errors::is_permanent_sftp_error(raw),
                    "inspect_error",
                )
            }
            Self::Cancelled => ("cancelled", "none"),
            Self::InvalidRemotePath(_) | Self::RemoteLargerThanLocal { .. } => {
                ("invalid_remote_path", "check_remote_path")
            }
            Self::ResumeBoundaryMismatch { .. } => ("resume_boundary_mismatch", "restart_transfer"),
            Self::SizeMismatch { .. } => ("size_mismatch", "restart_transfer"),
            Self::HashMismatch => ("hash_mismatch", "restart_transfer"),
            Self::ChunkVerifyMismatch { .. } => {
                return TransferFailure::new("chunk_mismatch", true, "retry")
            }
            Self::LocalIo(_) => ("local_io", "check_local_path"),
            Self::LocalFileChanged => ("source_changed", "restart_transfer"),
            Self::RemoteStorageFull { .. } => ("remote_storage_full", "check_remote_space"),
        };
        TransferFailure::new(code, false, action)
    }
}

impl DownloadError {
    pub fn failure(&self) -> TransferFailure {
        let (code, action) = match self {
            Self::Connect(error) => return connection_failure(error),
            Self::SftpProtocol(error) => return protocol_failure(error),
            Self::RemoteIo(error) => return remote_io_failure(error),
            Self::VerifyReadFailed(error) => return error.failure(),
            Self::Sftp(raw) => {
                return TransferFailure::new(
                    "legacy_sftp_failure",
                    !super::errors::is_permanent_sftp_error(raw),
                    "inspect_error",
                )
            }
            Self::Cancelled => ("cancelled", "none"),
            Self::InvalidRemotePath(_) | Self::RemoteNotAFile(_) => {
                ("invalid_remote_path", "check_remote_path")
            }
            Self::InvalidLocalPath(_) | Self::LocalLargerThanRemote { .. } => {
                ("invalid_local_path", "check_local_path")
            }
            Self::ResumeBoundaryMismatch { .. } => ("resume_boundary_mismatch", "restart_transfer"),
            Self::SizeMismatch { .. } => ("size_mismatch", "restart_transfer"),
            Self::HashMismatch => ("hash_mismatch", "restart_transfer"),
            Self::ChunkVerifyMismatch { .. } => {
                return TransferFailure::new("chunk_mismatch", true, "retry")
            }
            Self::LocalIo(_) => ("local_io", "check_local_path"),
            Self::RemoteFileChanged => ("source_changed", "restart_transfer"),
        };
        TransferFailure::new(code, false, action)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_codes_override_misleading_or_localized_text() {
        for message in ["Timed out", "权限不足", "/data/auth/No space left"] {
            let denied = ssh2::Error::new(ssh2::ErrorCode::SFTP(3), message);
            assert_eq!(protocol_failure(&denied).code, "remote_permission_denied");
            assert!(!protocol_failure(&denied).retryable);
            let network = ssh2::Error::new(ssh2::ErrorCode::Session(-7), message);
            assert!(protocol_failure(&network).retryable);
        }
        for status in [2, 3, 8, 10, 11, 12, 14, 15, 18, 19, 20, 21] {
            let error = ssh2::Error::new(
                ssh2::ErrorCode::SFTP(status),
                "Translated server diagnostic",
            );
            assert!(
                !protocol_failure(&error).retryable,
                "status {status} must stop retrying"
            );
        }
        let ambiguous = ssh2::Error::new(ssh2::ErrorCode::SFTP(4), "Failure");
        assert!(protocol_failure(&ambiguous).retryable);
    }

    #[test]
    fn remote_io_and_verification_context_keep_type_based_retry_decisions() {
        use std::io::{Error, ErrorKind};
        let timeout = UploadError::VerifyReadFailed(Box::new(UploadError::RemoteIo(Error::new(
            ErrorKind::TimedOut,
            "Permission denied in /auth",
        ))));
        assert!(timeout.failure().retryable);
        assert_eq!(timeout.failure().code, "remote_io_interrupted");
        let denied = DownloadError::VerifyReadFailed(Box::new(DownloadError::RemoteIo(
            Error::new(ErrorKind::PermissionDenied, "Timed out"),
        )));
        assert!(!denied.failure().retryable);
        assert_eq!(denied.failure().code, "remote_permission_denied");
        let protocol = UploadError::VerifyReadFailed(Box::new(UploadError::SftpProtocol(
            ssh2::Error::new(ssh2::ErrorCode::SFTP(3), "different language"),
        )));
        assert_eq!(protocol.failure().code, "remote_permission_denied");
        // ssh2 currently loses codes when producing Other: preserve the legacy stop rule until the dependency can retain them.
        assert!(!remote_io_failure(&Error::other("Permission denied")).retryable);
    }

    #[test]
    fn typed_failures_preserve_local_remote_and_jump_semantics() {
        assert_eq!(
            UploadError::LocalIo("No such file /auth".into())
                .failure()
                .code,
            "local_io"
        );
        assert_eq!(
            DownloadError::RemoteFileChanged.failure().code,
            "source_changed"
        );
        let auth = UploadError::Connect(ConnectError::Jump {
            hop: "jump".into(),
            source: Box::new(ConnectError::AuthRejected("timeout".into())),
        });
        assert_eq!(auth.failure().action, "check_credentials");
        assert!(!auth.failure().retryable);
        assert_eq!(
            serde_json::to_value(UploadError::HashMismatch.failure()).unwrap(),
            serde_json::json!({"code":"hash_mismatch","retryable":false,"action":"restart_transfer"})
        );
    }
}
