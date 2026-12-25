use crate::sftp::{ConnectError, DownloadError, TransferFailure, UploadError};
use serde::Serialize;

/// IPC 拒绝与异步失败事件共用分类；message 只用于展示，不作为控制流输入。
#[derive(Debug, Serialize)]
pub struct CommandError {
    pub message: String,
    #[serde(flatten)]
    pub failure: TransferFailure,
}

impl CommandError {
    /// 补充路径上下文时保留分类，禁止先转成字符串再重新猜测。
    pub fn with_message(mut self, message: String) -> Self {
        self.message = message;
        self
    }
}

impl From<String> for CommandError {
    fn from(message: String) -> Self {
        // 尚未迁移的辅助函数没有类型证据，明确标记未分类，不能猜测凭据/路径故障。
        Self {
            message,
            failure: TransferFailure::new("request_failed", false, "inspect_error"),
        }
    }
}
impl From<&str> for CommandError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}
impl From<UploadError> for CommandError {
    fn from(error: UploadError) -> Self {
        Self {
            message: error.to_string(),
            failure: error.failure(),
        }
    }
}
impl From<DownloadError> for CommandError {
    fn from(error: DownloadError) -> Self {
        Self {
            message: error.to_string(),
            failure: error.failure(),
        }
    }
}
impl From<ConnectError> for CommandError {
    fn from(error: ConnectError) -> Self {
        Self {
            message: error.to_string(),
            failure: crate::sftp::connection_failure(&error),
        }
    }
}
impl From<ssh2::Error> for CommandError {
    fn from(error: ssh2::Error) -> Self {
        Self {
            message: error.to_string(),
            failure: crate::sftp::protocol_failure(&error),
        }
    }
}
impl From<std::io::Error> for CommandError {
    fn from(error: std::io::Error) -> Self {
        Self {
            message: error.to_string(),
            failure: TransferFailure::new("local_io", false, "check_local_path"),
        }
    }
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_error_retains_protocol_identity_when_adding_path_context() {
        let error = CommandError::from(ssh2::Error::new(
            ssh2::ErrorCode::SFTP(3),
            "server diagnostic",
        ))
        .with_message("Remote path /auth/readme: server diagnostic".into());
        let value = serde_json::to_value(error).unwrap();
        assert_eq!(value["code"], "remote_permission_denied");
        assert_eq!(value["retryable"], false);
        assert_eq!(
            value["message"],
            "Remote path /auth/readme: server diagnostic"
        );
        assert!(
            value.get("failure").is_none(),
            "IPC errors have a flat wire contract"
        );
    }

    #[test]
    fn unknown_strings_are_not_classified_as_authentication_or_remote_errors() {
        let error = CommandError::from("No such file in local /auth directory");
        assert_eq!(error.failure.code, "request_failed");
        let local = CommandError::from(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert_eq!(local.failure.code, "local_io");
    }
}
