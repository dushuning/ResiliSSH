mod activity;
mod checkpoint;
mod checkpoint_store;
pub mod cli;
mod command_error;
mod download_checkpoint;
#[cfg(test)]
mod e2e_tests;
mod history;
mod i18n;
mod local_files;
mod netwatch;
mod power;
mod profiles;
mod remote_commands;
mod retry;
mod saved_batch;
mod secrets;
mod sftp;
mod ssh_config;
mod staging_cleanup;
mod stall;
mod storage;
mod task_events;
use command_error::CommandError;
use task_events::{ProgressThrottle, TaskEvents};

use checkpoint::{
    file_fingerprint, list_checkpoints, remove_checkpoint, save_checkpoint, AuthKind,
    CheckpointStatus, UploadCheckpoint,
};
use download_checkpoint::{
    list_download_checkpoints, remove_download_checkpoint, save_download_checkpoint,
    DownloadCheckpoint,
};
use history::{list_history, record_download_result, record_upload_result};
use profiles::{
    delete_profile, list_profiles, profile_secrets, save_profile, update_profile_extras,
    ConnectionProfile, ProfileSecrets, SaveProfileRequest, UpdateProfileExtrasRequest,
};
use sftp::{
    abort_socket, bytes_needed, create_remote_directory, download_with_resume,
    expand_remote_paths as expand_sftp_remote_paths, format_remote_sftp_error, inspect_host_key,
    list_remote_directory, local_free_bytes, local_sha256, open_handshake, remote_file_name,
    remote_free_bytes, remote_parent_status, remote_paths_exist as sftp_remote_paths_exist,
    remote_sha256, resolve_local_path, resolve_remote_path, resolve_upload_target,
    run_remote_command as run_sftp_remote_command, staging_path,
    test_connection as test_sftp_connection, upload_with_resume, AbortHandles, AuthMethod,
    CommandContext, CommandOutcome, ConnectionConfig, DownloadCallbacks, DownloadError,
    FinalVerification, HostKeyInfo, RemoteDirListing, UploadCallbacks, UploadError,
    DEFAULT_CONNECTIONS, MAX_JUMP_HOPS,
};

use serde::{Deserialize, Serialize};
use ssh_config::{list_ssh_hosts, resolve_host, SshHostEntry};
use stall::{spawn_stall_watchdog, ProgressHeartbeat};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_notification::NotificationExt;

const TRANSFER_STALL_TIMEOUT_SECS: u64 = 45;

/// 按传输阶段同步 stall 心跳：全文件校验关闭检测，块校验仅 defer，正常传输 touch
fn sync_transfer_heartbeat(heartbeat: &ProgressHeartbeat, bytes: u64, status: &str) {
    match status {
        "verifying" | "committing" => heartbeat.set_active(false),
        "chunk_verifying" => {
            heartbeat.set_active(true);
            heartbeat.defer_next_check();
        }
        _ => {
            heartbeat.set_active(true);
            heartbeat.touch(bytes);
        }
    }
}

#[derive(Default)]
struct UploadRuntime {
    events: Option<TaskEvents>,
    cancel_flag: Option<Arc<AtomicBool>>,
    abort_socket: Option<Arc<AbortHandles>>,
    is_running: bool,
}

#[derive(Default)]
struct DownloadRuntime {
    events: Option<TaskEvents>,
    cancel_flag: Option<Arc<AtomicBool>>,
    abort_socket: Option<Arc<AbortHandles>>,
    is_running: bool,
}

/// 两个方向的运行状态结构相同，但必须是两个类型（Tauri 按类型管理 State），用这个 trait 共享复位逻辑。
trait TransferRuntime: Send + 'static {
    fn reset(&mut self);
}

impl TransferRuntime for UploadRuntime {
    fn reset(&mut self) {
        *self = Self::default();
    }
}

impl TransferRuntime for DownloadRuntime {
    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// 传输线程结束时复位运行状态。做成析构而不是线程末尾的一段代码：线程里任何一处 panic
/// 都会跳过末尾，is_running 就此卡在 true，此后每次开始都报「已有任务在进行中」，只能重启应用。
struct ResetRuntimeOnExit<R: TransferRuntime> {
    app: AppHandle,
    runtime: std::marker::PhantomData<fn() -> R>,
}

impl<R: TransferRuntime> ResetRuntimeOnExit<R> {
    fn new(app: &AppHandle) -> Self {
        Self {
            app: app.clone(),
            runtime: std::marker::PhantomData,
        }
    }
}

impl<R: TransferRuntime> Drop for ResetRuntimeOnExit<R> {
    fn drop(&mut self) {
        if let Some(runtime) = self.app.try_state::<Mutex<R>>() {
            // 锁中毒也要复位：中毒正说明有线程 panic 过，这恰恰是需要兜底的情况。
            runtime.lock().unwrap_or_else(|e| e.into_inner()).reset();
        }
    }
}

#[derive(Default)]
struct CloseGate {
    approved: AtomicBool,
    requested: AtomicBool,
}

#[derive(Clone, Serialize)]
struct TransferRunningState {
    upload_task_id: Option<String>,
    download_task_id: Option<String>,
    upload_running: bool,
    download_running: bool,
}

#[derive(Debug, Deserialize)]
struct RunCommandRequest {
    task_id: String,
    connection: ConnectionRequest,
    template: String,
    context: CommandContext,
}

/// 传完后命令的运行状态：与上传/下载分开管理，命令执行期间可单独取消，
/// 关窗时也要能打断（远端进程不受影响，但本地不该卡着连接）。
#[derive(Default)]
struct CommandRuntime {
    cancel_flag: Option<Arc<AtomicBool>>,
    abort_socket: Option<Arc<Mutex<Option<TcpStream>>>>,
}

#[derive(Clone, Serialize)]
struct CommandOutputEvent {
    line: String,
}

/// 经跳板机时要先连上（并认证）跳板机才能拿到目标的公钥，所以也带上 jump。
#[derive(Debug, Deserialize)]
struct HostKeyRequest {
    host: String,
    port: u16,
    #[serde(default)]
    jump: Option<Box<ConnectionRequest>>,
}

#[derive(Debug, Deserialize)]
struct TrustHostKeyRequest {
    host: String,
    port: u16,
    fingerprint: String,
    #[serde(default)]
    jump: Option<Box<ConnectionRequest>>,
}

#[derive(Debug, Clone, Deserialize)]
struct ConnectionRequest {
    host: String,
    port: u16,
    username: String,
    auth_type: String,
    password: Option<String>,
    key_path: Option<String>,
    key_passphrase: Option<String>,
    /// 经由的跳板机（与服务器配置里选的「经由」对应），可多级嵌套。
    #[serde(default)]
    jump: Option<Box<ConnectionRequest>>,
}

#[derive(Debug, Deserialize)]
struct StartUploadRequest {
    task_id: String,
    host: String,
    port: u16,
    username: String,
    auth_type: String,
    password: Option<String>,
    key_path: Option<String>,
    key_passphrase: Option<String>,
    /// 经由的跳板机（与服务器配置里选的「经由」对应），可多级嵌套。
    #[serde(default)]
    jump: Option<Box<ConnectionRequest>>,
    local_path: String,
    remote_path: String,
    #[serde(default)]
    strict_chunk_verify: Option<bool>,
    /// 并行连接数；不传则用默认值，小文件无论如何只用一条。
    #[serde(default)]
    connections: Option<usize>,
    #[serde(default)]
    force_overwrite: Option<bool>,
    /// 属于一次批量传输：逐个文件不写历史、不发通知，由前端在批量结束时整体处理。
    #[serde(default)]
    in_batch: bool,
}

#[derive(Debug, Deserialize)]
struct ProbeUploadRequest {
    host: String,
    port: u16,
    username: String,
    auth_type: String,
    password: Option<String>,
    key_path: Option<String>,
    key_passphrase: Option<String>,
    /// 经由的跳板机（与服务器配置里选的「经由」对应），可多级嵌套。
    #[serde(default)]
    jump: Option<Box<ConnectionRequest>>,
    local_path: String,
    remote_path: String,
}

#[derive(Clone, Serialize)]
struct RemoteUploadProbe {
    resolved_remote_path: String,
    remote_exists: bool,
    remote_size: u64,
    local_size: u64,
    verified_bytes: u64,
    action: String,
    message: String,
}

#[derive(Clone, Serialize)]
struct UploadProgressEvent {
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<sftp::TransferFailure>,
    uploaded_bytes: u64,
    total_bytes: u64,
    status: String,
    message: String,
    retry_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    verify_summary: Option<String>,
    /// 已完成的字节区间，供分块地图画出并行传输时不连续的进度。引擎的进度事件总会带上（哪怕还一块都没完成，为空数组），
    /// 界面据此区分「还没有任何块完成」与「这个事件不含区间信息」；其他事件里为 None。
    #[serde(skip_serializing_if = "Option::is_none")]
    done_ranges: Option<Vec<(u64, u64)>>,
}

#[derive(Clone, Serialize)]
struct UploadRetryEvent {
    delay_ms: u64,
    message: String,
    retry_count: u32,
}

#[derive(Debug, Deserialize)]
struct StartDownloadRequest {
    task_id: String,
    host: String,
    port: u16,
    username: String,
    auth_type: String,
    password: Option<String>,
    key_path: Option<String>,
    key_passphrase: Option<String>,
    /// 经由的跳板机（与服务器配置里选的「经由」对应），可多级嵌套。
    #[serde(default)]
    jump: Option<Box<ConnectionRequest>>,
    local_path: String,
    remote_path: String,
    #[serde(default)]
    strict_chunk_verify: Option<bool>,
    /// 并行连接数；不传则用默认值，小文件无论如何只用一条。
    #[serde(default)]
    connections: Option<usize>,
    #[serde(default)]
    force_overwrite: Option<bool>,
    /// 属于一次批量传输：逐个文件不写历史、不发通知，由前端在批量结束时整体处理。
    #[serde(default)]
    in_batch: bool,
}

#[derive(Debug, Deserialize)]
struct ProbeDownloadRequest {
    host: String,
    port: u16,
    username: String,
    auth_type: String,
    password: Option<String>,
    key_path: Option<String>,
    key_passphrase: Option<String>,
    /// 经由的跳板机（与服务器配置里选的「经由」对应），可多级嵌套。
    #[serde(default)]
    jump: Option<Box<ConnectionRequest>>,
    local_path: String,
    remote_path: String,
}

#[derive(Clone, Serialize)]
struct RemoteDownloadProbe {
    resolved_local_path: String,
    resolved_remote_path: String,
    remote_exists: bool,
    remote_size: u64,
    local_size: u64,
    verified_bytes: u64,
    action: String,
    message: String,
}

#[derive(Clone, Serialize)]
struct DownloadProgressEvent {
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<sftp::TransferFailure>,
    downloaded_bytes: u64,
    total_bytes: u64,
    status: String,
    message: String,
    retry_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    verify_summary: Option<String>,
    /// 已完成的字节区间，供分块地图画出并行传输时不连续的进度。引擎的进度事件总会带上（哪怕还一块都没完成，为空数组），
    /// 界面据此区分「还没有任何块完成」与「这个事件不含区间信息」；其他事件里为 None。
    #[serde(skip_serializing_if = "Option::is_none")]
    done_ranges: Option<Vec<(u64, u64)>>,
}

#[derive(Clone, Serialize)]
struct DownloadRetryEvent {
    delay_ms: u64,
    message: String,
    retry_count: u32,
}

fn build_auth(request: &ConnectionRequest) -> Result<AuthMethod, String> {
    match request.auth_type.as_str() {
        "password" => {
            let password = request
                .password
                .clone()
                .filter(|p| !p.is_empty())
                .ok_or_else(|| crate::tr!("请填写密码", "Please enter a password").to_string())?;
            Ok(AuthMethod::Password(password))
        }
        "key" => {
            // 手输的 `~/.ssh/id_ed25519` 保存时能通过存在性检查，libssh2 却不会展开 `~`；
            // 在所有连接共用的入口统一展开，保存过的旧配置也一并生效。
            let key_path = request
                .key_path
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(ssh_config::expand_home)
                .ok_or_else(|| {
                    crate::tr!("请选择私钥文件", "Please choose a private key file").to_string()
                })?;
            Ok(AuthMethod::PrivateKey {
                key_path,
                passphrase: request.key_passphrase.clone().filter(|p| !p.is_empty()),
            })
        }
        _ => Err(crate::tr!("未知认证方式", "Unknown authentication method").into()),
    }
}

fn build_connection_config(request: &ConnectionRequest) -> Result<ConnectionConfig, String> {
    let config = ConnectionConfig {
        host: request.host.clone(),
        port: request.port,
        username: request.username.clone(),
        auth: build_auth(request)?,
        jump: build_jump_config(request.jump.as_deref())?,
    };
    if config.jump_hops() > MAX_JUMP_HOPS {
        return Err(crate::tr!(
            format!("跳板机最多 {MAX_JUMP_HOPS} 级，请检查服务器的「经由」设置是否形成了循环"),
            format!("At most {MAX_JUMP_HOPS} jump hosts are supported; check that the \"via\" settings do not form a loop")
        ));
    }
    Ok(config)
}

/// 跳板机的凭据缺失时给出指向跳板机本身的提示，否则用户只会看到一句「请填写密码」而不知道是哪台。
fn build_jump_config(
    jump: Option<&ConnectionRequest>,
) -> Result<Option<Box<ConnectionConfig>>, String> {
    let Some(jump) = jump else { return Ok(None) };
    if jump.host.trim().is_empty() || jump.username.trim().is_empty() {
        return Err(crate::tr!(
            "跳板机缺少主机或用户名",
            "The jump host is missing a host or username"
        )
        .into());
    }
    build_connection_config(jump)
        .map(|c| Some(Box::new(c)))
        .map_err(|e| {
            crate::tr!(
                format!("跳板机 {}@{}：{e}", jump.username, jump.host),
                format!("Jump host {}@{}: {e}", jump.username, jump.host)
            )
        })
}

/// 传输函数在整文件哈希不一致时写下的 failure_reason（见 sftp::upload/download）。
const FAILURE_HASH_MISMATCH: &str = "hash_mismatch";

/// 断点里的进度还能不能接着用。数据已全部传完（trusted == file_size）也算：可能是最终校验时
/// 读远端断了，也可能是校验或替换阶段被取消、应用被退出——传输循环会直接跳到校验和替换。
/// 若当成「无可续传进度」，就会把已经完整的临时文件删掉、把整个大文件从头重传。
/// 只有哈希不一致例外：那份数据已被证明是坏的（进度也已清零）。
fn can_resume_from(trusted: u64, file_size: u64, failure_reason: Option<&str>) -> bool {
    trusted > 0 && trusted <= file_size && failure_reason != Some(FAILURE_HASH_MISMATCH)
}

/// 任务以取消或失败结束时，决定这份断点留不留。
/// 有已传的数据才留下（下次可以接着传）；一个字节都没传成的任务没有可续的东西，留着只会在
/// 「未完成的传输」里堆出一长串 0% 的条目——每个任务一份断点之后，一次批量里连着失败的
/// 几百个文件（比如目录没有写权限）会各留一份。
fn keep_checkpoint_if_resumable<C: checkpoint_store::StoredCheckpoint>(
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
fn path_matches_checkpoint(
    checkpoint_path: &str,
    resolved: &str,
    user_input: &str,
    source_name: &str,
) -> bool {
    let cp = checkpoint_path.trim();
    let base = user_input.trim().trim_end_matches('/');
    cp == resolved.trim()
        || cp == user_input.trim()
        || cp == base
        || cp == format!("{base}/{source_name}")
}

/// 路径的最后一段（文件名）；取不到时为空串，此时只按完整路径比较。
fn file_name_of(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

fn send_desktop_notification(app: &AppHandle, title: &str, body: &str) {
    let _ = app.notification().builder().title(title).body(body).show();
}

fn format_upload_failure(err: &UploadError, remote_path: &str, retry_count: u32) -> String {
    let body = match err {
        UploadError::HashMismatch => crate::tr!(
            "SHA-256 校验未通过，远端文件已删除，请重新上传",
            "SHA-256 verification failed; the remote file was deleted, please upload again"
        )
        .to_string(),
        UploadError::InvalidRemotePath(msg) => {
            crate::tr!(
                format!("远端路径错误：{remote_path} — {msg}"),
                format!("Remote path error: {remote_path} — {msg}")
            )
        }
        UploadError::RemoteLargerThanLocal { remote, local } => {
            crate::tr!(
                format!(
                    "远端路径错误：{remote_path} — 远端文件（{remote} 字节）大于本地文件（{local} 字节）"
                ),
                format!(
                    "Remote path error: {remote_path} — remote file ({remote} bytes) is larger than the local file ({local} bytes)"
                )
            )
        }
        UploadError::ResumeBoundaryMismatch { offset } => {
            crate::tr!(
                format!(
                    "远端路径错误：{remote_path} — 续传边界校验失败（offset={offset}），建议清除断点后重试"
                ),
                format!(
                    "Remote path error: {remote_path} — resume boundary verification failed (offset={offset}); clear the checkpoint and retry"
                )
            )
        }
        UploadError::SftpProtocol(error) => {
            format_remote_sftp_error(&error.to_string(), remote_path)
        }
        UploadError::Sftp(detail) => {
            if sftp::is_remote_path_message(detail) {
                detail.clone()
            } else {
                format_remote_sftp_error(detail, remote_path)
            }
        }
        _ => err.to_string(),
    };
    crate::tr!(
        format!("{body}（已累计自动重试 {retry_count} 次）"),
        format!("{body} (auto-retried {retry_count} times)")
    )
}

fn format_download_failure(err: &DownloadError, remote_path: &str, retry_count: u32) -> String {
    let body = match err {
        DownloadError::HashMismatch => crate::tr!(
            "SHA-256 校验未通过，本地文件已删除，请重新下载",
            "SHA-256 verification failed; the local file was deleted, please download again"
        )
        .to_string(),
        DownloadError::InvalidRemotePath(msg) | DownloadError::RemoteNotAFile(msg) => {
            crate::tr!(
                format!("远端路径错误：{remote_path} — {msg}"),
                format!("Remote path error: {remote_path} — {msg}")
            )
        }
        DownloadError::SftpProtocol(error) => {
            format_remote_sftp_error(&error.to_string(), remote_path)
        }
        DownloadError::Sftp(detail) => {
            if sftp::is_remote_path_message(detail) {
                detail.clone()
            } else {
                format_remote_sftp_error(detail, remote_path)
            }
        }
        _ => err.to_string(),
    };
    crate::tr!(
        format!("{body}（已累计自动重试 {retry_count} 次）"),
        format!("{body} (auto-retried {retry_count} times)")
    )
}

/// 结果页和回执上的校验说明。必须如实反映实际做过的校验：没有做整文件哈希时不能写「SHA-256 一致」。
fn completed_verify_summary(strict_chunk_verify: bool, verification: FinalVerification) -> String {
    match (verification, strict_chunk_verify) {
        (FinalVerification::WholeFileHash, true) => crate::tr!(
            "校验通过 · 逐块校验 + SHA-256 一致",
            "Verified · per-chunk check + SHA-256 match"
        ),
        (FinalVerification::WholeFileHash, false) => {
            crate::tr!("校验通过 · SHA-256 一致", "Verified · SHA-256 match")
        }
        // 只在服务器算不了哈希、且一口气传完时出现（见 sftp::transfer_common::CleanRun）。
        (FinalVerification::ChunksOnly, _) => crate::tr!(
            "校验通过 · 逐块校验（服务器不支持整文件哈希）",
            "Verified · per-chunk check (server cannot hash the whole file)"
        ),
    }
    .to_string()
}

/// 在访达中显示应用的数据位置（设置页里那几行路径），方便反馈问题时找到日志。
/// 只接受固定的几种位置而不是任意路径：界面只需要打开这几处，不给网页层留下「打开任意文件」的入口。
#[tauri::command(async)]
fn reveal_app_location(app: AppHandle, location: String) -> Result<(), String> {
    let path = match location.as_str() {
        "data" => storage::app_data_dir(),
        "known_hosts" => sftp::app_known_hosts_path(),
        "logs" => app.path().app_log_dir().map_err(|e| e.to_string())?,
        other => return Err(format!("unknown location: {other}")),
    };
    // 还没生成过（如从未信任过服务器）时退到最近的已存在上级目录，而不是报错。
    let target = path
        .ancestors()
        .find(|p| p.exists())
        .unwrap_or(&path)
        .to_path_buf();
    let mut command = std::process::Command::new("open");
    // 文件用 -R 在访达里选中它；目录直接打开。
    if target.is_file() {
        command.arg("-R");
    }
    command.arg(&target).status().map_err(|e| e.to_string())?;
    Ok(())
}

/// 批量传输结束时发一条汇总通知（批量中逐个文件不发，见 StartUploadRequest::in_batch）。
#[tauri::command]
fn notify_batch_result(app: AppHandle, title: String, body: String) {
    send_desktop_notification(&app, &title, &body);
}

/// 批量传输结束时由前端整体记一条历史（逐个文件在批量中不记，见 StartUploadRequest::in_batch）。
#[tauri::command(async)]
fn record_batch_history(entry: history::UploadHistoryEntry) -> Result<(), String> {
    history::record_batch(entry)
}

/// 批量上传前统计远端已有多少同名文件（只连接一次），供一次性确认。

#[tauri::command(async)]
fn local_paths_exist(paths: Vec<String>) -> Vec<bool> {
    paths
        .iter()
        .map(|p| std::path::Path::new(p).exists())
        .collect()
}

/// 下载时把选中的远端文件夹递归展开成文件列表（逐个目录列举，弱网下可能要几秒，所以是 async）。

#[tauri::command]
fn get_transfer_running(
    upload_runtime: State<'_, Mutex<UploadRuntime>>,
    download_runtime: State<'_, Mutex<DownloadRuntime>>,
) -> Result<TransferRunningState, String> {
    let upload_running = upload_runtime
        .lock()
        .map(|s| (s.is_running, s.events.as_ref().map(|e| e.task_id.clone())))
        .map_err(|e| e.to_string())?;
    let download_running = download_runtime
        .lock()
        .map(|s| (s.is_running, s.events.as_ref().map(|e| e.task_id.clone())))
        .map_err(|e| e.to_string())?;
    Ok(TransferRunningState {
        upload_running: upload_running.0,
        download_running: download_running.0,
        upload_task_id: upload_running.1,
        download_task_id: download_running.1,
    })
}

/// 等工作线程退出后才放行关窗，确保最后一份断点已经写完。
const CLOSE_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[tauri::command(async)]
fn prepare_app_close(app: AppHandle, gate: State<'_, CloseGate>) -> Result<(), String> {
    gate.requested.store(true, Ordering::Relaxed);
    let _ = cancel_remote_command(app.state::<Mutex<CommandRuntime>>());
    let _ = cancel_upload(app.clone(), app.state::<Mutex<UploadRuntime>>());
    let _ = cancel_download(app.clone(), app.state::<Mutex<DownloadRuntime>>());
    let deadline = std::time::Instant::now() + CLOSE_WAIT_TIMEOUT;
    loop {
        let uploading = app
            .state::<Mutex<UploadRuntime>>()
            .lock()
            .map_err(|e| e.to_string())?
            .is_running;
        let downloading = app
            .state::<Mutex<DownloadRuntime>>()
            .lock()
            .map_err(|e| e.to_string())?
            .is_running;
        let commanding = app
            .state::<Mutex<CommandRuntime>>()
            .lock()
            .map_err(|e| e.to_string())?
            .cancel_flag
            .is_some();
        if !uploading && !downloading && !commanding {
            break;
        }
        if std::time::Instant::now() >= deadline {
            gate.requested.store(false, Ordering::Relaxed);
            log::warn!(
                "close_wait_timeout upload={uploading} download={downloading} command={commanding}"
            );
            return Err(crate::tr!(
                "任务仍在停止，请稍后再次关闭窗口。",
                "Tasks are still stopping. Try closing the window again shortly."
            )
            .into());
        }
        thread::sleep(CLOSE_POLL_INTERVAL);
    }
    log::info!("app_close_ready: all workers stopped");
    gate.approved.store(true, Ordering::Relaxed);
    Ok(())
}

/// 即使后端暂时空闲，前端仍可能在预检、队列间隙或编辑草稿。每次关闭都交给界面协调。
fn should_block_app_close(gate: &CloseGate) -> bool {
    !gate.approved.load(Ordering::Relaxed)
}

#[tauri::command]
fn list_hosts() -> Result<Vec<SshHostEntry>, String> {
    list_ssh_hosts()
}

#[tauri::command]
fn get_host(alias: String) -> Result<Option<SshHostEntry>, String> {
    resolve_host(&alias)
}

/// 所有未完成的传输，按方向分开，最近更新的在前。
#[derive(Serialize)]
struct SavedCheckpoints {
    uploads: Vec<UploadCheckpoint>,
    downloads: Vec<DownloadCheckpoint>,
}

/// 列出每个任务各自保存的断点。已完成的不算「未完成」：完成后断点会被删除，
/// 这里读到的 completed 只可能是删除失败的残留。
#[tauri::command]
fn list_saved_checkpoints() -> SavedCheckpoints {
    SavedCheckpoints {
        uploads: list_checkpoints()
            .into_iter()
            .filter(|cp| cp.status != CheckpointStatus::Completed)
            .collect(),
        downloads: list_download_checkpoints()
            .into_iter()
            .filter(|cp| cp.status != CheckpointStatus::Completed)
            .collect(),
    }
}

#[derive(Serialize)]
struct ClearCheckpointOutcome {
    /// 未能删除、仍留在服务器上的临时文件；界面据此提示用户手动处理。
    leftover: Option<String>,
}

/// 清除上传断点，并删掉它在服务器上的临时文件（已无法续传）。只有当前连接正是断点所属的服务器时
/// 才连过去删；否则或删除失败时仍清除断点，并把残留位置告诉用户。
#[tauri::command(async)]
fn clear_saved_checkpoint(
    runtime: State<'_, Mutex<UploadRuntime>>,
    request: Option<ConnectionRequest>,
    id: String,
) -> Result<ClearCheckpointOutcome, String> {
    // 传输线程正在往这个断点对应的临时文件里写：此时删掉它，传完后才会在替换阶段莫名失败。
    if runtime.lock().map_err(|e| e.to_string())?.is_running {
        return Err(crate::tr!(
            "上传进行中，请先取消再清除断点",
            "An upload is in progress; cancel it before clearing the checkpoint"
        )
        .into());
    }
    discard_upload_checkpoint(request, &id)
}

/// 命令的实际工作，与「是否正在传输」的检查分开，端到端测试可以不经 Tauri 状态直接调用。
fn discard_upload_checkpoint(
    request: Option<ConnectionRequest>,
    id: &str,
) -> Result<ClearCheckpointOutcome, String> {
    // 先读出来再删文件：临时文件的位置记在断点里。
    let checkpoint = list_checkpoints().into_iter().find(|cp| cp.id == id);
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

/// 清除下载断点，并删掉本地的临时文件（已无法续传）。
#[tauri::command(async)]
fn clear_saved_download_checkpoint(
    runtime: State<'_, Mutex<DownloadRuntime>>,
    id: String,
) -> Result<(), String> {
    // 理由同 clear_saved_checkpoint：不能删掉传输线程正在写的临时文件。
    if runtime.lock().map_err(|e| e.to_string())?.is_running {
        return Err(crate::tr!(
            "下载进行中，请先取消再清除断点",
            "A download is in progress; cancel it before clearing the checkpoint"
        )
        .into());
    }
    discard_download_checkpoint(&id)
}

fn discard_download_checkpoint(id: &str) -> Result<(), String> {
    let checkpoint = list_download_checkpoints()
        .into_iter()
        .find(|cp| cp.id == id);
    remove_download_checkpoint(id)?;
    if let Some(cp) = checkpoint.filter(|cp| cp.staged) {
        staging_cleanup::remove_local_staging(&cp.local_path);
    }
    Ok(())
}

#[tauri::command(async)]
fn list_saved_profiles() -> Result<Vec<ConnectionProfile>, String> {
    list_profiles()
}

/// 读钥匙串可能等待用户在系统授权框里操作，必须 async，不能卡住 UI 线程。
#[tauri::command(async)]
fn update_connection_profile_extras(
    request: UpdateProfileExtrasRequest,
) -> Result<ConnectionProfile, String> {
    update_profile_extras(request)
}

#[tauri::command(async)]
fn run_remote_command(
    app: AppHandle,
    runtime: State<'_, Mutex<CommandRuntime>>,
    request: RunCommandRequest,
) -> Result<CommandOutcome, CommandError> {
    let events = TaskEvents::new(request.task_id.clone())?;
    if request.template.trim().is_empty() {
        return Err(crate::tr!("命令为空", "Command is empty").into());
    }
    let config = build_connection_config(&request.connection)?;
    let cancel = Arc::new(AtomicBool::new(false));
    let abort_socket = Arc::new(Mutex::new(None));
    {
        let mut state = runtime.lock().map_err(|e| e.to_string())?;
        if app.state::<CloseGate>().requested.load(Ordering::Relaxed) {
            return Err(crate::tr!(
                "应用正在关闭，不能启动新任务",
                "The app is closing; new tasks cannot start"
            )
            .into());
        }
        if state.cancel_flag.is_some() {
            return Err(crate::tr!("已有命令在执行", "A command is already running").into());
        }
        state.cancel_flag = Some(cancel.clone());
        state.abort_socket = Some(abort_socket.clone());
    }
    let result = run_sftp_remote_command(
        &config,
        &request.template,
        &request.context,
        &cancel,
        &abort_socket,
        |line| {
            let _ = events.emit(
                &app,
                "command-output",
                CommandOutputEvent {
                    line: line.to_string(),
                },
            );
        },
    );
    if let Err(err) = &result {
        activity::error(
            activity::Category::Command,
            crate::tr!(
                format!("命令未能执行：{err}"),
                format!("Command could not run: {err}")
            ),
        );
    }
    if let Ok(mut state) = runtime.lock() {
        *state = CommandRuntime::default();
    }
    result.map_err(CommandError::from)
}

#[tauri::command]
fn cancel_remote_command(runtime: State<'_, Mutex<CommandRuntime>>) -> Result<(), String> {
    let state = runtime.lock().map_err(|e| e.to_string())?;
    if let Some(flag) = &state.cancel_flag {
        flag.store(true, Ordering::Relaxed);
    }
    // 关掉 socket 才能让阻塞中的 read 立刻返回，否则要等到下一段输出或超时。
    if let Some(holder) = &state.abort_socket {
        if let Ok(guard) = holder.lock() {
            if let Some(socket) = guard.as_ref() {
                abort_socket(socket);
            }
        }
    }
    Ok(())
}

/// 前端在启动和用户切换语言时调用，后续生成的错误信息与日志随之切换。
#[tauri::command]
fn set_language(language: String) {
    i18n::set_english(language == "en");
}

/// 把拖入/选择的文件和文件夹展开成待上传列表；遍历大目录可能较慢，所以放到后台线程。
#[tauri::command(async)]
fn expand_local_paths(paths: Vec<String>) -> local_files::ExpandedPaths {
    let expanded = local_files::expand_local_paths(&paths);
    report_skipped_entries(&expanded.skipped);
    expanded
}

/// 日志页里最多列出几个被跳过的条目；再多只报数量，完整清单在日志文件里（每个一行）。
const SKIPPED_ENTRIES_SHOWN: usize = 5;

/// 把「存在但不会传输」的条目写进活动日志：界面只提示数量，这里给出具体是哪些。
fn report_skipped_entries(skipped: &[String]) {
    if skipped.is_empty() {
        return;
    }
    let shown = skipped
        .iter()
        .take(SKIPPED_ENTRIES_SHOWN)
        .cloned()
        .collect::<Vec<_>>();
    let more = skipped.len() - shown.len();
    let suffix = if more > 0 {
        crate::tr!(
            format!(" 等 {} 项", skipped.len()),
            format!(" and {more} more")
        )
    } else {
        String::new()
    };
    activity::warn(
        activity::Category::Transfer,
        crate::tr!(
            format!(
                "以下条目不会传输（符号链接、特殊文件或无法识别的文件名）：{}{suffix}",
                shown.join("、")
            ),
            format!(
                "These entries will not be transferred (symbolic links, special files or undecodable names): {}{suffix}",
                shown.join(", ")
            )
        ),
    );
}

#[derive(Serialize)]
struct FileDigest {
    size: u64,
    sha256: String,
}

/// 传输凭证里的文件指纹。取本地文件：传输已逐块或整体比对过两端一致，本地哈希即两端内容的哈希；
/// 预检时算过的直接命中缓存。读不了的文件返回 None，凭证里如实标注。
#[tauri::command(async)]
fn local_file_digests(paths: Vec<String>) -> Vec<Option<FileDigest>> {
    paths
        .iter()
        .map(|path| {
            let path = std::path::Path::new(path);
            let size = std::fs::metadata(path).ok()?.len();
            let sha256 = local_sha256(path)?;
            Some(FileDigest { size, sha256 })
        })
        .collect()
}

/// 保存传输凭证。路径来自系统保存对话框（用户亲自选的），这里只负责写入。
#[tauri::command(async)]
fn save_text_file(path: String, content: String) -> Result<(), String> {
    std::fs::write(&path, content)
        .map_err(|e| crate::tr!(format!("保存失败：{e}"), format!("Could not save: {e}")))
}

#[tauri::command]
fn list_activity_log() -> Vec<activity::ActivityEntry> {
    activity::entries()
}

#[tauri::command]
fn clear_activity_log() {
    activity::clear();
}

#[tauri::command(async)]
fn get_profile_secrets(id: String) -> Result<ProfileSecrets, String> {
    profile_secrets(&id)
}

#[tauri::command(async)]
fn save_connection_profile(request: SaveProfileRequest) -> Result<ConnectionProfile, String> {
    save_profile(request)
}

#[tauri::command(async)]
fn delete_connection_profile(id: String) -> Result<(), String> {
    delete_profile(id)
}

#[tauri::command(async)]
fn list_upload_history() -> Result<Vec<history::UploadHistoryEntry>, String> {
    list_history()
}

/// 预检结论：目标已存在且服务器无法安全替换它。前端据此在开始前拦下（见 src/app/transfer.ts）。
const PROBE_ACTION_REPLACE_UNAVAILABLE: &str = "replace_unavailable";

/// 上传预检中优先于续传/覆盖判断的两种结论：远端已是同一个文件（无需上传），
/// 或远端空间不足（传到一半才失败不如现在就告诉用户）。都不成立时返回 None 走原流程。
#[expect(
    clippy::too_many_arguments,
    reason = "两个方向的预检合并时改为传结构体；届时此标注会因不再触发而报错，提醒删除"
)]
fn upload_preflight(
    session: &ssh2::Session,
    sftp: &ssh2::Sftp,
    local_path: &std::path::Path,
    remote_path: &str,
    local_size: u64,
    remote_size: u64,
    reusable_bytes: u64,
    verified_bytes: u64,
) -> Option<(&'static str, String)> {
    if files_identical(
        session,
        remote_path,
        local_path,
        local_size,
        remote_size,
        verified_bytes,
    ) {
        activity::info(
            activity::Category::Verify,
            crate::tr!(
                format!("远端 {remote_path} 与本地文件 SHA-256 一致，无需上传"),
                format!("{remote_path} already matches the local file (SHA-256); skipping upload")
            ),
        );
        return Some((
            "identical",
            crate::tr!(
                "远端已有完全相同的文件（SHA-256 一致），无需上传",
                "The server already has an identical file (SHA-256 match); no upload needed"
            )
            .into(),
        ));
    }

    let free = remote_free_bytes(session, sftp, remote_path)?;
    let dir = remote_path
        .rsplit_once('/')
        .map_or("/", |(d, _)| if d.is_empty() { "/" } else { d });
    let needed = bytes_needed(local_size, reusable_bytes.max(verified_bytes));
    if free < needed {
        let message = crate::tr!(
            format!(
                "远端磁盘空间不足：{dir} 剩余 {}，还需要 {}",
                activity::format_bytes(free),
                activity::format_bytes(needed)
            ),
            format!(
                "Not enough space on the server: {} free in {dir}, {} needed",
                activity::format_bytes(free),
                activity::format_bytes(needed)
            )
        );
        activity::error(activity::Category::Transfer, message.clone());
        return Some(("insufficient_space", message));
    }
    None
}

/// 两端是否已是同一个文件。大小一致且没有进行中的续传才值得比对哈希——正在续传的文件
/// 两端大小本来就不同；任何一端算不出哈希（如服务器不允许执行命令）都按「不同」处理，照常传输。
fn files_identical(
    session: &ssh2::Session,
    remote_path: &str,
    local_path: &std::path::Path,
    source_size: u64,
    target_size: u64,
    verified_bytes: u64,
) -> bool {
    let resuming = verified_bytes > 0 && verified_bytes < source_size;
    if source_size == 0 || target_size != source_size || resuming {
        return false;
    }
    matches!(
        (remote_sha256(session, remote_path), local_sha256(local_path)),
        (Some(remote), Some(local)) if remote == local
    )
}

/// 下载预检，与 upload_preflight 对称：本地已是同一个文件则无需下载；本地磁盘不够则现在就拦下。
fn download_preflight(
    session: &ssh2::Session,
    remote_path: &str,
    local_path: &std::path::Path,
    remote_size: u64,
    local_size: u64,
    reusable_bytes: u64,
    verified_bytes: u64,
) -> Option<(&'static str, String)> {
    if files_identical(
        session,
        remote_path,
        local_path,
        remote_size,
        local_size,
        verified_bytes,
    ) {
        activity::info(
            activity::Category::Verify,
            crate::tr!(
                format!(
                    "本地 {} 与远端文件 SHA-256 一致，无需下载",
                    local_path.display()
                ),
                format!(
                    "{} already matches the remote file (SHA-256); skipping download",
                    local_path.display()
                )
            ),
        );
        return Some((
            "identical",
            crate::tr!(
                "本地已有完全相同的文件（SHA-256 一致），无需下载",
                "An identical file already exists locally (SHA-256 match); no download needed"
            )
            .into(),
        ));
    }

    let free = local_free_bytes(local_path)?;
    let needed = bytes_needed(remote_size, reusable_bytes.max(verified_bytes));
    if free < needed {
        let dir = local_path
            .parent()
            .map_or_else(|| "/".into(), |d| d.display().to_string());
        let message = crate::tr!(
            format!(
                "本地磁盘空间不足：{dir} 剩余 {}，还需要 {}",
                activity::format_bytes(free),
                activity::format_bytes(needed)
            ),
            format!(
                "Not enough local disk space: {} free in {dir}, {} needed",
                activity::format_bytes(free),
                activity::format_bytes(needed)
            )
        );
        activity::error(activity::Category::Transfer, message.clone());
        return Some(("insufficient_space", message));
    }
    None
}

#[tauri::command(async)]
fn probe_remote_upload(request: ProbeUploadRequest) -> Result<RemoteUploadProbe, CommandError> {
    if request.host.trim().is_empty() {
        return Err(crate::tr!("请填写主机", "Please enter a host").into());
    }
    if request.remote_path.trim().is_empty() {
        return Err(crate::tr!("请填写远端路径", "Please enter a remote path").into());
    }

    let local_path = PathBuf::from(&request.local_path);
    if !local_path.is_file() {
        return Err(crate::tr!("本地文件不存在", "Local file does not exist").into());
    }

    let local_size = std::fs::metadata(&local_path)
        .map_err(CommandError::from)?
        .len();
    let resolved_remote_path =
        resolve_remote_path(&request.remote_path, &local_path).map_err(CommandError::from)?;

    let conn = ConnectionRequest {
        host: request.host.clone(),
        port: request.port,
        username: request.username.clone(),
        auth_type: request.auth_type.clone(),
        password: request.password.clone(),
        key_path: request.key_path.clone(),
        key_passphrase: request.key_passphrase.clone(),
        jump: request.jump.clone(),
    };
    let config = build_connection_config(&conn)?;
    // 复用测试连接 / 上一次预检留下的会话，成功后再留给紧接着的传输线程：
    // 从点击开始到出现进度之间不必再为每一步各做一次完整握手。
    let (session, abort) = sftp::acquire_session(&config).map_err(CommandError::from)?;
    let probe = (|| -> Result<RemoteUploadProbe, CommandError> {
        let sftp = session.sftp().map_err(CommandError::from)?;

        let actual_remote_path = resolve_upload_target(&sftp, &resolved_remote_path, &local_path)
            .map_err(CommandError::from)?;

        let parent_hint = remote_parent_status(&sftp, &actual_remote_path);

        // 是否存在以 stat 成功为准而不是大小：0 字节的远端文件同样会被替换，也要走覆盖确认。
        let remote_stat = match sftp.stat(std::path::Path::new(&actual_remote_path)) {
            Ok(stat) => Some(stat),
            Err(error) if sftp::is_sftp_not_found(&error) => None,
            Err(error) => return Err(CommandError::from(error)),
        };
        let remote_exists = remote_stat.is_some();
        let remote_size = remote_stat.and_then(|stat| stat.size).unwrap_or(0);

        let checkpoints = list_checkpoints();
        let matching_checkpoint = checkpoints.iter().find(|cp| {
            cp.local_path == request.local_path
                && path_matches_checkpoint(
                    &cp.remote_path,
                    &actual_remote_path,
                    &request.remote_path,
                    file_name_of(&request.local_path),
                )
                && cp.host == request.host
                && cp.port == request.port
                && cp.username == request.username
        });
        // 新传输先写临时文件；只有旧版本留下的断点仍直接写在目标文件里（见 UploadCheckpoint::staged）。
        let staged = matching_checkpoint.is_none_or(|cp| cp.staged);
        // 已在远端、可就地复用的字节。临时文件的大小不能算数：并行传输时各连接往文件的不同位置写，
        // 文件大小很快接近完整大小，实际写进去的却只有一部分；真正占了空间的以断点记录（verified_bytes）为准。
        // 旧版断点直接写目标文件，目标现有的字节会被原地覆盖，不需要额外空间。
        let reusable_bytes = if staged { 0 } else { remote_size };
        let verified_bytes = matching_checkpoint
            .map(|cp| {
                if cp.verified_bytes > 0 {
                    cp.verified_bytes
                } else {
                    cp.uploaded_bytes
                }
            })
            .unwrap_or(0);

        let preflight = upload_preflight(
            &session,
            &sftp,
            &local_path,
            &actual_remote_path,
            local_size,
            remote_size,
            reusable_bytes,
            verified_bytes,
        );

        let (action, message) = if let Some(preflight) = preflight {
            preflight
        // 目标已存在时，新文件要靠服务器上的 mv 原子替换旧文件。只开放 SFTP 的服务器做不到，
        // 而「先删旧文件再改名」中途断线会让两份都丢，所以引擎宁可不替换。这一点必须现在就说：
        // 以前要等整个文件传完、校验完，才在最后一步报错。只在服务器明确答复「不能执行命令」时拦，
        // 没问出结果（如超时）不拦，避免弱网下误报。
        } else if remote_exists
            && staged
            && sftp::probe_exec(&session) == sftp::ExecSupport::Unavailable
        {
            log::warn!(
                "upload_preflight_replace_unavailable target={actual_remote_path} remote_size={remote_size}"
            );
            (
                PROBE_ACTION_REPLACE_UNAVAILABLE,
                crate::tr!(
                    "远端已有同名文件，而这台服务器只开放 SFTP、不允许执行命令，无法在不冒丢失旧文件风险的前提下替换它。旧文件未被改动",
                    "A file with this name already exists, and this server only allows SFTP (no command execution), so it cannot be replaced without risking the existing file. The existing file has not been touched"
                )
                .into(),
            )
        // 以下两个分支只看「属于这次传输」的断点：用全局断点的话，另一个文件留下的失败状态
        // 会让这次传输被报成「仅需重试校验」并跳过覆盖确认，实际却是整份重传、替换远端文件。
        } else if matching_checkpoint.is_some_and(|cp| {
            // 数据已全部到位、只差校验/替换（见 can_resume_from），无论上次是断网、取消还是退出。
            cp.file_size > 0
                && cp.uploaded_bytes >= cp.file_size
                && cp.failure_reason.as_deref() != Some(FAILURE_HASH_MISMATCH)
        }) {
            (
                "verify_retry",
                crate::tr!(
                    "传输已完成，仅需重试最终校验，无需从头重传",
                    "Transfer already complete; only the final verification will be retried, no full re-upload"
                )
                .into(),
            )
        } else if matching_checkpoint
            .is_some_and(|cp| cp.failure_reason.as_deref() == Some(FAILURE_HASH_MISMATCH))
        {
            (
                "full_reupload",
                crate::tr!(
                    "上次校验未通过，将从头重传；远端原文件在新文件校验通过前保持不变",
                    "Last verification failed; the file will be uploaded again from scratch, and the existing remote file stays untouched until the new one is verified"
                )
                .into(),
            )
        } else if verified_bytes > 0 && verified_bytes < local_size {
            (
                "resume",
                // 说「已完成多少」而不是「从哪里续传」：并行传输后已完成的部分不一定是文件开头连续的一段。
                crate::tr!(
                    format!(
                        "已完成 {}，将继续传输剩余部分",
                        activity::format_bytes(verified_bytes)
                    ),
                    format!(
                        "{} already transferred; the rest will be sent",
                        activity::format_bytes(verified_bytes)
                    )
                ),
            )
        } else if remote_exists && staged {
            (
                "overwrite",
                crate::tr!(
                    format!(
                        "远端已有文件（{}），传完并校验通过后才会替换，期间旧文件保持不变",
                        activity::format_bytes(remote_size)
                    ),
                    format!(
                        "Remote file already exists ({}); it is replaced only after the upload is verified, until then the old file stays untouched",
                        activity::format_bytes(remote_size)
                    )
                ),
            )
        } else if remote_exists {
            (
                "overwrite",
                crate::tr!(
                    format!("远端已有文件（{} 字节），将覆盖重传", remote_size),
                    format!(
                        "Remote file already exists ({}); it will be overwritten",
                        activity::format_bytes(remote_size)
                    )
                ),
            )
        } else {
            (
                "new",
                crate::tr!(
                    "远端无此文件，将新建上传",
                    "Remote file does not exist; a new upload will be created"
                )
                .into(),
            )
        };

        let message = if let Some(parent_msg) = parent_hint {
            crate::tr!(
                format!("{message}。{parent_msg}"),
                format!("{message}. {parent_msg}")
            )
        } else {
            message
        };

        Ok(RemoteUploadProbe {
            resolved_remote_path: actual_remote_path,
            remote_exists,
            remote_size,
            local_size,
            verified_bytes,
            action: action.into(),
            message,
        })
    })();
    if probe.is_ok() {
        sftp::release_session(&config, session, abort);
    }
    probe
}

#[tauri::command(async)]
fn probe_remote_download(
    request: ProbeDownloadRequest,
) -> Result<RemoteDownloadProbe, CommandError> {
    if request.host.trim().is_empty() {
        return Err(crate::tr!("请填写主机", "Please enter a host").into());
    }
    if request.remote_path.trim().is_empty() {
        return Err(crate::tr!("请填写远端文件路径", "Please enter a remote file path").into());
    }
    if request.local_path.trim().is_empty() {
        return Err(crate::tr!("请填写本地保存路径", "Please enter a local save path").into());
    }

    let conn = ConnectionRequest {
        host: request.host.clone(),
        port: request.port,
        username: request.username.clone(),
        auth_type: request.auth_type.clone(),
        password: request.password.clone(),
        key_path: request.key_path.clone(),
        key_passphrase: request.key_passphrase.clone(),
        jump: request.jump.clone(),
    };
    let config = build_connection_config(&conn)?;
    // 复用测试连接 / 上一次预检留下的会话，成功后再留给紧接着的传输线程：
    // 从点击开始到出现进度之间不必再为每一步各做一次完整握手。
    let (session, abort) = sftp::acquire_session(&config).map_err(CommandError::from)?;
    let probe = (|| -> Result<RemoteDownloadProbe, CommandError> {
        let sftp = session.sftp().map_err(CommandError::from)?;

        let remote_path = request.remote_path.trim();
        let remote_stat = sftp.stat(std::path::Path::new(remote_path)).map_err(|e| {
            let message = crate::tr!(
                format!("远端路径错误：{remote_path} — 无法访问：{e}"),
                format!("Remote path error: {remote_path} — cannot access: {e}")
            );
            CommandError::from(e).with_message(message)
        })?;
        if !remote_stat.is_file() {
            return Err(CommandError::from(DownloadError::RemoteNotAFile(remote_path.to_string())).with_message(crate::tr!(
                format!("远端路径错误：{remote_path} — 请填写服务器上的文件路径，不能是目录"),
                format!(
                    "Remote path error: {remote_path} — enter a file path on the server, not a directory"
                )
            )));
        }
        let remote_size = remote_stat.size.unwrap_or(0);

        let file_name = remote_file_name(remote_path).map_err(CommandError::from)?;
        let resolved_local_path =
            resolve_local_path(&request.local_path, &file_name).map_err(CommandError::from)?;
        let local_size = match std::fs::metadata(&resolved_local_path) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(CommandError::from(error)),
        };

        let checkpoints = list_download_checkpoints();
        let matching_checkpoint = checkpoints.iter().find(|cp| {
            path_matches_checkpoint(
                &cp.local_path,
                &resolved_local_path,
                &request.local_path,
                &file_name,
            ) && cp.remote_path.trim() == remote_path
                && cp.host == request.host
                && cp.port == request.port
                && cp.username == request.username
        });
        // 与上传对称：新下载先写临时文件，可续传的字节在临时文件里；旧版断点仍在正式文件里。
        let staged = matching_checkpoint.is_none_or(|cp| cp.staged);
        // 与上传预检相同：临时文件的大小不代表已写入的数据量，以断点记录为准。
        let reusable_bytes = if staged { 0 } else { local_size };
        let verified_bytes = matching_checkpoint
            .map(|cp| {
                if cp.verified_bytes > 0 {
                    cp.verified_bytes
                } else {
                    cp.downloaded_bytes
                }
            })
            .unwrap_or(0);

        let local_exists = local_size > 0;
        let preflight = download_preflight(
            &session,
            remote_path,
            std::path::Path::new(&resolved_local_path),
            remote_size,
            local_size,
            reusable_bytes,
            verified_bytes,
        );
        let (action, message) = if let Some(preflight) = preflight {
            preflight
        // 与上传预检相同：只看属于这次下载的断点，别的文件留下的失败状态不能影响这里的结论。
        } else if matching_checkpoint.is_some_and(|cp| {
            // 数据已全部到位、只差校验/替换（见 can_resume_from），无论上次是断网、取消还是退出。
            cp.file_size > 0
                && cp.downloaded_bytes >= cp.file_size
                && cp.failure_reason.as_deref() != Some(FAILURE_HASH_MISMATCH)
        }) {
            (
                "verify_retry",
                crate::tr!(
                    "传输已完成，仅需重试最终校验，无需从头重下",
                    "Transfer already complete; only the final verification will be retried, no full re-download"
                )
                .into(),
            )
        } else if matching_checkpoint
            .is_some_and(|cp| cp.failure_reason.as_deref() == Some(FAILURE_HASH_MISMATCH))
        {
            (
                "full_redownload",
                crate::tr!(
                    "上次校验未通过，将从头重下；本地原文件在新文件校验通过前保持不变",
                    "Last verification failed; the file will be downloaded again from scratch, and the existing local file stays untouched until the new one is verified"
                )
                .into(),
            )
        } else if verified_bytes > 0 && verified_bytes < remote_size {
            (
                "resume",
                // 说「已完成多少」而不是「从哪里续传」：并行传输后已完成的部分不一定是文件开头连续的一段。
                crate::tr!(
                    format!(
                        "已完成 {}，将继续传输剩余部分",
                        activity::format_bytes(verified_bytes)
                    ),
                    format!(
                        "{} already transferred; the rest will be sent",
                        activity::format_bytes(verified_bytes)
                    )
                ),
            )
        } else if local_exists && staged {
            (
                "overwrite",
                crate::tr!(
                    format!(
                        "本地已有同名文件（{}），下载并校验通过后才会替换，期间旧文件保持不变",
                        activity::format_bytes(local_size)
                    ),
                    format!(
                        "A local file with this name already exists ({}); it is replaced only after the download is verified, until then it stays untouched",
                        activity::format_bytes(local_size)
                    )
                ),
            )
        } else if local_exists {
            (
                "overwrite",
                crate::tr!(
                    format!("本地已有文件（{} 字节），将覆盖重下", local_size),
                    format!(
                        "Local file already exists ({}); it will be overwritten",
                        activity::format_bytes(local_size)
                    )
                ),
            )
        } else {
            (
                "new",
                crate::tr!(
                    "本地无此文件，将新建下载",
                    "Local file does not exist; a new download will be created"
                )
                .into(),
            )
        };

        Ok(RemoteDownloadProbe {
            resolved_local_path,
            resolved_remote_path: remote_path.to_string(),
            remote_exists: true,
            remote_size,
            local_size,
            verified_bytes,
            action: action.into(),
            message,
        })
    })();
    if probe.is_ok() {
        sftp::release_session(&config, session, abort);
    }
    probe
}

#[tauri::command(async)]
fn test_connection(request: ConnectionRequest) -> Result<String, CommandError> {
    if request.host.trim().is_empty() {
        return Err(crate::tr!("请填写主机", "Please enter a host").into());
    }
    if request.username.trim().is_empty() {
        return Err(crate::tr!("请填写用户名", "Please enter a username").into());
    }

    let config = build_connection_config(&request)?;
    test_sftp_connection(&config).map_err(CommandError::from)
}

/// 前端在任何需要认证的连接前先调这个：未知主机时拿到指纹弹窗让用户确认，
/// 而不是等连接失败后再从错误字符串里解析。async 是为了握手期间不阻塞 UI 线程。
#[tauri::command(async)]
fn check_host_key(request: HostKeyRequest) -> Result<HostKeyInfo, CommandError> {
    let host = request.host.trim();
    if host.is_empty() {
        return Err(crate::tr!("请填写主机", "Please enter a host").into());
    }
    let jump = build_jump_config(request.jump.as_deref())?;
    let (session, _) =
        open_handshake(host, request.port, jump.as_deref()).map_err(CommandError::from)?;
    inspect_host_key(&session, host, request.port).map_err(CommandError::from)
}

#[tauri::command(async)]
fn trust_host_key(request: TrustHostKeyRequest) -> Result<(), CommandError> {
    let host = request.host.trim();
    let jump = build_jump_config(request.jump.as_deref())?;
    let (session, _) =
        open_handshake(host, request.port, jump.as_deref()).map_err(|e| e.to_string())?;
    sftp::trust_host_key(&session, host, request.port, &request.fingerprint)
        .map_err(CommandError::from)
}

#[tauri::command]
fn cancel_upload(app: AppHandle, runtime: State<'_, Mutex<UploadRuntime>>) -> Result<(), String> {
    let state = runtime.lock().map_err(|e| e.to_string())?;
    if !state.is_running {
        return Err(crate::tr!("当前没有进行中的上传", "No upload is in progress").into());
    }

    if let Some(flag) = &state.cancel_flag {
        flag.store(true, Ordering::Relaxed);
    }

    if let Some(aborts) = &state.abort_socket {
        aborts.abort_all();
    }

    let events = state.events.as_ref().ok_or("Missing transfer identity")?;
    let _ = events.emit(
        &app,
        "upload-progress",
        UploadProgressEvent {
            failure: None,
            uploaded_bytes: 0,
            total_bytes: 0,
            status: "cancelling".into(),
            message: crate::tr!(
                "正在取消，正在中断连接...",
                "Cancelling, closing the connection..."
            )
            .into(),
            retry_count: 0,
            verify_summary: None,
            done_ranges: None,
        },
    );

    Ok(())
}

#[tauri::command(async)]
fn start_upload(
    app: AppHandle,
    runtime: State<'_, Mutex<UploadRuntime>>,
    request: StartUploadRequest,
) -> Result<(), CommandError> {
    let events = TaskEvents::new(request.task_id.clone())?;
    let mut state = runtime.lock().map_err(|e| e.to_string())?;
    if app.state::<CloseGate>().requested.load(Ordering::Relaxed) {
        return Err(crate::tr!(
            "应用正在关闭，不能启动新任务",
            "The app is closing; new tasks cannot start"
        )
        .into());
    }
    if state.is_running {
        return Err(crate::tr!("已有上传任务在进行中", "An upload is already in progress").into());
    }

    let local_path = PathBuf::from(&request.local_path);
    if !local_path.is_file() {
        return Err(crate::tr!("本地文件不存在", "Local file does not exist").into());
    }

    if request.remote_path.trim().is_empty() {
        return Err(crate::tr!("请填写远端路径", "Please enter a remote path").into());
    }

    let resolved_remote_path =
        sftp::resolve_remote_path(&request.remote_path, &local_path).map_err(|e| e.to_string())?;

    let saved_key_path = request.key_path.clone();
    let auth = build_auth(&ConnectionRequest {
        host: request.host.clone(),
        port: request.port,
        username: request.username.clone(),
        auth_type: request.auth_type.clone(),
        password: request.password.clone(),
        key_path: request.key_path.clone(),
        key_passphrase: request.key_passphrase.clone(),
        jump: request.jump.clone(),
    })?;

    // 所有可能失败的准备工作都必须在写断点、置 is_running 之前完成：之后再出错的话
    // 没有工作线程来复位状态，此后每次开始都会报「已有任务在进行中」。
    let jump = build_jump_config(request.jump.as_deref())?;
    let auth_kind = match &auth {
        AuthMethod::Password(_) => AuthKind::Password,
        AuthMethod::PrivateKey { .. } => AuthKind::PrivateKey,
    };

    let (file_size, local_mtime) = file_fingerprint(&local_path)?;

    // 每个任务一份断点。这里找的是「占着同一个目标位置」的那一份：目标相同就共用同一个临时文件，
    // 能续传就接着它传，不能续传（换了源文件、强制重传、上次校验失败）就由这次传输取代它。
    // 其他目标的断点一概不碰——以前只有一份断点时，传别的文件会把暂停中的大文件进度冲掉。
    let existing_checkpoint = list_checkpoints().into_iter().find(|cp| {
        cp.host == request.host
            && cp.port == request.port
            && cp.username == request.username
            && path_matches_checkpoint(
                &cp.remote_path,
                &resolved_remote_path,
                &request.remote_path,
                file_name_of(&request.local_path),
            )
    });
    let user_force_overwrite = request.force_overwrite.unwrap_or(false);
    let mut should_resume = existing_checkpoint.as_ref().is_some_and(|cp| {
        let trusted = if cp.verified_bytes > 0 {
            cp.verified_bytes
        } else {
            cp.uploaded_bytes
        };
        path_matches_checkpoint(
            &cp.remote_path,
            &resolved_remote_path,
            &request.remote_path,
            file_name_of(&request.local_path),
        ) && cp.local_path == request.local_path
            && cp.host == request.host
            && cp.port == request.port
            && cp.username == request.username
            && can_resume_from(trusted, cp.file_size, cp.failure_reason.as_deref())
            && matches!(
                cp.status,
                CheckpointStatus::InProgress | CheckpointStatus::Failed
            )
    });

    if user_force_overwrite {
        should_resume = false;
    }

    if should_resume {
        let cp = existing_checkpoint.as_ref().unwrap();
        if cp.file_size != file_size {
            return Err(CommandError::from(UploadError::LocalFileChanged).with_message(crate::tr!(
                format!(
                    "本地文件大小已变化（断点记录 {} 字节，当前 {} 字节），请清除断点后重新上传",
                    cp.file_size, file_size
                ),
                format!(
                    "Local file size changed (checkpoint {} bytes, now {} bytes); clear the checkpoint and upload again",
                    cp.file_size, file_size
                )
            )));
        }
        if let Some(saved_mtime) = cp.local_mtime {
            if saved_mtime != local_mtime {
                return Err(crate::tr!(
                    "本地文件已修改（修改时间变化），请清除断点后重新上传",
                    "Local file was modified (modification time changed); clear the checkpoint and upload again"
                )
                .into());
            }
        }
    }

    let (initial_uploaded_bytes, initial_verified_bytes, initial_retry_count) = if should_resume {
        let cp = existing_checkpoint.as_ref().unwrap();
        let trusted = if cp.verified_bytes > 0 {
            cp.verified_bytes
        } else {
            cp.uploaded_bytes
        };
        (trusted, cp.verified_bytes, cp.retry_count)
    } else {
        (0, 0, 0)
    };

    let checkpoint = Arc::new(Mutex::new(UploadCheckpoint {
        // 续传沿用原来的断点文件；新任务用新的 id，不与任何已有断点共用文件。
        id: existing_checkpoint
            .as_ref()
            .filter(|_| should_resume)
            .map(|cp| cp.id.clone())
            .unwrap_or_else(storage::new_id),
        local_path: request.local_path.clone(),
        remote_path: existing_checkpoint
            .as_ref()
            .filter(|_| should_resume)
            .map(|cp| cp.remote_path.clone())
            .unwrap_or_else(|| resolved_remote_path.clone()),
        host: request.host.clone(),
        port: request.port,
        username: request.username.clone(),
        auth_kind,
        key_path: saved_key_path,
        file_size,
        local_mtime: Some(local_mtime),
        uploaded_bytes: initial_uploaded_bytes,
        verified_bytes: initial_verified_bytes,
        retry_count: initial_retry_count,
        failure_reason: None,
        status: CheckpointStatus::InProgress,
        // 新传输一律先写临时文件；续传旧断点时沿用它原来的方式（见 UploadCheckpoint::staged）。
        staged: existing_checkpoint
            .as_ref()
            .filter(|_| should_resume)
            .is_none_or(|cp| cp.staged),
        // 续传时沿用断点里的记录；新传输从 0 开始，传输函数会在开头置为 true。
        all_chunks_verified: existing_checkpoint
            .as_ref()
            .filter(|_| should_resume)
            .is_some_and(|cp| cp.all_chunks_verified),
        // 续传必须带上已完成的区间：并行传输的进度不是「开头连续的一段」，丢了它就会把没传的部分当成已传。
        done_ranges: existing_checkpoint
            .as_ref()
            .filter(|_| should_resume)
            .map(|cp| cp.done_ranges.clone())
            .unwrap_or_default(),
    }));

    // 不续传时，占着同一目标的旧断点由这次传输取代：删掉它的断点文件，它在服务器上的临时文件
    // 交给传输线程顺手清掉（两者是同一个路径，新传输本来也会从头覆盖）。
    // 放在所有可能失败的准备工作之后：中途报错返回的话，旧断点应当原样保留。
    let superseded = existing_checkpoint.as_ref().filter(|_| !should_resume);
    if let Some(old) = superseded {
        log::info!(
            "upload_checkpoint_superseded id={} target={} had_bytes={}",
            old.id,
            old.remote_path,
            old.uploaded_bytes
        );
        let _ = remove_checkpoint(&old.id);
    }
    let stale_remote_part = superseded
        .filter(|cp| cp.staged)
        .map(|cp| cp.remote_path.clone());
    save_checkpoint(&*checkpoint.lock().map_err(|e| e.to_string())?)?;

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let force_overwrite = Arc::new(AtomicBool::new(!should_resume));
    let strict_chunk_verify =
        Arc::new(AtomicBool::new(request.strict_chunk_verify.unwrap_or(true)));
    let abort_socket_holder = Arc::new(AbortHandles::default());
    state.cancel_flag = Some(cancel_flag.clone());
    state.abort_socket = Some(abort_socket_holder.clone());
    state.events = Some(events.clone());
    state.is_running = true;
    log::info!(
        "transfer_started direction=upload task_id={}",
        events.task_id
    );

    let config = ConnectionConfig {
        host: request.host.clone(),
        port: request.port,
        username: request.username.clone(),
        auth,
        jump,
    };

    let remote_path = resolved_remote_path;
    let local_path_string = request.local_path.clone();
    let checkpoint_for_thread = checkpoint.clone();
    let host_for_history = request.host.clone();
    let username_for_history = request.username.clone();
    let port_for_history = request.port;

    // 批量中的文件不逐个写历史、不逐个发通知：几百个文件会把历史挤满、把通知中心刷屏，
    // 整批结束时由前端统一记一条历史、发一条汇总通知。
    let report_per_file = !request.in_batch;
    let connections = request.connections.unwrap_or(DEFAULT_CONNECTIONS);
    thread::spawn(move || {
        // 最先声明、最后析构：线程以任何方式结束（含 panic）都会把运行状态复位。
        let _reset = ResetRuntimeOnExit::<UploadRuntime>::new(&app);
        activity::info(
            activity::Category::Transfer,
            crate::tr!(
                format!(
                    "开始上传 {} → {}:{}",
                    local_path_string, host_for_history, remote_path
                ),
                format!(
                    "Upload started {} → {}:{}",
                    local_path_string, host_for_history, remote_path
                )
            ),
        );
        let milestones = Arc::new(ProgressMilestones::new("上传", "Uploaded"));
        let heartbeat = Arc::new(ProgressHeartbeat::new(initial_uploaded_bytes));
        let stall_timeout = Duration::from_secs(TRANSFER_STALL_TIMEOUT_SECS);
        let stall_secs = TRANSFER_STALL_TIMEOUT_SECS;

        let watchdog = spawn_stall_watchdog(
            heartbeat.clone(),
            cancel_flag.clone(),
            abort_socket_holder.clone(),
            stall_timeout,
            {
                let app = app.clone();
                let events = events.clone();
                let checkpoint = checkpoint_for_thread.clone();
                move |stalled_bytes| {
                    let (total, retry_count) = checkpoint
                        .lock()
                        .map(|cp| (cp.file_size, cp.retry_count))
                        .unwrap_or((0, 0));
                    let _ = events.emit(&app,
                        "upload-progress",
                        UploadProgressEvent {
                            failure: None,
                            uploaded_bytes: stalled_bytes,
                            total_bytes: total,
                            status: "stalled".into(),
                            message: {
                                activity::warn(
                                    activity::Category::Network,
                                    crate::tr!(
                                        format!("超过 {stall_secs} 秒没有任何进度，主动断开并重连"),
                                        format!("No progress for {stall_secs} seconds, disconnecting to reconnect")
                                    ),
                                );
                                crate::tr!(
                                    format!("传输超过 {stall_secs} 秒无响应，正在中断并重连..."),
                                    format!("Transfer had no response for {stall_secs} seconds, reconnecting...")
                                )
                            },
                            retry_count,
                            verify_summary: None,
                            done_ranges: None,
                        },
                    );
                }
            },
        );

        let strict_chunk_verify_summary = strict_chunk_verify.clone();
        // 持有到本线程结束：包括断线后的无限重连等待，期间同样不该让电脑睡过去。
        let _sleep_guard = power::SleepGuard::acquire("upload");
        if let Some(stale) = stale_remote_part.as_deref() {
            staging_cleanup::remove_remote_staging(&config, stale);
        }
        let result = upload_with_resume(
            config,
            PathBuf::from(&local_path_string).as_path(),
            &remote_path,
            cancel_flag,
            force_overwrite,
            strict_chunk_verify,
            abort_socket_holder,
            checkpoint_for_thread.clone(),
            UploadCallbacks {
                on_progress: Box::new({
                    let app = app.clone();
                    let events = events.clone();
                    let heartbeat = heartbeat.clone();
                    let milestones = milestones.clone();
                    let checkpoint = checkpoint_for_thread.clone();
                    let throttle = ProgressThrottle::default();
                    move |uploaded, total, status, retry_count| {
                        sync_transfer_heartbeat(&heartbeat, uploaded, status);
                        milestones.observe(uploaded, total, status);
                        // 「完成」事件只由工作线程收尾时发一次（带校验摘要）。这里再发一次的话，
                        // 批量传输会把第二条算到下一个文件头上，传完后命令也会被触发两次。
                        if status == "completed" {
                            return;
                        }
                        // 心跳和里程碑日志每次都要更新（上面两行）；投递给界面的事件才需要节流。
                        if !throttle.should_emit(status) {
                            return;
                        }
                        let retry_hint = if retry_count > 0 {
                            crate::tr!(
                                format!(" · 重试 {retry_count} 次"),
                                format!(" · {retry_count} retries")
                            )
                        } else {
                            String::new()
                        };
                        let _ = events.emit(
                            &app,
                            "upload-progress",
                            UploadProgressEvent {
                                failure: None,
                                uploaded_bytes: uploaded,
                                total_bytes: total,
                                status: status.to_string(),
                                message: crate::tr!(
                                    format!("已上传 {uploaded} / {total} 字节{retry_hint}"),
                                    format!("Uploaded {uploaded} / {total} bytes{retry_hint}")
                                ),
                                retry_count,
                                verify_summary: None,
                                done_ranges: Some(
                                    checkpoint
                                        .lock()
                                        .map(|cp| cp.done_ranges.ranges().to_vec())
                                        .unwrap_or_default(),
                                ),
                            },
                        );
                    }
                }),
                on_retry: Box::new({
                    let app = app.clone();
                    let events = events.clone();
                    let checkpoint = checkpoint_for_thread.clone();
                    let heartbeat = heartbeat.clone();
                    move |retry_count, delay_ms, message| {
                        let (uploaded, total) = checkpoint
                            .lock()
                            .map(|cp| (cp.uploaded_bytes, cp.file_size))
                            .unwrap_or((0, 0));
                        sync_transfer_heartbeat(&heartbeat, uploaded, "retrying");
                        if let Ok(cp) = checkpoint.lock() {
                            let _ = save_checkpoint(&cp);
                        }
                        let retry_message = crate::tr!(
                            format!("{message}（第 {retry_count} 次重试）"),
                            format!("{message} (attempt {retry_count})")
                        );
                        activity::warn(activity::classify_failure(message), retry_message.clone());
                        let _ = events.emit(
                            &app,
                            "upload-retry",
                            UploadRetryEvent {
                                delay_ms,
                                message: retry_message.clone(),
                                retry_count,
                            },
                        );
                        let _ = events.emit(
                            &app,
                            "upload-progress",
                            UploadProgressEvent {
                                failure: None,
                                uploaded_bytes: uploaded,
                                total_bytes: total,
                                status: "retrying".into(),
                                message: retry_message,
                                retry_count,
                                verify_summary: None,
                                done_ranges: None,
                            },
                        );
                    }
                }),
                on_activity: Box::new({
                    let heartbeat = heartbeat.clone();
                    move || {
                        heartbeat.defer_next_check();
                    }
                }),
            },
            connections,
        );

        watchdog.stop();
        heartbeat.set_active(false);

        match result {
            Ok(verification) => {
                if let Ok(cp) = checkpoint_for_thread.lock() {
                    // 完成后断点不再需要；删不掉只是多留一个文件（列表会过滤掉已完成的），记一笔即可。
                    if let Err(error) = remove_checkpoint(&cp.id) {
                        log::warn!(
                            "upload_checkpoint_cleanup_failed id={} error={error}",
                            cp.id
                        );
                        let _ = save_checkpoint(&cp);
                    }
                    let retry_hint = if cp.retry_count > 0 {
                        crate::tr!(
                            format!("（共重试 {} 次）", cp.retry_count),
                            format!(" ({} retries in total)", cp.retry_count)
                        )
                    } else {
                        String::new()
                    };
                    let message = crate::tr!(
                        format!("上传完成{retry_hint}"),
                        format!("Upload complete{retry_hint}")
                    );
                    activity::success(
                        activity::Category::Verify,
                        completed_verify_summary(
                            strict_chunk_verify_summary.load(Ordering::Relaxed),
                            verification,
                        ),
                    );
                    activity::success(
                        activity::Category::Transfer,
                        format!("{message} · {}", activity::format_bytes(cp.file_size)),
                    );
                    if report_per_file {
                        record_upload_result(
                            &cp.local_path,
                            &cp.remote_path,
                            &host_for_history,
                            port_for_history,
                            &username_for_history,
                            cp.file_size,
                            "completed",
                            cp.retry_count,
                            Some(message.clone()),
                        );
                    }
                    if report_per_file {
                        send_desktop_notification(&app, "ResiliSSH", &message);
                    }
                    let _ = events.emit(
                        &app,
                        "upload-progress",
                        UploadProgressEvent {
                            failure: None,
                            uploaded_bytes: cp.file_size,
                            total_bytes: cp.file_size,
                            status: "completed".into(),
                            message,
                            retry_count: cp.retry_count,
                            verify_summary: Some(completed_verify_summary(
                                strict_chunk_verify_summary.load(Ordering::Relaxed),
                                verification,
                            )),
                            done_ranges: None,
                        },
                    );
                }
            }
            Err(UploadError::Cancelled) => {
                if let Ok(cp) = checkpoint_for_thread.lock() {
                    keep_checkpoint_if_resumable(&*cp, cp.uploaded_bytes);
                    let message = crate::tr!(
                        format!("上传已取消，可稍后继续（已重试 {} 次）", cp.retry_count),
                        format!(
                            "Upload cancelled, you can continue later ({} retries so far)",
                            cp.retry_count
                        )
                    );
                    activity::info(
                        activity::Category::Transfer,
                        crate::tr!(
                            format!(
                                "上传已取消，断点保存在 {} / {}",
                                activity::format_bytes(cp.verified_bytes),
                                activity::format_bytes(cp.file_size)
                            ),
                            format!(
                                "Upload cancelled, checkpoint saved at {} / {}",
                                activity::format_bytes(cp.verified_bytes),
                                activity::format_bytes(cp.file_size)
                            )
                        ),
                    );
                    if report_per_file {
                        record_upload_result(
                            &cp.local_path,
                            &cp.remote_path,
                            &host_for_history,
                            port_for_history,
                            &username_for_history,
                            cp.file_size,
                            "cancelled",
                            cp.retry_count,
                            Some(message.clone()),
                        );
                    }
                    let _ = events.emit(
                        &app,
                        "upload-progress",
                        UploadProgressEvent {
                            failure: None,
                            uploaded_bytes: cp.uploaded_bytes,
                            total_bytes: cp.file_size,
                            status: "cancelled".into(),
                            message,
                            retry_count: cp.retry_count,
                            verify_summary: None,
                            done_ranges: None,
                        },
                    );
                }
            }
            Err(err) => {
                if let Ok(mut cp) = checkpoint_for_thread.lock() {
                    cp.status = CheckpointStatus::Failed;
                    keep_checkpoint_if_resumable(&*cp, cp.uploaded_bytes);
                    let message = format_upload_failure(&err, &cp.remote_path, cp.retry_count);
                    let failure = err.failure();
                    log::warn!(
                        "transfer_failed task_id={} code={} retryable={}",
                        events.task_id,
                        failure.code,
                        failure.retryable
                    );
                    activity::error(activity::classify_failure(&message), message.clone());
                    if report_per_file {
                        record_upload_result(
                            &cp.local_path,
                            &cp.remote_path,
                            &host_for_history,
                            port_for_history,
                            &username_for_history,
                            cp.file_size,
                            "failed",
                            cp.retry_count,
                            Some(message.clone()),
                        );
                    }
                    if report_per_file {
                        send_desktop_notification(
                            &app,
                            crate::tr!("ResiliSSH 上传失败", "ResiliSSH Upload failed"),
                            &message,
                        );
                    }
                    let _ = events.emit(
                        &app,
                        "upload-progress",
                        UploadProgressEvent {
                            failure: Some(failure),
                            uploaded_bytes: cp.uploaded_bytes,
                            total_bytes: cp.file_size,
                            status: "failed".into(),
                            message,
                            retry_count: cp.retry_count,
                            verify_summary: None,
                            done_ranges: None,
                        },
                    );
                }
            }
        }
    });

    Ok(())
}

#[tauri::command]
fn cancel_download(
    app: AppHandle,
    runtime: State<'_, Mutex<DownloadRuntime>>,
) -> Result<(), String> {
    let state = runtime.lock().map_err(|e| e.to_string())?;
    if !state.is_running {
        return Err(crate::tr!("当前没有进行中的下载", "No download is in progress").into());
    }

    if let Some(flag) = &state.cancel_flag {
        flag.store(true, Ordering::Relaxed);
    }

    if let Some(aborts) = &state.abort_socket {
        aborts.abort_all();
    }

    let events = state.events.as_ref().ok_or("Missing transfer identity")?;
    let _ = events.emit(
        &app,
        "download-progress",
        DownloadProgressEvent {
            failure: None,
            downloaded_bytes: 0,
            total_bytes: 0,
            status: "cancelling".into(),
            message: crate::tr!(
                "正在取消，正在中断连接...",
                "Cancelling, closing the connection..."
            )
            .into(),
            retry_count: 0,
            verify_summary: None,
            done_ranges: None,
        },
    );

    Ok(())
}

#[tauri::command(async)]
fn start_download(
    app: AppHandle,
    runtime: State<'_, Mutex<DownloadRuntime>>,
    request: StartDownloadRequest,
) -> Result<(), CommandError> {
    let events = TaskEvents::new(request.task_id.clone())?;
    // 与上传一样全程持锁：从「检查是否在运行」到「写断点、登记工作线程」之间只有本地磁盘操作
    // （联网核对已挪到传输线程里），不会卡住关窗检查和取消。中途放锁的话，两次并发的开始请求里
    // 后到的那个会在锁外清掉先到者刚写好的断点，然后才被拒绝。
    let mut state = runtime.lock().map_err(|e| e.to_string())?;
    if app.state::<CloseGate>().requested.load(Ordering::Relaxed) {
        return Err(crate::tr!(
            "应用正在关闭，不能启动新任务",
            "The app is closing; new tasks cannot start"
        )
        .into());
    }
    if state.is_running {
        return Err(crate::tr!("已有下载任务在进行中", "A download is already in progress").into());
    }

    if request.remote_path.trim().is_empty() {
        return Err(crate::tr!("请填写远端文件路径", "Please enter a remote file path").into());
    }
    if request.local_path.trim().is_empty() {
        return Err(crate::tr!("请填写本地保存路径", "Please enter a local save path").into());
    }

    let remote_path = request.remote_path.trim().to_string();
    let file_name = remote_file_name(&remote_path).map_err(CommandError::from)?;
    let resolved_local_path =
        resolve_local_path(&request.local_path, &file_name).map_err(CommandError::from)?;

    let saved_key_path = request.key_path.clone();
    let auth = build_auth(&ConnectionRequest {
        host: request.host.clone(),
        port: request.port,
        username: request.username.clone(),
        auth_type: request.auth_type.clone(),
        password: request.password.clone(),
        key_path: request.key_path.clone(),
        key_passphrase: request.key_passphrase.clone(),
        jump: request.jump.clone(),
    })?;

    // 所有可能失败的准备工作都必须在写断点、置 is_running 之前完成：之后再出错的话
    // 没有工作线程来复位状态，此后每次开始都会报「已有任务在进行中」。
    let jump = build_jump_config(request.jump.as_deref())?;
    let auth_kind = match &auth {
        AuthMethod::Password(_) => AuthKind::Password,
        AuthMethod::PrivateKey { .. } => AuthKind::PrivateKey,
    };

    // 与上传对称：找的是「占着同一个本地保存位置」的断点（它们共用同一个临时文件），
    // 能续传就接着传，否则由这次下载取代；其他位置的断点不受影响。
    let existing_checkpoint = list_download_checkpoints().into_iter().find(|cp| {
        path_matches_checkpoint(
            &cp.local_path,
            &resolved_local_path,
            &request.local_path,
            file_name_of(&remote_path),
        )
    });
    let user_force_overwrite = request.force_overwrite.unwrap_or(false);
    let mut should_resume = existing_checkpoint.as_ref().is_some_and(|cp| {
        let trusted = if cp.verified_bytes > 0 {
            cp.verified_bytes
        } else {
            cp.downloaded_bytes
        };
        path_matches_checkpoint(
            &cp.local_path,
            &resolved_local_path,
            &request.local_path,
            file_name_of(&remote_path),
        ) && cp.remote_path.trim() == remote_path
            && cp.host == request.host
            && cp.port == request.port
            && cp.username == request.username
            && can_resume_from(trusted, cp.file_size, cp.failure_reason.as_deref())
            && matches!(
                cp.status,
                CheckpointStatus::InProgress | CheckpointStatus::Failed
            )
    });

    if user_force_overwrite {
        should_resume = false;
    }

    // 「远端文件是否还是断点记录的那一个」由传输线程在每次连接后核对（见 sftp::download 的 remote_changed）：
    // 放在这里的话要同步连一次服务器，弱网下一次握手超时就直接报错，绕过了无限重试。

    let (initial_downloaded_bytes, initial_verified_bytes, initial_retry_count) = if should_resume {
        let cp = existing_checkpoint.as_ref().unwrap();
        let trusted = if cp.verified_bytes > 0 {
            cp.verified_bytes
        } else {
            cp.downloaded_bytes
        };
        (trusted, cp.verified_bytes, cp.retry_count)
    } else {
        (0, 0, 0)
    };

    let checkpoint = Arc::new(Mutex::new(DownloadCheckpoint {
        // 续传沿用原来的断点文件；新任务用新的 id，不与任何已有断点共用文件。
        id: existing_checkpoint
            .as_ref()
            .filter(|_| should_resume)
            .map(|cp| cp.id.clone())
            .unwrap_or_else(storage::new_id),
        local_path: existing_checkpoint
            .as_ref()
            .filter(|_| should_resume)
            .map(|cp| cp.local_path.clone())
            .unwrap_or_else(|| resolved_local_path.clone()),
        remote_path: existing_checkpoint
            .as_ref()
            .filter(|_| should_resume)
            .map(|cp| cp.remote_path.clone())
            .unwrap_or_else(|| remote_path.clone()),
        host: request.host.clone(),
        port: request.port,
        username: request.username.clone(),
        auth_kind,
        key_path: saved_key_path,
        file_size: existing_checkpoint
            .as_ref()
            .filter(|_| should_resume)
            .map(|cp| cp.file_size)
            .unwrap_or(0),
        remote_mtime: existing_checkpoint
            .as_ref()
            .filter(|_| should_resume)
            .and_then(|cp| cp.remote_mtime),
        downloaded_bytes: initial_downloaded_bytes,
        verified_bytes: initial_verified_bytes,
        retry_count: initial_retry_count,
        failure_reason: None,
        status: CheckpointStatus::InProgress,
        // 与上传对称：新下载先写临时文件；续传旧断点时沿用它原来的方式。
        staged: existing_checkpoint
            .as_ref()
            .filter(|_| should_resume)
            .is_none_or(|cp| cp.staged),
        // 续传时沿用断点里的记录；新传输从 0 开始，传输函数会在开头置为 true。
        all_chunks_verified: existing_checkpoint
            .as_ref()
            .filter(|_| should_resume)
            .is_some_and(|cp| cp.all_chunks_verified),
        // 续传必须带上已完成的区间：并行传输的进度不是「开头连续的一段」，丢了它就会把没传的部分当成已传。
        done_ranges: existing_checkpoint
            .as_ref()
            .filter(|_| should_resume)
            .map(|cp| cp.done_ranges.clone())
            .unwrap_or_default(),
    }));

    // 不续传时，占着同一保存位置的旧断点由这次下载取代：删掉它的断点文件和本地临时文件。
    if let Some(old) = existing_checkpoint.as_ref().filter(|_| !should_resume) {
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
    save_download_checkpoint(&*checkpoint.lock().map_err(|e| e.to_string())?)?;

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let force_overwrite = Arc::new(AtomicBool::new(!should_resume));
    let strict_chunk_verify =
        Arc::new(AtomicBool::new(request.strict_chunk_verify.unwrap_or(true)));
    let abort_socket_holder = Arc::new(AbortHandles::default());
    state.cancel_flag = Some(cancel_flag.clone());
    state.abort_socket = Some(abort_socket_holder.clone());
    state.events = Some(events.clone());
    state.is_running = true;
    log::info!(
        "transfer_started direction=download task_id={}",
        events.task_id
    );

    let config = ConnectionConfig {
        host: request.host.clone(),
        port: request.port,
        username: request.username.clone(),
        auth,
        jump,
    };

    let local_path_string = request.local_path.clone();
    let checkpoint_for_thread = checkpoint.clone();
    let host_for_history = request.host.clone();
    let username_for_history = request.username.clone();
    let port_for_history = request.port;

    // 批量中的文件不逐个写历史、不逐个发通知：几百个文件会把历史挤满、把通知中心刷屏，
    // 整批结束时由前端统一记一条历史、发一条汇总通知。
    let report_per_file = !request.in_batch;
    let connections = request.connections.unwrap_or(DEFAULT_CONNECTIONS);
    thread::spawn(move || {
        // 最先声明、最后析构：线程以任何方式结束（含 panic）都会把运行状态复位。
        let _reset = ResetRuntimeOnExit::<DownloadRuntime>::new(&app);
        activity::info(
            activity::Category::Transfer,
            crate::tr!(
                format!(
                    "开始下载 {}:{} → {}",
                    host_for_history, remote_path, local_path_string
                ),
                format!(
                    "Download started {}:{} → {}",
                    host_for_history, remote_path, local_path_string
                )
            ),
        );
        let milestones = Arc::new(ProgressMilestones::new("下载", "Downloaded"));
        let heartbeat = Arc::new(ProgressHeartbeat::new(initial_downloaded_bytes));
        let stall_timeout = Duration::from_secs(TRANSFER_STALL_TIMEOUT_SECS);
        let stall_secs = TRANSFER_STALL_TIMEOUT_SECS;

        let watchdog = spawn_stall_watchdog(
            heartbeat.clone(),
            cancel_flag.clone(),
            abort_socket_holder.clone(),
            stall_timeout,
            {
                let app = app.clone();
                let events = events.clone();
                let checkpoint = checkpoint_for_thread.clone();
                move |stalled_bytes| {
                    let (total, retry_count) = checkpoint
                        .lock()
                        .map(|cp| (cp.file_size, cp.retry_count))
                        .unwrap_or((0, 0));
                    let _ = events.emit(&app,
                        "download-progress",
                        DownloadProgressEvent {
                            failure: None,
                            downloaded_bytes: stalled_bytes,
                            total_bytes: total,
                            status: "stalled".into(),
                            message: {
                                activity::warn(
                                    activity::Category::Network,
                                    crate::tr!(
                                        format!("超过 {stall_secs} 秒没有任何进度，主动断开并重连"),
                                        format!("No progress for {stall_secs} seconds, disconnecting to reconnect")
                                    ),
                                );
                                crate::tr!(
                                    format!("传输超过 {stall_secs} 秒无响应，正在中断并重连..."),
                                    format!("Transfer had no response for {stall_secs} seconds, reconnecting...")
                                )
                            },
                            retry_count,
                            verify_summary: None,
                            done_ranges: None,
                        },
                    );
                }
            },
        );

        let strict_chunk_verify_summary = strict_chunk_verify.clone();
        let _sleep_guard = power::SleepGuard::acquire("download");
        let result = download_with_resume(
            config,
            &remote_path,
            &local_path_string,
            cancel_flag,
            force_overwrite,
            strict_chunk_verify,
            abort_socket_holder,
            checkpoint_for_thread.clone(),
            DownloadCallbacks {
                on_progress: Box::new({
                    let app = app.clone();
                    let events = events.clone();
                    let heartbeat = heartbeat.clone();
                    let milestones = milestones.clone();
                    let checkpoint = checkpoint_for_thread.clone();
                    let throttle = ProgressThrottle::default();
                    move |downloaded, total, status, retry_count| {
                        sync_transfer_heartbeat(&heartbeat, downloaded, status);
                        milestones.observe(downloaded, total, status);
                        // 「完成」事件只由工作线程收尾时发一次（带校验摘要）。这里再发一次的话，
                        // 批量传输会把第二条算到下一个文件头上，传完后命令也会被触发两次。
                        if status == "completed" {
                            return;
                        }
                        // 心跳和里程碑日志每次都要更新（上面两行）；投递给界面的事件才需要节流。
                        if !throttle.should_emit(status) {
                            return;
                        }
                        let retry_hint = if retry_count > 0 {
                            crate::tr!(
                                format!(" · 重试 {retry_count} 次"),
                                format!(" · {retry_count} retries")
                            )
                        } else {
                            String::new()
                        };
                        let _ = events.emit(
                            &app,
                            "download-progress",
                            DownloadProgressEvent {
                                failure: None,
                                downloaded_bytes: downloaded,
                                total_bytes: total,
                                status: status.to_string(),
                                message: crate::tr!(
                                    format!("已下载 {downloaded} / {total} 字节{retry_hint}"),
                                    format!("Downloaded {downloaded} / {total} bytes{retry_hint}")
                                ),
                                retry_count,
                                verify_summary: None,
                                done_ranges: Some(
                                    checkpoint
                                        .lock()
                                        .map(|cp| cp.done_ranges.ranges().to_vec())
                                        .unwrap_or_default(),
                                ),
                            },
                        );
                    }
                }),
                on_retry: Box::new({
                    let app = app.clone();
                    let events = events.clone();
                    let checkpoint = checkpoint_for_thread.clone();
                    let heartbeat = heartbeat.clone();
                    move |retry_count, delay_ms, message| {
                        let (downloaded, total) = checkpoint
                            .lock()
                            .map(|cp| (cp.downloaded_bytes, cp.file_size))
                            .unwrap_or((0, 0));
                        sync_transfer_heartbeat(&heartbeat, downloaded, "retrying");
                        if let Ok(cp) = checkpoint.lock() {
                            let _ = save_download_checkpoint(&cp);
                        }
                        let retry_message = crate::tr!(
                            format!("{message}（第 {retry_count} 次重试）"),
                            format!("{message} (attempt {retry_count})")
                        );
                        activity::warn(activity::classify_failure(message), retry_message.clone());
                        let _ = events.emit(
                            &app,
                            "download-retry",
                            DownloadRetryEvent {
                                delay_ms,
                                message: retry_message.clone(),
                                retry_count,
                            },
                        );
                        let _ = events.emit(
                            &app,
                            "download-progress",
                            DownloadProgressEvent {
                                failure: None,
                                downloaded_bytes: downloaded,
                                total_bytes: total,
                                status: "retrying".into(),
                                message: retry_message,
                                retry_count,
                                verify_summary: None,
                                done_ranges: None,
                            },
                        );
                    }
                }),
                on_activity: Box::new({
                    let heartbeat = heartbeat.clone();
                    move || {
                        heartbeat.defer_next_check();
                    }
                }),
            },
            connections,
        );

        watchdog.stop();
        heartbeat.set_active(false);

        match result {
            Ok(verification) => {
                if let Ok(cp) = checkpoint_for_thread.lock() {
                    if let Err(error) = remove_download_checkpoint(&cp.id) {
                        log::warn!(
                            "download_checkpoint_cleanup_failed id={} error={error}",
                            cp.id
                        );
                        let _ = save_download_checkpoint(&cp);
                    }
                    let retry_hint = if cp.retry_count > 0 {
                        crate::tr!(
                            format!("（共重试 {} 次）", cp.retry_count),
                            format!(" ({} retries in total)", cp.retry_count)
                        )
                    } else {
                        String::new()
                    };
                    let message = crate::tr!(
                        format!("下载完成{retry_hint}"),
                        format!("Download complete{retry_hint}")
                    );
                    activity::success(
                        activity::Category::Verify,
                        completed_verify_summary(
                            strict_chunk_verify_summary.load(Ordering::Relaxed),
                            verification,
                        ),
                    );
                    activity::success(
                        activity::Category::Transfer,
                        format!("{message} · {}", activity::format_bytes(cp.file_size)),
                    );
                    if report_per_file {
                        record_download_result(
                            &cp.local_path,
                            &cp.remote_path,
                            &host_for_history,
                            port_for_history,
                            &username_for_history,
                            cp.file_size,
                            "completed",
                            cp.retry_count,
                            Some(message.clone()),
                        );
                    }
                    if report_per_file {
                        send_desktop_notification(&app, "ResiliSSH", &message);
                    }
                    let _ = events.emit(
                        &app,
                        "download-progress",
                        DownloadProgressEvent {
                            failure: None,
                            downloaded_bytes: cp.file_size,
                            total_bytes: cp.file_size,
                            status: "completed".into(),
                            message,
                            retry_count: cp.retry_count,
                            verify_summary: Some(completed_verify_summary(
                                strict_chunk_verify_summary.load(Ordering::Relaxed),
                                verification,
                            )),
                            done_ranges: None,
                        },
                    );
                }
            }
            Err(DownloadError::Cancelled) => {
                if let Ok(cp) = checkpoint_for_thread.lock() {
                    keep_checkpoint_if_resumable(&*cp, cp.downloaded_bytes);
                    let message = crate::tr!(
                        format!("下载已取消，可稍后继续（已重试 {} 次）", cp.retry_count),
                        format!(
                            "Download cancelled, you can continue later ({} retries so far)",
                            cp.retry_count
                        )
                    );
                    activity::info(
                        activity::Category::Transfer,
                        crate::tr!(
                            format!(
                                "下载已取消，断点保存在 {} / {}",
                                activity::format_bytes(cp.verified_bytes),
                                activity::format_bytes(cp.file_size)
                            ),
                            format!(
                                "Download cancelled, checkpoint saved at {} / {}",
                                activity::format_bytes(cp.verified_bytes),
                                activity::format_bytes(cp.file_size)
                            )
                        ),
                    );
                    if report_per_file {
                        record_download_result(
                            &cp.local_path,
                            &cp.remote_path,
                            &host_for_history,
                            port_for_history,
                            &username_for_history,
                            cp.file_size,
                            "cancelled",
                            cp.retry_count,
                            Some(message.clone()),
                        );
                    }
                    let _ = events.emit(
                        &app,
                        "download-progress",
                        DownloadProgressEvent {
                            failure: None,
                            downloaded_bytes: cp.downloaded_bytes,
                            total_bytes: cp.file_size,
                            status: "cancelled".into(),
                            message,
                            retry_count: cp.retry_count,
                            verify_summary: None,
                            done_ranges: None,
                        },
                    );
                }
            }
            Err(err) => {
                if let Ok(mut cp) = checkpoint_for_thread.lock() {
                    cp.status = CheckpointStatus::Failed;
                    keep_checkpoint_if_resumable(&*cp, cp.downloaded_bytes);
                    let message = format_download_failure(&err, &cp.remote_path, cp.retry_count);
                    let failure = err.failure();
                    log::warn!(
                        "transfer_failed task_id={} code={} retryable={}",
                        events.task_id,
                        failure.code,
                        failure.retryable
                    );
                    activity::error(activity::classify_failure(&message), message.clone());
                    if report_per_file {
                        record_download_result(
                            &cp.local_path,
                            &cp.remote_path,
                            &host_for_history,
                            port_for_history,
                            &username_for_history,
                            cp.file_size,
                            "failed",
                            cp.retry_count,
                            Some(message.clone()),
                        );
                    }
                    if report_per_file {
                        send_desktop_notification(
                            &app,
                            crate::tr!("ResiliSSH 下载失败", "ResiliSSH Download failed"),
                            &message,
                        );
                    }
                    let _ = events.emit(
                        &app,
                        "download-progress",
                        DownloadProgressEvent {
                            failure: Some(failure),
                            downloaded_bytes: cp.downloaded_bytes,
                            total_bytes: cp.file_size,
                            status: "failed".into(),
                            message,
                            retry_count: cp.retry_count,
                            verify_summary: None,
                            done_ranges: None,
                        },
                    );
                }
            }
        }
    });

    Ok(())
}

/// 把进度折算成里程碑写进活动日志：每 10% 一条，不逐块刷屏；
/// 首个进度（续传起点）只作为基准，不会一口气补记之前已完成的里程碑。
struct ProgressMilestones {
    /// 中英文动词分开存：里程碑在传输过程中逐条生成，需按生成时刻的界面语言取用。
    verb_zh: &'static str,
    verb_en: &'static str,
    last_decile: AtomicU64,
    verifying_logged: AtomicBool,
}

/// 尚未收到首个进度时的哨兵值。
const MILESTONE_UNSET: u64 = u64::MAX;
const MILESTONE_STEPS: u64 = 10;

impl ProgressMilestones {
    fn new(verb_zh: &'static str, verb_en: &'static str) -> Self {
        Self {
            verb_zh,
            verb_en,
            last_decile: AtomicU64::new(MILESTONE_UNSET),
            verifying_logged: AtomicBool::new(false),
        }
    }

    fn observe(&self, transferred: u64, total: u64, status: &str) {
        if status == "verifying" {
            if !self.verifying_logged.swap(true, Ordering::Relaxed) {
                activity::info(
                    activity::Category::Verify,
                    crate::tr!(
                        "数据已全部传完，开始全文件 SHA-256 校验",
                        "All data transferred, starting full-file SHA-256 verification"
                    ),
                );
            }
            return;
        }
        if total == 0 {
            return;
        }
        let decile = transferred.saturating_mul(MILESTONE_STEPS) / total;
        let prev = self.last_decile.load(Ordering::Relaxed);
        if prev == MILESTONE_UNSET {
            self.last_decile.store(decile, Ordering::Relaxed);
            return;
        }
        if decile > prev && decile < MILESTONE_STEPS {
            self.last_decile.store(decile, Ordering::Relaxed);
            activity::info(
                activity::Category::Transfer,
                crate::tr!(
                    format!(
                        "已{} {}%（{} / {}）",
                        self.verb_zh,
                        decile * MILESTONE_STEPS,
                        activity::format_bytes(transferred),
                        activity::format_bytes(total)
                    ),
                    format!(
                        "{} {}% ({} / {})",
                        self.verb_en,
                        decile * MILESTONE_STEPS,
                        activity::format_bytes(transferred),
                        activity::format_bytes(total)
                    )
                ),
            );
        }
    }
}

/// 单个日志文件上限与保留份数：弱网长时间重试会持续写日志，必须有界，
/// 又要保留足够历史让用户事后能把一次失败的完整重试过程发出来排查。
const LOG_MAX_FILE_BYTES: u128 = 5 * 1024 * 1024;
const LOG_KEEP_FILES: usize = 3;

/// 不注册 logger 时 `log::` 宏全部是空操作——哈希不一致、卡住检测、重试原因都会丢失。
/// 日志写到 ~/Library/Logs/com.resiliss.desktop/，开发时同时输出到终端。
fn log_plugin<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    tauri_plugin_log::Builder::new()
        .level(log::LevelFilter::Info)
        .max_file_size(LOG_MAX_FILE_BYTES)
        .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepSome(LOG_KEEP_FILES))
        .timezone_strategy(tauri_plugin_log::TimezoneStrategy::UseLocal)
        .build()
}

pub fn run() {
    tauri::Builder::default()
        .plugin(log_plugin())
        .setup(|app| {
            activity::init(app.handle().clone());
            Ok(())
        })
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .manage(Mutex::new(UploadRuntime::default()))
        .manage(Mutex::new(DownloadRuntime::default()))
        .manage(CloseGate::default())
        .manage(Mutex::new(CommandRuntime::default()))
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let gate = window.state::<CloseGate>();
                if should_block_app_close(&gate) {
                    api.prevent_close();
                    let _ = window.emit("transfer-close-requested", ());
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            saved_batch::save_batch,
            saved_batch::load_batch,
            saved_batch::clear_batch,
            list_hosts,
            get_host,
            list_saved_checkpoints,
            clear_saved_checkpoint,
            clear_saved_download_checkpoint,
            list_saved_profiles,
            get_profile_secrets,
            set_language,
            expand_local_paths,
            remote_commands::expand_remote_paths,
            remote_commands::remote_paths_exist,
            record_batch_history,
            notify_batch_result,
            reveal_app_location,
            local_paths_exist,
            local_file_digests,
            save_text_file,
            list_activity_log,
            clear_activity_log,
            update_connection_profile_extras,
            run_remote_command,
            cancel_remote_command,
            save_connection_profile,
            delete_connection_profile,
            list_upload_history,
            probe_remote_upload,
            probe_remote_download,
            remote_commands::list_remote_dir,
            remote_commands::create_remote_dir,
            test_connection,
            check_host_key,
            trust_host_key,
            start_upload,
            start_download,
            cancel_upload,
            cancel_download,
            get_transfer_running,
            prepare_app_close,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_is_delegated_even_between_backend_tasks() {
        let gate = CloseGate::default();
        assert!(
            should_block_app_close(&gate),
            "frontend may still own a queue or draft"
        );
        gate.requested.store(true, Ordering::Relaxed);
        assert!(
            should_block_app_close(&gate),
            "requesting cancellation is not completion"
        );
        gate.approved.store(true, Ordering::Relaxed);
        assert!(!should_block_app_close(&gate));
    }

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
        // 同一文件改传到上级目录：不是同一个目标。
        assert!(!path_matches_checkpoint(
            "/data/sub/a.jar",
            "/data/a.jar",
            "/data/",
            "a.jar"
        ));
    }
}
