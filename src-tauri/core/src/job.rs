//! 开始一次传输之前的决定：这次传输对应哪份断点、是接着传还是从头来、要不要取代别的断点。
//!
//! 这些决定以前写在图形界面的「开始上传 / 开始下载」命令里，和窗口状态、线程启动缠在一起，
//! 没法单独测试。这里把它们做成不改动断点、不联网、不碰窗口的函数：先 `plan_*` 得出结论，
//! 调用方确认可以开始之后再 `commit` 把结论写到磁盘上。

use crate::checkpoint::{
    file_fingerprint, list_checkpoints, remove_checkpoint, save_checkpoint, AuthKind,
    CheckpointStatus, UploadCheckpoint,
};
use crate::command_error::CommandError;
use crate::download_checkpoint::{
    list_download_checkpoints, remove_download_checkpoint, save_download_checkpoint,
    DownloadCheckpoint,
};
use crate::resume::{can_resume_from, file_name_of, path_matches_checkpoint};
use crate::sftp::{
    self, remote_file_name, resolve_local_path, AuthMethod, ConnectionConfig, UploadError,
};
use crate::{staging_cleanup, storage, tr};
use std::path::PathBuf;

/// 续传时发现源文件已经不是断点记录的那个（大小或修改时间变了）怎么办。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ChangedSource {
    /// 报错，让用户决定。图形界面用它：悄悄丢掉已传的进度会让人措手不及。
    Refuse,
    /// 当作新任务从头传。命令行用它：脚本里重新构建后再执行同一条命令，要传的就是新文件。
    StartOver,
}

/// 一次传输要传什么：连接、两端路径，以及用户是否要求忽略断点从头重传。
pub struct TransferSpec<'a> {
    pub config: &'a ConnectionConfig,
    /// 用户填写的私钥路径原样记进断点（界面恢复表单时用），不用解析后的绝对路径。
    pub key_path: Option<&'a str>,
    pub local_path: &'a str,
    pub remote_path: &'a str,
    pub force_overwrite: bool,
    pub changed_source: ChangedSource,
}

/// 上传的开始方案。
pub struct UploadPlan {
    /// 移交给传输线程，防止其他进程同时写入或清理该目标。
    pub reservations: Vec<crate::destination::Reservation>,
    pub config: ConnectionConfig,
    /// 这次传输使用的断点（续传时沿用原来的 id 和进度，新任务是一份全新的）。
    pub checkpoint: UploadCheckpoint,
    /// 连接前能确定的目标路径（用户填目录时已拼上文件名）；连接后若发现它是已存在的目录，引擎会再修正。
    pub resolved_remote_path: String,
    /// 是否接着已有的进度传。
    pub resume: bool,
    /// 被这次传输取代的断点：占着同一个目标位置、却不能接着传的那一份。
    superseded: Option<UploadCheckpoint>,
}

/// 下载的开始方案，各字段含义与 `UploadPlan` 相同。
pub struct DownloadPlan {
    /// 移交给传输线程，防止其他进程同时写入或清理该目标。
    pub reservations: Vec<crate::destination::Reservation>,
    pub config: ConnectionConfig,
    pub checkpoint: DownloadCheckpoint,
    pub resume: bool,
    superseded: Option<DownloadCheckpoint>,
}

fn auth_kind_of(config: &ConnectionConfig) -> AuthKind {
    match &config.auth {
        AuthMethod::Password(_) => AuthKind::Password,
        AuthMethod::PrivateKey { .. } => AuthKind::PrivateKey,
    }
}

/// 断点里可以信任的进度：有逐块校验记录时以它为准，否则退回已传字节数（旧版断点没有前者）。
fn trusted_bytes(verified: u64, transferred: u64) -> u64 {
    if verified > 0 {
        verified
    } else {
        transferred
    }
}

/// 断点处于还能接着传的状态。
fn is_unfinished(status: &CheckpointStatus) -> bool {
    matches!(
        status,
        CheckpointStatus::InProgress | CheckpointStatus::Failed
    )
}

/// 决定一次上传怎么开始。预留目标，不写断点、不联网。
///
/// 每个任务一份断点。这里找的是「占着同一个目标位置」的那一份：目标相同就共用同一个临时文件，
/// 能续传就接着它传，不能续传（换了源文件、强制重传、上次校验失败）就由这次传输取代它。
/// 其他目标的断点一概不碰——以前只有一份断点时，传别的文件会把暂停中的大文件进度冲掉。
pub fn plan_upload(spec: &TransferSpec<'_>) -> Result<UploadPlan, CommandError> {
    let local_path = PathBuf::from(spec.local_path);
    if !local_path.is_file() {
        return Err(tr!("本地文件不存在", "Local file does not exist").into());
    }
    if spec.remote_path.trim().is_empty() {
        return Err(tr!("请填写远端路径", "Please enter a remote path").into());
    }
    let resolved_remote_path =
        sftp::resolve_remote_path(spec.remote_path, &local_path).map_err(|e| e.to_string())?;
    let config = spec.config.clone();
    let (file_size, local_mtime) = file_fingerprint(&local_path)?;

    let connection = spec.config;
    let reserve = |path: &str| crate::destination::upload(&connection.host, connection.port, path);
    let mut reservations = vec![reserve(&resolved_remote_path)?];
    // 无尾斜线的远端路径也可能是目录，连接后才知道；同时预留这两种解析结果。
    if !spec.remote_path.trim().ends_with('/') {
        let nested = format!("{resolved_remote_path}/{}", file_name_of(spec.local_path));
        reservations.push(reserve(&nested)?);
    }
    let existing = list_checkpoints().into_iter().find(|cp| {
        cp.host == connection.host
            && cp.port == connection.port
            && cp.username == connection.username
            && path_matches_checkpoint(
                &cp.remote_path,
                &resolved_remote_path,
                spec.remote_path,
                file_name_of(spec.local_path),
            )
    });
    let source_unchanged = |cp: &UploadCheckpoint| {
        cp.file_size == file_size && cp.local_mtime.is_none_or(|saved| saved == local_mtime)
    };
    let resume = !spec.force_overwrite
        && existing.as_ref().is_some_and(|cp| {
            cp.local_path == spec.local_path
                && is_unfinished(&cp.status)
                && can_resume_from(
                    trusted_bytes(cp.verified_bytes, cp.uploaded_bytes),
                    cp.file_size,
                    cp.failure_reason.as_deref(),
                )
                && (spec.changed_source == ChangedSource::Refuse || source_unchanged(cp))
        });

    let resumed = existing.as_ref().filter(|_| resume);
    if let Some(cp) = resumed {
        // 接着传的前提是源文件还是原来那个：大小或修改时间变了，已传的部分和将要传的部分就不是同一个版本。
        if cp.file_size != file_size {
            return Err(
                CommandError::from(UploadError::LocalFileChanged).with_message(tr!(
                    format!(
                        "本地文件大小已变化（断点记录 {} 字节，当前 {} 字节），请清除断点后重新上传",
                        cp.file_size, file_size
                    ),
                    format!(
                        "Local file size changed (checkpoint {} bytes, now {} bytes); clear the checkpoint and upload again",
                        cp.file_size, file_size
                    )
                )),
            );
        }
        if cp.local_mtime.is_some_and(|saved| saved != local_mtime) {
            return Err(tr!(
                "本地文件已修改（修改时间变化），请清除断点后重新上传",
                "Local file was modified (modification time changed); clear the checkpoint and upload again"
            )
            .into());
        }
    }

    let checkpoint = UploadCheckpoint {
        // 续传沿用原来的断点文件；新任务用新的 id，不与任何已有断点共用文件。
        id: resumed.map_or_else(storage::new_id, |cp| cp.id.clone()),
        local_path: spec.local_path.to_string(),
        remote_path: resumed
            .map_or_else(|| resolved_remote_path.clone(), |cp| cp.remote_path.clone()),
        host: connection.host.clone(),
        port: connection.port,
        username: connection.username.clone(),
        auth_kind: auth_kind_of(&config),
        key_path: spec.key_path.map(str::to_string),
        file_size,
        local_mtime: Some(local_mtime),
        uploaded_bytes: resumed.map_or(0, |cp| trusted_bytes(cp.verified_bytes, cp.uploaded_bytes)),
        verified_bytes: resumed.map_or(0, |cp| cp.verified_bytes),
        retry_count: resumed.map_or(0, |cp| cp.retry_count),
        failure_reason: None,
        status: CheckpointStatus::InProgress,
        // 新传输一律先写临时文件；续传旧断点时沿用它原来的方式（见 UploadCheckpoint::staged）。
        staged: resumed.is_none_or(|cp| cp.staged),
        // 续传时沿用断点里的记录；新传输从 0 开始，传输函数会在开头置为 true。
        all_chunks_verified: resumed.is_some_and(|cp| cp.all_chunks_verified),
        // 续传必须带上已完成的区间：并行传输的进度不是「开头连续的一段」，丢了它就会把没传的部分当成已传。
        done_ranges: resumed.map(|cp| cp.done_ranges.clone()).unwrap_or_default(),
    };

    Ok(UploadPlan {
        config,
        checkpoint,
        resolved_remote_path,
        resume,
        reservations,
        superseded: existing.filter(|_| !resume),
    })
}

impl UploadPlan {
    /// 把方案落到磁盘：删掉被取代的断点，保存这次的断点。
    /// 返回被取代任务留在服务器上的临时文件所属的目标路径（如果有）：它和这次传输是同一个路径，
    /// 调用方在连上服务器后顺手清掉即可（新传输本来也会从头覆盖它）。
    ///
    /// 必须在所有可能失败的检查都通过之后才调用：中途报错的话，旧断点应当原样保留。
    pub fn commit(&mut self) -> Result<Option<String>, String> {
        let stale_remote_part = self.superseded.take().and_then(|old| {
            log::info!(
                "upload_checkpoint_superseded id={} target={} had_bytes={}",
                old.id,
                old.remote_path,
                old.uploaded_bytes
            );
            let _ = remove_checkpoint(&old.id);
            old.staged.then_some(old.remote_path)
        });
        save_checkpoint(&self.checkpoint)?;
        Ok(stale_remote_part)
    }
}

/// 决定一次下载怎么开始，与 `plan_upload` 对称：找的是「占着同一个本地保存位置」的断点
/// （它们共用同一个临时文件），能续传就接着传，否则由这次下载取代；其他位置的断点不受影响。
///
/// 「远端文件是否还是断点记录的那一个」不在这里查：那要先连一次服务器，弱网下一次握手超时就会
/// 直接报错，绕过了引擎的无限重试。它由传输线程在每次连接后核对。
pub fn plan_download(spec: &TransferSpec<'_>) -> Result<DownloadPlan, CommandError> {
    if spec.remote_path.trim().is_empty() {
        return Err(tr!("请填写远端文件路径", "Please enter a remote file path").into());
    }
    if spec.local_path.trim().is_empty() {
        return Err(tr!("请填写本地保存路径", "Please enter a local save path").into());
    }
    let remote_path = spec.remote_path.trim().to_string();
    let file_name = remote_file_name(&remote_path).map_err(CommandError::from)?;
    let resolved_local_path =
        resolve_local_path(spec.local_path, &file_name).map_err(CommandError::from)?;
    let config = spec.config.clone();

    let connection = spec.config;
    let reservations = vec![crate::destination::download(&resolved_local_path)?];
    let existing = list_download_checkpoints()
        .into_iter()
        .find(|cp| cp.local_path == resolved_local_path);
    let resume = !spec.force_overwrite
        && existing.as_ref().is_some_and(|cp| {
            cp.remote_path.trim() == remote_path
                && cp.host == connection.host
                && cp.port == connection.port
                && cp.username == connection.username
                && is_unfinished(&cp.status)
                && can_resume_from(
                    trusted_bytes(cp.verified_bytes, cp.downloaded_bytes),
                    cp.file_size,
                    cp.failure_reason.as_deref(),
                )
        });

    let resumed = existing.as_ref().filter(|_| resume);
    let checkpoint = DownloadCheckpoint {
        id: resumed.map_or_else(storage::new_id, |cp| cp.id.clone()),
        local_path: resumed.map_or_else(|| resolved_local_path.clone(), |cp| cp.local_path.clone()),
        remote_path: resumed.map_or_else(|| remote_path.clone(), |cp| cp.remote_path.clone()),
        host: connection.host.clone(),
        port: connection.port,
        username: connection.username.clone(),
        auth_kind: auth_kind_of(&config),
        key_path: spec.key_path.map(str::to_string),
        // 文件大小和修改时间要连上服务器才知道：新下载先记 0，由引擎在第一次连接后填上。
        file_size: resumed.map_or(0, |cp| cp.file_size),
        remote_mtime: resumed.and_then(|cp| cp.remote_mtime),
        downloaded_bytes: resumed.map_or(0, |cp| {
            trusted_bytes(cp.verified_bytes, cp.downloaded_bytes)
        }),
        verified_bytes: resumed.map_or(0, |cp| cp.verified_bytes),
        retry_count: resumed.map_or(0, |cp| cp.retry_count),
        failure_reason: None,
        status: CheckpointStatus::InProgress,
        staged: resumed.is_none_or(|cp| cp.staged),
        all_chunks_verified: resumed.is_some_and(|cp| cp.all_chunks_verified),
        done_ranges: resumed.map(|cp| cp.done_ranges.clone()).unwrap_or_default(),
    };

    Ok(DownloadPlan {
        config,
        checkpoint,
        resume,
        reservations,
        superseded: existing.filter(|_| !resume),
    })
}

impl DownloadPlan {
    /// 把方案落到磁盘：删掉被取代的断点和它的本地临时文件，保存这次的断点。
    /// 与上传一样，必须在所有检查都通过之后才调用。
    pub fn commit(&mut self) -> Result<(), String> {
        if let Some(old) = self.superseded.take() {
            log::info!(
                "download_checkpoint_superseded id={} target={} had_bytes={}",
                old.id,
                old.local_path,
                old.downloaded_bytes
            );
            let _ = remove_download_checkpoint(&old.id);
            if old.staged {
                staging_cleanup::remove_local_staging(&old.local_path);
            }
        }
        save_download_checkpoint(&self.checkpoint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// 一个临时的断点目录和一个本地源文件；离开作用域时恢复全局设置。
    struct Sandbox {
        root: PathBuf,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl Sandbox {
        fn new(name: &str) -> Self {
            let guard = storage::test_checkpoint_dir_lock();
            let root =
                std::env::temp_dir().join(format!("resiliss-job-{name}-{}", storage::new_id()));
            fs::create_dir_all(root.join("local")).unwrap();
            storage::set_checkpoint_dir(Some(root.join("checkpoints")));
            Self {
                root,
                _guard: guard,
            }
        }

        fn local_file(&self, name: &str, bytes: usize) -> String {
            let path = self.root.join("local").join(name);
            fs::write(&path, vec![7_u8; bytes]).unwrap();
            path.to_string_lossy().into_owned()
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            storage::set_checkpoint_dir(None);
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn connection() -> ConnectionConfig {
        ConnectionConfig {
            host: "prod.example.com".into(),
            port: 22,
            username: "deploy".into(),
            auth: AuthMethod::Password("secret".into()),
            jump: None,
        }
    }

    fn spec<'a>(
        config: &'a ConnectionConfig,
        local: &'a str,
        remote: &'a str,
        force: bool,
    ) -> TransferSpec<'a> {
        TransferSpec {
            config,
            key_path: None,
            local_path: local,
            remote_path: remote,
            force_overwrite: force,
            changed_source: ChangedSource::Refuse,
        }
    }

    /// 模拟「传到一半暂停」：开始一个任务，再把一部分进度写进它的断点。
    fn paused_upload(connection: &ConnectionConfig, local: &str, remote: &str) -> UploadCheckpoint {
        let mut plan = plan_upload(&spec(connection, local, remote, false)).unwrap();
        plan.commit().unwrap();
        let mut checkpoint = plan.checkpoint;
        checkpoint.uploaded_bytes = checkpoint.file_size / 2;
        checkpoint.verified_bytes = checkpoint.file_size / 2;
        save_checkpoint(&checkpoint).unwrap();
        checkpoint
    }

    #[test]
    fn another_target_leaves_a_paused_upload_alone() {
        let sandbox = Sandbox::new("other-target");
        let connection = connection();
        let big = sandbox.local_file("big.tar", 4096);
        let small = sandbox.local_file("small.txt", 16);
        let paused = paused_upload(&connection, &big, "/srv/releases/big.tar");

        // 这就是以前会冲掉大文件进度的操作：往同一台服务器传另一个文件。
        let mut plan = plan_upload(&spec(&connection, &small, "/srv/releases/", false)).unwrap();
        assert!(!plan.resume);
        assert_eq!(
            plan.commit().unwrap(),
            None,
            "nothing of the paused task is cleaned up"
        );

        let mut ids: Vec<String> = list_checkpoints().into_iter().map(|cp| cp.id).collect();
        ids.sort();
        let mut expected = vec![paused.id.clone(), plan.checkpoint.id.clone()];
        expected.sort();
        assert_eq!(ids, expected, "both tasks keep their own checkpoint");
        let kept = list_checkpoints()
            .into_iter()
            .find(|cp| cp.id == paused.id)
            .unwrap();
        assert_eq!(kept.uploaded_bytes, paused.uploaded_bytes);
    }

    #[test]
    fn same_target_and_same_file_resumes_in_the_same_checkpoint() {
        let sandbox = Sandbox::new("resume");
        let connection = connection();
        let big = sandbox.local_file("big.tar", 4096);
        let paused = paused_upload(&connection, &big, "/srv/releases/big.tar");

        // 用户这次填的是目录：指向的仍是同一个目标。
        let mut plan = plan_upload(&spec(&connection, &big, "/srv/releases/", false)).unwrap();
        assert!(plan.resume);
        assert_eq!(plan.checkpoint.id, paused.id);
        assert_eq!(plan.checkpoint.uploaded_bytes, paused.uploaded_bytes);
        assert!(plan_upload(&spec(&connection, &big, "/srv/releases/big.tar", true)).is_err());
        assert!(crate::resume::discard_upload_checkpoint(None, &paused.id).is_err());
        assert_eq!(plan.commit().unwrap(), None);
        assert_eq!(list_checkpoints().len(), 1);
    }

    #[test]
    fn same_target_is_superseded_when_it_cannot_be_resumed() {
        let sandbox = Sandbox::new("supersede");
        let connection = connection();
        let first = sandbox.local_file("build-1.jar", 4096);
        let second = sandbox.local_file("build-2.jar", 2048);
        let paused = paused_upload(&connection, &first, "/opt/app/app.jar");

        // 换了源文件，目标是同一个：两者共用同一个临时文件，旧任务不可能再续，由新任务取代。
        let mut plan = plan_upload(&spec(&connection, &second, "/opt/app/app.jar", false)).unwrap();
        assert!(!plan.resume);
        assert_ne!(plan.checkpoint.id, paused.id);
        // 方案只是结论：在提交之前磁盘上什么都没变，中途报错不会丢掉旧断点。
        assert_eq!(list_checkpoints().len(), 1);
        assert_eq!(
            plan.commit().unwrap(),
            Some("/opt/app/app.jar".to_string()),
            "the old task's staging file on the server is reported for cleanup"
        );
        let remaining: Vec<String> = list_checkpoints().into_iter().map(|cp| cp.id).collect();
        assert_eq!(remaining, vec![plan.checkpoint.id.clone()]);

        drop(plan);
        // 明确要求从头重传：同样取代，而不是接着传。
        let mut forced =
            plan_upload(&spec(&connection, &second, "/opt/app/app.jar", true)).unwrap();
        assert!(!forced.resume);
        forced.commit().unwrap();
        assert_eq!(list_checkpoints().len(), 1);
    }

    #[test]
    fn a_changed_source_file_refuses_to_resume() {
        let sandbox = Sandbox::new("changed-source");
        let connection = connection();
        let big = sandbox.local_file("big.tar", 4096);
        paused_upload(&connection, &big, "/srv/releases/big.tar");
        fs::write(&big, vec![9_u8; 5000]).unwrap();

        let error = plan_upload(&spec(&connection, &big, "/srv/releases/big.tar", false))
            .err()
            .expect("resuming onto a different file must be refused");
        assert_eq!(error.failure.code, "source_changed");
        assert_eq!(
            list_checkpoints().len(),
            1,
            "the checkpoint is left for the user to decide"
        );

        // 命令行的规则：同一条命令在文件重新生成后再执行，要传的就是新文件，从头开始而不是报错。
        let mut restart = spec(&connection, &big, "/srv/releases/big.tar", false);
        restart.changed_source = ChangedSource::StartOver;
        let mut plan =
            plan_upload(&restart).expect("a changed file starts over on the command line");
        assert!(!plan.resume);
        assert_eq!(plan.checkpoint.file_size, 5000);
        plan.commit().unwrap();
        assert_eq!(
            list_checkpoints().len(),
            1,
            "the stale checkpoint was superseded"
        );
    }

    #[test]
    fn downloads_follow_the_same_rules_keyed_by_the_local_destination() {
        let sandbox = Sandbox::new("download");
        let connection = connection();
        let dir = sandbox.root.join("local");
        let first_target = dir.join("dump.sql.gz").to_string_lossy().into_owned();

        let mut first = plan_download(&spec(
            &connection,
            &first_target,
            "/var/backups/dump.sql.gz",
            false,
        ))
        .unwrap();
        first.commit().unwrap();
        assert!(crate::resume::discard_download_checkpoint(&first.checkpoint.id).is_err());
        assert_eq!(list_download_checkpoints().len(), 1);
        drop(first.reservations);
        let mut paused = first.checkpoint;
        paused.file_size = 4096;
        paused.downloaded_bytes = 2048;
        paused.verified_bytes = 2048;
        save_download_checkpoint(&paused).unwrap();

        // 另一个文件下载到同一个文件夹：互不影响。
        let folder = format!("{}/", dir.to_string_lossy());
        let mut other =
            plan_download(&spec(&connection, &folder, "/var/log/app.log", false)).unwrap();
        assert!(!other.resume);
        other.commit().unwrap();
        assert_eq!(list_download_checkpoints().len(), 2);

        // 同一个远端文件、同一个保存位置（这次只填了文件夹）：接着传。
        let again = plan_download(&spec(
            &connection,
            &folder,
            "/var/backups/dump.sql.gz",
            false,
        ))
        .unwrap();
        assert!(again.resume);
        assert_eq!(again.checkpoint.id, paused.id);
        assert_eq!(again.checkpoint.downloaded_bytes, 2048);

        drop(again);
        // 另一个远端文件要保存成同一个本地文件：取代旧任务。
        let mut replaced = plan_download(&spec(
            &connection,
            &first_target,
            "/var/backups/other.sql.gz",
            false,
        ))
        .unwrap();
        assert!(!replaced.resume);
        replaced.commit().unwrap();
        let ids: Vec<String> = list_download_checkpoints()
            .into_iter()
            .map(|cp| cp.id)
            .collect();
        assert!(
            !ids.contains(&paused.id),
            "the superseded checkpoint is gone"
        );
        assert_eq!(ids.len(), 2);
    }
}
