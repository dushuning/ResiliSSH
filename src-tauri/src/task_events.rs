use serde::Serialize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

/// 进度事件两次投递之间至少隔多久。界面每秒刷新十次已经足够流畅。
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(100);

/// 进度事件的节流。引擎每读写几十 KB 就回调一次，快速链路上每秒上万次；每次投递都要复制
/// 已完成区间表、序列化成 JSON、跨进程送到界面，界面再据此重画——绝大部分白做，还拖慢传输本身。
/// 阶段变化（开始校验、提交、重试等）不节流：界面靠它们切换显示，不能被吞掉。
#[derive(Default)]
pub struct ProgressThrottle(Mutex<Option<(Instant, String)>>);

impl ProgressThrottle {
    /// 这一次进度要不要投递给界面。
    pub fn should_emit(&self, status: &str) -> bool {
        let mut last = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let due = match last.as_ref() {
            Some((at, previous)) => previous != status || at.elapsed() >= PROGRESS_EMIT_INTERVAL,
            None => true,
        };
        if due {
            *last = Some((Instant::now(), status.to_string()));
        }
        due
    }
}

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
    fn progress_throttle_keeps_phase_changes_and_drops_rapid_repeats() {
        let throttle = ProgressThrottle::default();
        assert!(
            throttle.should_emit("uploading"),
            "the first event always goes out"
        );
        assert!(
            !throttle.should_emit("uploading"),
            "a repeat within the interval is dropped"
        );
        assert!(
            throttle.should_emit("verifying"),
            "a phase change is never dropped"
        );
        // 间隔已过：同一阶段的进度再次放行。
        *throttle.0.lock().unwrap() = Some((
            Instant::now() - PROGRESS_EMIT_INTERVAL,
            "verifying".to_string(),
        ));
        assert!(throttle.should_emit("verifying"));
    }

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
