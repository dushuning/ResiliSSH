use crate::checkpoint::{AuthKind, CheckpointStatus};
use crate::checkpoint_store::{self, StoredCheckpoint};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadCheckpoint {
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
    pub remote_mtime: Option<u64>,
    pub downloaded_bytes: u64,
    #[serde(default)]
    pub verified_bytes: u64,
    #[serde(default)]
    pub retry_count: u32,
    #[serde(default)]
    pub failure_reason: Option<String>,
    pub status: CheckpointStatus,
    /// 是否先写同目录的临时文件、校验通过后再换成正式文件。旧版本留下的断点没有这个字段（false），
    /// 它们的半截数据就在正式文件里，必须按原方式续传完。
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

impl StoredCheckpoint for DownloadCheckpoint {
    const LEGACY_FILE: &'static str = "download-checkpoint.json";
    const TASK_DIR: &'static str = "download-tasks";
    fn id(&self) -> &str {
        &self.id
    }
    fn set_id(&mut self, id: String) {
        self.id = id;
    }
}

pub fn save_download_checkpoint(checkpoint: &DownloadCheckpoint) -> Result<(), String> {
    checkpoint_store::save(checkpoint)
}

/// 所有未清除的下载断点，最近更新的在前。图形界面每个任务一份。
pub fn list_download_checkpoints() -> Vec<DownloadCheckpoint> {
    checkpoint_store::list()
}

/// 删除指定的断点文件。
pub fn remove_download_checkpoint(id: &str) -> Result<(), String> {
    checkpoint_store::remove::<DownloadCheckpoint>(id)
}

/// 单槽位读取：命令行工具给每个任务一个独立的断点目录，目录里只有这一份。
pub fn load_download_checkpoint() -> Result<Option<DownloadCheckpoint>, String> {
    checkpoint_store::load_legacy()
}

/// 单槽位清除，与 `load_download_checkpoint` 配对。
pub fn clear_download_checkpoint() -> Result<(), String> {
    remove_download_checkpoint("")
}
