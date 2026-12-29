//! 断点与续传的判定：一份断点是不是这次要传的任务、能不能接着传、任务结束时留不留，
//! 以及清除断点时连带清理临时文件。图形界面和命令行共用。

use crate::checkpoint::{list_checkpoints, remove_checkpoint, UploadCheckpoint};
use crate::checkpoint_store;
use crate::connection::{build_connection_config, ConnectionRequest};
use crate::download_checkpoint::{
    list_download_checkpoints, remove_download_checkpoint, DownloadCheckpoint,
};
use crate::sftp::staging_path;
use crate::staging_cleanup;
use serde::Serialize;

/// 传输函数在整文件哈希不一致时写下的 failure_reason（见 sftp::upload/download）。
pub const FAILURE_HASH_MISMATCH: &str = "hash_mismatch";

/// 断点里的进度还能不能接着用。数据已全部传完（trusted == file_size）也算：可能是最终校验时
/// 读远端断了，也可能是校验或替换阶段被取消、应用被退出——传输循环会直接跳到校验和替换。
/// 若当成「无可续传进度」，就会把已经完整的临时文件删掉、把整个大文件从头重传。
/// 只有哈希不一致例外：那份数据已被证明是坏的（进度也已清零）。
pub fn can_resume_from(trusted: u64, file_size: u64, failure_reason: Option<&str>) -> bool {
    trusted > 0 && trusted <= file_size && failure_reason != Some(FAILURE_HASH_MISMATCH)
}

/// 任务以取消或失败结束时，决定这份断点留不留。
/// 有已传的数据才留下（下次可以接着传）；一个字节都没传成的任务没有可续的东西，留着只会在
/// 「未完成的传输」里堆出一长串 0% 的条目——每个任务一份断点之后，一次批量里连着失败的
/// 几百个文件（比如目录没有写权限）会各留一份。
pub fn keep_checkpoint_if_resumable<C: checkpoint_store::StoredCheckpoint>(
    checkpoint: &C,
    transferred_bytes: u64,
) {
    let outcome = if transferred_bytes > 0 {
        checkpoint_store::save(checkpoint)
    } else {
        checkpoint_store::remove::<C>(checkpoint.id())
    };
    if let Err(error) = outcome {
        log::warn!(
            "checkpoint_finalize_failed id={} transferred_bytes={transferred_bytes} error={error}",
            checkpoint.id()
        );
    }
}

/// 断点记录的目标路径是否就是这次要写的路径。用户填的可以是完整文件路径，也可以是目录
/// （此时目标是「目录/源文件名」）。不能放宽成「断点路径在该目录之下」：先传到 /data/sub/ 中断、
/// 再改传 /data/ 时会被当成同一个任务，预检说可以续传，实际新位置没有任何数据，旧临时文件也成了孤儿。
pub fn path_matches_checkpoint(
    checkpoint_path: &str,
    resolved: &str,
    user_input: &str,
    source_name: &str,
) -> bool {
    let cp = checkpoint_path.trim();
    let base = user_input.trim().trim_end_matches('/');
    cp == resolved.trim() || cp == format!("{base}/{source_name}")
}

/// 路径的最后一段（文件名）；取不到时为空串，此时只按完整路径比较。
pub fn file_name_of(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

/// 所有未完成的传输，按方向分开，最近更新的在前。
#[derive(Serialize)]
pub struct SavedCheckpoints {
    pub uploads: Vec<UploadCheckpoint>,
    pub downloads: Vec<DownloadCheckpoint>,
    pub newest: Option<crate::saved_batch::Direction>,
}

impl SavedCheckpoints {
    pub fn load() -> Self {
        use crate::checkpoint::CheckpointStatus;
        use crate::saved_batch::Direction;
        let mut uploads = checkpoint_store::list_with_times::<UploadCheckpoint>();
        let mut downloads = checkpoint_store::list_with_times::<DownloadCheckpoint>();
        uploads.retain(|(_, cp)| cp.status != CheckpointStatus::Completed);
        downloads.retain(|(_, cp)| cp.status != CheckpointStatus::Completed);
        let newest = match (uploads.first(), downloads.first()) {
            (None, None) => None,
            (Some((up, _)), Some((down, _))) if down > up => Some(Direction::Download),
            (Some(_), _) => Some(Direction::Upload),
            (None, Some(_)) => Some(Direction::Download),
        };
        Self {
            newest,
            uploads: uploads.into_iter().map(|(_, cp)| cp).collect(),
            downloads: downloads.into_iter().map(|(_, cp)| cp).collect(),
        }
    }
}

#[derive(Serialize)]
pub struct ClearCheckpointOutcome {
    /// 未能删除、仍留在服务器上的临时文件；界面据此提示用户手动处理。
    pub leftover: Option<String>,
}

/// 命令的实际工作，与「是否正在传输」的检查分开，端到端测试可以不经 Tauri 状态直接调用。
pub fn discard_upload_checkpoint(
    request: Option<ConnectionRequest>,
    id: &str,
) -> Result<ClearCheckpointOutcome, String> {
    // 先读出来再删文件：临时文件的位置记在断点里。
    let checkpoint = list_checkpoints().into_iter().find(|cp| cp.id == id);
    let Some(target) = checkpoint else {
        return Ok(ClearCheckpointOutcome { leftover: None });
    };
    let _reservation = crate::destination::upload(&target.host, target.port, &target.remote_path)?;
    // 查目标与获得锁之间，旧任务可能已经结束，不能删除新任务的临时文件。
    let checkpoint = list_checkpoints()
        .into_iter()
        .find(|cp| cp.id == id && cp.remote_path == target.remote_path);
    if checkpoint.is_none() {
        return Ok(ClearCheckpointOutcome { leftover: None });
    }
    remove_checkpoint(id)?;
    let Some(cp) = checkpoint.filter(|cp| cp.staged) else {
        return Ok(ClearCheckpointOutcome { leftover: None });
    };
    let same_server = request
        .as_ref()
        .is_some_and(|r| r.host == cp.host && r.port == cp.port && r.username == cp.username);
    let leftover = match request
        .filter(|_| same_server)
        .map(|r| build_connection_config(&r))
    {
        Some(Ok(config)) => staging_cleanup::remove_remote_staging(&config, &cp.remote_path),
        Some(Err(e)) => {
            let part = staging_path(&cp.remote_path);
            staging_cleanup::report_remote_leftover(
                &format!("{}@{}:{}", cp.username, cp.host, cp.port),
                &part,
                &e,
            );
            Some(part)
        }
        None => {
            let part = staging_path(&cp.remote_path);
            staging_cleanup::report_remote_leftover(
                &format!("{}@{}:{}", cp.username, cp.host, cp.port),
                &part,
                crate::tr!(
                    "当前选择的不是这台服务器",
                    "the selected server is a different one"
                ),
            );
            Some(part)
        }
    };
    Ok(ClearCheckpointOutcome { leftover })
}

pub fn discard_download_checkpoint(id: &str) -> Result<(), String> {
    let checkpoint = list_download_checkpoints()
        .into_iter()
        .find(|cp| cp.id == id);
    let Some(target) = checkpoint else {
        return Ok(());
    };
    let _reservation = crate::destination::download(&target.local_path)?;
    let Some(cp) = list_download_checkpoints()
        .into_iter()
        .find(|cp| cp.id == id && cp.local_path == target.local_path)
    else {
        return Ok(());
    };
    remove_download_checkpoint(id)?;
    if cp.staged {
        staging_cleanup::remove_local_staging(&cp.local_path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fully_transferred_checkpoint_resumes_instead_of_restarting() {
        const SIZE: u64 = 10 * 1024 * 1024;
        assert!(can_resume_from(SIZE, SIZE, Some("verify_read_failed")));
        assert!(can_resume_from(SIZE / 2, SIZE, None));
        // 传完后在校验/替换阶段被取消或退出：没有失败原因，同样只需补完剩下的步骤。
        assert!(can_resume_from(SIZE, SIZE, None));
        // 哈希不一致说明数据是坏的，必须从头重传。
        assert!(!can_resume_from(SIZE, SIZE, Some(FAILURE_HASH_MISMATCH)));
        assert!(!can_resume_from(0, SIZE, None));
        assert!(!can_resume_from(SIZE + 1, SIZE, None));
    }

    #[test]
    fn checkpoint_path_must_be_the_same_target() {
        // 完整路径、目录（带或不带斜杠）都指向同一个目标。
        assert!(path_matches_checkpoint(
            "/data/a.jar",
            "/data/a.jar",
            "/data/a.jar",
            "a.jar"
        ));
        assert!(path_matches_checkpoint(
            "/data/a.jar",
            "/data/",
            "/data/",
            "a.jar"
        ));
        assert!(path_matches_checkpoint(
            "/data/a.jar",
            "/data",
            "/data",
            "a.jar"
        ));
        assert!(!path_matches_checkpoint(
            "/data",
            "/data/a.jar",
            "/data/",
            "a.jar"
        ));
        // 同一文件改传到上级目录：不是同一个目标。
        assert!(!path_matches_checkpoint(
            "/data/sub/a.jar",
            "/data/a.jar",
            "/data/",
            "a.jar"
        ));
    }
}
