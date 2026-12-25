use serde::Serialize;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter};

/// 同一文件的进度、重试和取消共享序列；闭包必须捕获这份实例，不能读取当前运行时的 ID。
#[derive(Clone)]
pub struct TaskEvents {
    pub task_id: String,
    sequence: Arc<Mutex<u64>>,
}

#[derive(Clone, Serialize)]
struct Envelope<'a, T: Serialize + Clone> {
    task_id: &'a str,
    sequence: u64,
    #[serde(flatten)]
    payload: T,
}

impl TaskEvents {
    pub fn new(task_id: String) -> Result<Self, String> {
        // ID 仅用于关联，不允许凭据或任意长文本成为日志元数据。
        const MAX_TASK_ID_LENGTH: usize = 128;
        if task_id.is_empty()
            || task_id.len() > MAX_TASK_ID_LENGTH
            || !task_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        {
            return Err("Invalid transfer task ID".into());
        }
        Ok(Self {
            task_id,
            sequence: Arc::new(Mutex::new(0)),
        })
    }

    /// 分配序号和投递必须在同一锁内，避免并行回调的低序号晚于高序号投递。
    pub fn emit<T: Serialize + Clone>(
        &self,
        app: &AppHandle,
        name: &str,
        payload: T,
    ) -> tauri::Result<()> {
        let mut sequence = self.sequence.lock().unwrap_or_else(|e| e.into_inner());
        *sequence += 1;
        app.emit(
            name,
            Envelope {
                task_id: &self.task_id,
                sequence: *sequence,
                payload,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_keeps_existing_payload_fields_and_adds_identity() {
        let event = Envelope {
            task_id: "task-1",
            sequence: 2,
            payload: serde_json::json!({"status":"completed", "uploaded_bytes":42}),
        };
        let value = serde_json::to_value(event).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"task_id":"task-1", "sequence":2, "status":"completed", "uploaded_bytes":42})
        );
    }

    #[test]
    fn task_ids_are_bounded_and_clones_share_sequence() {
        assert!(TaskEvents::new("".into()).is_err());
        assert!(TaskEvents::new("secret path/".into()).is_err());
        assert!(TaskEvents::new("a".repeat(129)).is_err());
        let task = TaskEvents::new("task-1".into()).unwrap();
        *task.sequence.lock().unwrap() = 3;
        assert_eq!(*task.clone().sequence.lock().unwrap(), 3);
    }
}
