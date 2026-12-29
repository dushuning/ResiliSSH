//! 断点文件的存取，上传和下载共用。
//!
//! 以前每个方向只有一份断点：暂停一个传到 80% 的大文件后再传别的文件，新断点会直接覆盖旧的，
//! 旧任务的进度和临时文件就此作废。现在每个任务一份文件，放在各方向自己的子目录里，互不影响。
//!
//! 文件名就是断点的 id。旧版本留下的那份单一断点（以及命令行工具的断点，它给每个任务一个独立目录、
//! 目录里只有一份）没有 id，继续放在原来的固定文件名上，读写方式不变。

use crate::storage::{atomic_write, checkpoint_dir, read_checkpoint_file};
use serde::{de::DeserializeOwned, Serialize};
use std::fs;
use std::path::PathBuf;
use std::time::SystemTime;

const CHECKPOINT_EXTENSION: &str = "json";

/// 能被这套存储保存的断点。
pub trait StoredCheckpoint: Serialize + DeserializeOwned {
    /// 没有 id 的断点使用的固定文件名（旧版本的单一断点、命令行工具）。
    const LEGACY_FILE: &'static str;
    /// 有 id 的断点所在的子目录。
    const TASK_DIR: &'static str;
    fn id(&self) -> &str;
    fn set_id(&mut self, id: String);
}

fn task_dir<C: StoredCheckpoint>() -> PathBuf {
    checkpoint_dir().join(C::TASK_DIR)
}

fn legacy_path<C: StoredCheckpoint>() -> PathBuf {
    checkpoint_dir().join(C::LEGACY_FILE)
}

/// id 会成为文件名的一部分，只接受自己生成的那种形式（数字、字母、连字符），
/// 不让任何来源的字符串有机会带着 `/` 或 `..` 拼进路径。
fn is_safe_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn path_of<C: StoredCheckpoint>(id: &str) -> Result<PathBuf, String> {
    if id.is_empty() {
        return Ok(legacy_path::<C>());
    }
    if !is_safe_id(id) {
        return Err(format!("invalid checkpoint id: {id}"));
    }
    Ok(task_dir::<C>().join(format!("{id}.{CHECKPOINT_EXTENSION}")))
}

/// 保存断点。原子写：断点每完成一段都要落盘，写到一半崩溃不能留下损坏的文件。
pub fn save<C: StoredCheckpoint>(checkpoint: &C) -> Result<(), String> {
    let path = path_of::<C>(checkpoint.id())?;
    let json = serde_json::to_string_pretty(checkpoint).map_err(|e| e.to_string())?;
    atomic_write(&path, json.as_bytes())
}

/// 删除这份断点的文件；文件本来就不存在不算错误。
pub fn remove<C: StoredCheckpoint>(id: &str) -> Result<(), String> {
    let path = path_of::<C>(id)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => {
            log::warn!("checkpoint_remove_failed path={} error={e}", path.display());
            Err(e.to_string())
        }
    }
}

/// 没有 id 的那一份断点（旧版本的单一断点；命令行工具在自己的任务目录里也用它）。
pub fn load_legacy<C: StoredCheckpoint>() -> Result<Option<C>, String> {
    read_checkpoint_file(&legacy_path::<C>())
}

/// 所有已保存的断点，最近更新的排在前面。
/// 单个文件读不出来不影响其他断点：记日志后跳过（`read_checkpoint_file` 已带路径记录原因）。
pub fn list<C: StoredCheckpoint>() -> Vec<C> {
    list_with_times().into_iter().map(|(_, cp)| cp).collect()
}

/// 保留本次扫描拿到的修改时间，让启动恢复能跨方向选出最近的任务。
pub(crate) fn list_with_times<C: StoredCheckpoint>() -> Vec<(SystemTime, C)> {
    let mut found: Vec<(SystemTime, C)> = Vec::new();
    let modified = |path: &PathBuf| {
        fs::metadata(path)
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    };

    let legacy = legacy_path::<C>();
    if let Ok(Some(mut checkpoint)) = read_checkpoint_file::<C>(&legacy) {
        // 旧文件里即使写了 id 也不采信：它的位置决定了它没有 id，保存时才能写回原处。
        checkpoint.set_id(String::new());
        found.push((modified(&legacy), checkpoint));
    }

    let dir = task_dir::<C>();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return found;
        }
        Err(e) => {
            log::warn!("checkpoint_dir_unreadable path={} error={e}", dir.display());
            return found;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // 原子写留下的临时文件以 `.` 开头、以 `.tmp` 结尾，不是断点。
        let is_checkpoint = path
            .extension()
            .is_some_and(|ext| ext == CHECKPOINT_EXTENSION);
        let Some(id) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|id| is_checkpoint && is_safe_id(id))
        else {
            continue;
        };
        if let Ok(Some(mut checkpoint)) = read_checkpoint_file::<C>(&path) {
            // 以文件名为准：保存和删除都按 id 找文件，两者不一致的话这份断点就再也清不掉了。
            checkpoint.set_id(id.to_string());
            found.push((modified(&path), checkpoint));
        }
    }
    found.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Sample {
        #[serde(default)]
        id: String,
        name: String,
    }

    impl StoredCheckpoint for Sample {
        const LEGACY_FILE: &'static str = "sample-checkpoint.json";
        const TASK_DIR: &'static str = "sample-tasks";
        fn id(&self) -> &str {
            &self.id
        }
        fn set_id(&mut self, id: String) {
            self.id = id;
        }
    }

    fn sample(id: &str, name: &str) -> Sample {
        Sample {
            id: id.into(),
            name: name.into(),
        }
    }

    /// 断点目录是进程内的全局设置，这些用例必须和其他改它的测试串行。
    fn with_temp_dir(test: impl FnOnce()) {
        let _guard = crate::storage::test_checkpoint_dir_lock();
        let dir = std::env::temp_dir().join(format!(
            "resiliss-checkpoint-store-{}",
            crate::storage::new_id()
        ));
        crate::storage::set_checkpoint_dir(Some(dir.clone()));
        test();
        crate::storage::set_checkpoint_dir(None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn startup_uses_the_newest_unfinished_checkpoint_across_directions() {
        use crate::checkpoint::{CheckpointStatus, UploadCheckpoint};
        use crate::download_checkpoint::DownloadCheckpoint;
        use crate::resume::SavedCheckpoints;
        use crate::saved_batch::Direction;
        with_temp_dir(|| {
            assert!(SavedCheckpoints::load().newest.is_none());
            let upload = UploadCheckpoint::default();
            save(&upload).unwrap();
            let mut download: DownloadCheckpoint = serde_json::from_value(serde_json::json!({
                "local_path": "b", "remote_path": "/b", "host": "example", "port": 22,
                "username": "user", "auth_kind": "password", "file_size": 42,
                "downloaded_bytes": 12, "status": "in_progress"
            }))
            .unwrap();
            save(&download).unwrap();
            fs::File::open(legacy_path::<UploadCheckpoint>())
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap();
            assert!(matches!(
                SavedCheckpoints::load().newest,
                Some(Direction::Download)
            ));
            download.status = CheckpointStatus::Completed;
            save(&download).unwrap();
            assert!(matches!(
                SavedCheckpoints::load().newest,
                Some(Direction::Upload)
            ));
        });
    }

    #[test]
    fn tasks_are_stored_side_by_side_and_removed_independently() {
        with_temp_dir(|| {
            save(&sample("a-1", "big")).unwrap();
            save(&sample("b-2", "small")).unwrap();
            // 第二个任务的断点不能影响第一个：这正是「传小文件冲掉大文件进度」的回归点。
            let mut names: Vec<String> = list::<Sample>().into_iter().map(|c| c.name).collect();
            names.sort();
            assert_eq!(names, ["big", "small"]);

            remove::<Sample>("b-2").unwrap();
            assert_eq!(list::<Sample>(), vec![sample("a-1", "big")]);
            // 重复删除不算错误。
            remove::<Sample>("b-2").unwrap();
        });
    }

    #[test]
    fn legacy_checkpoint_stays_in_its_fixed_file() {
        with_temp_dir(|| {
            save(&sample("", "old")).unwrap();
            assert!(checkpoint_dir().join(Sample::LEGACY_FILE).exists());
            assert_eq!(load_legacy::<Sample>().unwrap(), Some(sample("", "old")));
            assert_eq!(list::<Sample>(), vec![sample("", "old")]);
            remove::<Sample>("").unwrap();
            assert!(list::<Sample>().is_empty());
        });
    }

    #[test]
    fn id_comes_from_the_file_name_and_unsafe_ids_are_refused() {
        with_temp_dir(|| {
            // 文件内容里的 id 与文件名不一致（手工复制、改名）：以文件名为准，之后才删得掉。
            let dir = checkpoint_dir().join(Sample::TASK_DIR);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("real-id.json"), r#"{"id":"other","name":"x"}"#).unwrap();
            // 损坏的文件和不是断点的文件都被跳过，不影响其余断点。
            fs::write(dir.join("broken.json"), "{ not json").unwrap();
            fs::write(dir.join(".real-id.json.1.2.tmp"), "{}").unwrap();
            assert_eq!(list::<Sample>(), vec![sample("real-id", "x")]);

            assert!(save(&sample("../escape", "x")).is_err());
            assert!(remove::<Sample>("a/b").is_err());
        });
    }
}
