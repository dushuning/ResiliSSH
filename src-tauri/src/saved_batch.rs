//! 批量描述与进度一起原子落盘：不能把 WebView 配额或两次写入的间隙变成恢复盲区。
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "saved-batch.json";
const FORMAT_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BatchServer {
    profile_id: String,
    host: String,
    port: u16,
    username: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchFile {
    path: String,
    rel_dir: String,
    size: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileStatus {
    Pending,
    Done,
    Failed,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Upload,
    Download,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SavedBatch {
    version: u32,
    direction: Direction,
    server: BatchServer,
    base_dir: String,
    roots: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    excluded: Vec<String>,
    post_command: String,
    reliable: bool,
    files: Vec<BatchFile>,
    completed_before: usize,
    statuses: Vec<FileStatus>,
}

impl SavedBatch {
    /// 拒绝不完整清单，防止带着错位状态继续文件；未知格式由用户保留处理，不静默删除。
    fn validate(&self) -> Result<(), String> {
        if self.version != FORMAT_VERSION
            || self.files.is_empty()
            || self.files.len() > crate::local_files::MAX_EXPANDED_FILES
            || self.excluded.len() > crate::local_files::MAX_EXPANDED_FILES
            || self.files.len() != self.statuses.len()
            || self.server.profile_id.is_empty()
            || self.server.host.is_empty()
            || self.server.username.is_empty()
            || self.server.port == 0
            || self.base_dir.is_empty()
            || self.files.iter().any(|f| {
                f.path.is_empty()
                    || std::path::Path::new(&f.rel_dir).components().any(|p| {
                        matches!(
                            p,
                            std::path::Component::ParentDir
                                | std::path::Component::RootDir
                                | std::path::Component::Prefix(_)
                        )
                    })
            })
        {
            return Err(crate::tr!("批量恢复记录不完整或版本不兼容，原文件已保留。", "The batch recovery record is incomplete or incompatible; the original file was preserved.").into());
        }
        Ok(())
    }
}

#[tauri::command(async)]
pub fn save_batch(batch: SavedBatch) -> Result<(), String> {
    batch.validate()?;
    let _guard = crate::storage::lock_store()?;
    crate::storage::write_json_file(FILE_NAME, &batch)?;
    log::debug!("batch_saved files={}", batch.files.len());
    Ok(())
}

#[tauri::command(async)]
pub fn load_batch() -> Result<Option<SavedBatch>, String> {
    let _guard = crate::storage::lock_store()?;
    let bytes = match std::fs::read(crate::storage::app_data_dir().join(FILE_NAME)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let batch: SavedBatch = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    batch.validate()?;
    Ok(Some(batch))
}

#[tauri::command(async)]
pub fn clear_batch() -> Result<(), String> {
    let _guard = crate::storage::lock_store()?;
    match std::fs::remove_file(crate::storage::app_data_dir().join(FILE_NAME)) {
        Ok(()) => {
            log::info!("batch_cleared");
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn record() -> serde_json::Value {
        serde_json::json!({"version":1,"direction":"upload","server":{"profileId":"test","host":"host","port":22,"username":"user"},"baseDir":"/data/","roots":["/tmp/a"],"postCommand":"","reliable":true,"files":[{"path":"/tmp/a","rel_dir":"","size":1}],"completedBefore":0,"statuses":["pending"]})
    }
    #[test]
    fn recovery_requires_matching_statuses_and_safe_relative_paths() {
        let valid: SavedBatch = serde_json::from_value(record()).unwrap();
        valid.validate().unwrap();
        let mut wrong = record();
        wrong["statuses"] = serde_json::json!([]);
        assert!(serde_json::from_value::<SavedBatch>(wrong)
            .unwrap()
            .validate()
            .is_err());
        let mut traversal = record();
        traversal["files"][0]["rel_dir"] = serde_json::json!("../escape");
        assert!(serde_json::from_value::<SavedBatch>(traversal)
            .unwrap()
            .validate()
            .is_err());
    }
    #[test]
    fn old_records_default_to_no_exclusions_and_new_records_round_trip() {
        let old: SavedBatch = serde_json::from_value(record()).unwrap();
        assert!(old.excluded.is_empty());
        let mut value = record();
        value["excluded"] = serde_json::json!(["/tmp/removed"]);
        let parsed: SavedBatch = serde_json::from_value(value).unwrap();
        parsed.validate().unwrap();
        assert_eq!(
            serde_json::to_value(parsed).unwrap()["excluded"],
            serde_json::json!(["/tmp/removed"])
        );
    }

    #[test]
    fn secrets_cannot_accidentally_enter_recovery_record() {
        let mut value = record();
        value["server"]["password"] = serde_json::json!("not-a-real-secret");
        assert!(serde_json::from_value::<SavedBatch>(value).is_err());
    }
}
