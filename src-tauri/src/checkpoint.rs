use crate::checkpoint_store::{self, StoredCheckpoint};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    Password,
    PrivateKey,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadCheckpoint {
    /// 这份断点的标识，也是它的文件名（见 checkpoint_store）。旧版本的单一断点和命令行工具的断点为空。
    #[serde(default)]
    pub id: String,
    pub local_path: String,
    pub remote_path: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth_kind: AuthKind,
    pub key_path: Option<String>,
    pub file_size: u64,
    #[serde(default)]
    pub local_mtime: Option<u64>,
    pub uploaded_bytes: u64,
    /// 已通过逐块 SHA-256 校验的安全续传位置（仅从此处之后续传）。
    #[serde(default)]
    pub verified_bytes: u64,
    #[serde(default)]
    pub retry_count: u32,
    #[serde(default)]
    pub failure_reason: Option<String>,
    pub status: CheckpointStatus,
    /// 是否先写同目录的临时文件、校验通过后再替换目标。旧版本留下的断点没有这个字段（false），
    /// 它们的半截数据就在目标文件里，必须按原方式续传完，否则已传进度会丢失。
    #[serde(default)]
    pub staged: bool,
    /// 目标端现有的每一块是否都经过了读回比对（弱网可靠模式）。只要有一块是在快速模式下写的就是 false，
    /// 此时即使后来切到可靠模式续传，结束时也不能跳过整文件哈希。旧断点没有这个字段，按 false（最保守）处理。
    #[serde(default)]
    pub all_chunks_verified: bool,
    /// 已完成的字节区间。并行传输时各连接传文件的不同部分，进度不再是「开头连续的一段」。
    /// 旧断点没有这个字段（空），此时以 verified_bytes 表示的开头一段为准。
    #[serde(default)]
    pub done_ranges: crate::sftp::RangeSet,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointStatus {
    InProgress,
    Failed,
    Completed,
}

impl Default for UploadCheckpoint {
    fn default() -> Self {
        Self {
            id: String::new(),
            local_path: String::new(),
            remote_path: String::new(),
            host: String::new(),
            port: 22,
            username: String::new(),
            auth_kind: AuthKind::Password,
            key_path: None,
            file_size: 0,
            local_mtime: None,
            uploaded_bytes: 0,
            verified_bytes: 0,
            retry_count: 0,
            failure_reason: None,
            status: CheckpointStatus::InProgress,
            staged: false,
            all_chunks_verified: false,
            done_ranges: Default::default(),
        }
    }
}

pub fn file_fingerprint(path: &Path) -> Result<(u64, u64), String> {
    let meta = fs::metadata(path).map_err(|e| e.to_string())?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Ok((meta.len(), mtime))
}

impl StoredCheckpoint for UploadCheckpoint {
    const LEGACY_FILE: &'static str = "upload-checkpoint.json";
    const TASK_DIR: &'static str = "upload-tasks";
    fn id(&self) -> &str {
        &self.id
    }
    fn set_id(&mut self, id: String) {
        self.id = id;
    }
}

/// 断点文件让应用重启后仍可续传，避免大文件因中断从头再来。保存到这份断点自己的文件里。
pub fn save_checkpoint(checkpoint: &UploadCheckpoint) -> Result<(), String> {
    checkpoint_store::save(checkpoint)
}

/// 所有未清除的上传断点，最近更新的在前。图形界面每个任务一份。
pub fn list_checkpoints() -> Vec<UploadCheckpoint> {
    checkpoint_store::list()
}

/// 删除指定的断点文件。
pub fn remove_checkpoint(id: &str) -> Result<(), String> {
    checkpoint_store::remove::<UploadCheckpoint>(id)
}

/// 单槽位读取：命令行工具给每个任务一个独立的断点目录，目录里只有这一份。
pub fn load_checkpoint() -> Result<Option<UploadCheckpoint>, String> {
    checkpoint_store::load_legacy()
}

/// 单槽位清除，与 `load_checkpoint` 配对。
pub fn clear_checkpoint() -> Result<(), String> {
    remove_checkpoint("")
}
