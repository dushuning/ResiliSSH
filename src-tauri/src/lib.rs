//! 图形界面这一层：窗口、命令转发、把引擎的进度和结果变成发给界面的事件。
//! 传输引擎、断点、预检、已保存的服务器等全部逻辑在核心库 `resiliss-core` 里，这里不实现业务规则。

mod task_events;

use resiliss_core::connection::{
    build_connection_config, build_jump_config, ConnectionRequest, HostKeyRequest,
    TrustHostKeyRequest,
};
use resiliss_core::probe::{
    ProbeDownloadRequest, ProbeUploadRequest, RemoteDownloadProbe, RemoteUploadProbe,
};
use resiliss_core::remote_browse::{
    CreateRemoteDirRequest, ListRemoteDirRequest, RemotePathsRequest,
};
use resiliss_core::report::{
    completed_verify_summary, format_download_failure, format_upload_failure,
    report_skipped_entries, ProgressMilestones,
};
use resiliss_core::resume::{
    can_resume_from, discard_download_checkpoint, discard_upload_checkpoint, file_name_of,
    keep_checkpoint_if_resumable, path_matches_checkpoint, ClearCheckpointOutcome,
    SavedCheckpoints,
};
use resiliss_core::saved_batch::SavedBatch;
use resiliss_core::{
    activity, checkpoint, command_error, download_checkpoint, history, i18n, local_files, power,
    probe, profiles, remote_browse, saved_batch, sftp, ssh_config, staging_cleanup, stall, storage,
    tr,
};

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
    abort_socket, download_with_resume, inspect_host_key, local_sha256, open_handshake,
    remote_file_name, resolve_local_path, run_remote_command as run_sftp_remote_command,
    test_connection as test_sftp_connection, upload_with_resume, AbortHandles, AuthMethod,
    CommandContext, CommandOutcome, DownloadCallbacks, DownloadError, HostKeyInfo,
    RemoteDirListing, UploadCallbacks, UploadError, DEFAULT_CONNECTIONS,
};

use serde::{Deserialize, Serialize};
use ssh_config::{list_ssh_hosts, resolve_host, SshHostEntry};
use stall::{spawn_stall_watchdog, ProgressHeartbeat};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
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

#[derive(Debug, Deserialize)]
struct StartUploadRequest {
    task_id: String,
    /// 连接参数在 JSON 里与本结构的字段平铺在一起，定义只有 ConnectionRequest 一份。
    #[serde(flatten)]
    connection: ConnectionRequest,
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
    /// 连接参数在 JSON 里与本结构的字段平铺在一起，定义只有 ConnectionRequest 一份。
    #[serde(flatten)]
    connection: ConnectionRequest,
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

fn send_desktop_notification(app: &AppHandle, title: &str, body: &str) {
    let _ = app.notification().builder().title(title).body(body).show();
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
            return Err(tr!(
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
        return Err(tr!(
            "上传进行中，请先取消再清除断点",
            "An upload is in progress; cancel it before clearing the checkpoint"
        )
        .into());
    }
    discard_upload_checkpoint(request, &id)
}

/// 清除下载断点，并删掉本地的临时文件（已无法续传）。
#[tauri::command(async)]
fn clear_saved_download_checkpoint(
    runtime: State<'_, Mutex<DownloadRuntime>>,
    id: String,
) -> Result<(), String> {
    // 理由同 clear_saved_checkpoint：不能删掉传输线程正在写的临时文件。
    if runtime.lock().map_err(|e| e.to_string())?.is_running {
        return Err(tr!(
            "下载进行中，请先取消再清除断点",
            "A download is in progress; cancel it before clearing the checkpoint"
        )
        .into());
    }
    discard_download_checkpoint(&id)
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
        return Err(tr!("命令为空", "Command is empty").into());
    }
    let config = build_connection_config(&request.connection)?;
    let cancel = Arc::new(AtomicBool::new(false));
    let abort_socket = Arc::new(Mutex::new(None));
    {
        let mut state = runtime.lock().map_err(|e| e.to_string())?;
        if app.state::<CloseGate>().requested.load(Ordering::Relaxed) {
            return Err(tr!(
                "应用正在关闭，不能启动新任务",
                "The app is closing; new tasks cannot start"
            )
            .into());
        }
        if state.cancel_flag.is_some() {
            return Err(tr!("已有命令在执行", "A command is already running").into());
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
            tr!(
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
        .map_err(|e| tr!(format!("保存失败：{e}"), format!("Could not save: {e}")))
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

#[tauri::command(async)]
fn test_connection(request: ConnectionRequest) -> Result<String, CommandError> {
    let config = build_connection_config(&request)?;
    test_sftp_connection(&config).map_err(CommandError::from)
}

/// 前端在任何需要认证的连接前先调这个：未知主机时拿到指纹弹窗让用户确认，
/// 而不是等连接失败后再从错误字符串里解析。async 是为了握手期间不阻塞 UI 线程。
#[tauri::command(async)]
fn check_host_key(request: HostKeyRequest) -> Result<HostKeyInfo, CommandError> {
    let host = request.host.trim();
    if host.is_empty() {
        return Err(tr!("请填写主机", "Please enter a host").into());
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
        return Err(tr!("当前没有进行中的上传", "No upload is in progress").into());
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
            message: tr!(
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
        return Err(tr!(
            "应用正在关闭，不能启动新任务",
            "The app is closing; new tasks cannot start"
        )
        .into());
    }
    if state.is_running {
        return Err(tr!("已有上传任务在进行中", "An upload is already in progress").into());
    }

    let local_path = PathBuf::from(&request.local_path);
    if !local_path.is_file() {
        return Err(tr!("本地文件不存在", "Local file does not exist").into());
    }

    if request.remote_path.trim().is_empty() {
        return Err(tr!("请填写远端路径", "Please enter a remote path").into());
    }

    let resolved_remote_path =
        sftp::resolve_remote_path(&request.remote_path, &local_path).map_err(|e| e.to_string())?;

    let saved_key_path = request.connection.key_path.clone();
    // 统一入口：校验主机与用户名、解析认证方式、展开跳板机链并检查层数。
    let config = build_connection_config(&request.connection)?;

    // 所有可能失败的准备工作都必须在写断点、置 is_running 之前完成：之后再出错的话
    // 没有工作线程来复位状态，此后每次开始都会报「已有任务在进行中」。
    let auth_kind = match &config.auth {
        AuthMethod::Password(_) => AuthKind::Password,
        AuthMethod::PrivateKey { .. } => AuthKind::PrivateKey,
    };

    let (file_size, local_mtime) = file_fingerprint(&local_path)?;

    // 每个任务一份断点。这里找的是「占着同一个目标位置」的那一份：目标相同就共用同一个临时文件，
    // 能续传就接着它传，不能续传（换了源文件、强制重传、上次校验失败）就由这次传输取代它。
    // 其他目标的断点一概不碰——以前只有一份断点时，传别的文件会把暂停中的大文件进度冲掉。
    let existing_checkpoint = list_checkpoints().into_iter().find(|cp| {
        cp.host == request.connection.host
            && cp.port == request.connection.port
            && cp.username == request.connection.username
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
            && cp.host == request.connection.host
            && cp.port == request.connection.port
            && cp.username == request.connection.username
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
            return Err(CommandError::from(UploadError::LocalFileChanged).with_message(tr!(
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
                return Err(tr!(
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
        host: request.connection.host.clone(),
        port: request.connection.port,
        username: request.connection.username.clone(),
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

    let remote_path = resolved_remote_path;
    let local_path_string = request.local_path.clone();
    let checkpoint_for_thread = checkpoint.clone();
    let host_for_history = request.connection.host.clone();
    let username_for_history = request.connection.username.clone();
    let port_for_history = request.connection.port;

    // 批量中的文件不逐个写历史、不逐个发通知：几百个文件会把历史挤满、把通知中心刷屏，
    // 整批结束时由前端统一记一条历史、发一条汇总通知。
    let report_per_file = !request.in_batch;
    let connections = request.connections.unwrap_or(DEFAULT_CONNECTIONS);
    thread::spawn(move || {
        // 最先声明、最后析构：线程以任何方式结束（含 panic）都会把运行状态复位。
        let _reset = ResetRuntimeOnExit::<UploadRuntime>::new(&app);
        activity::info(
            activity::Category::Transfer,
            tr!(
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
                                    tr!(
                                        format!("超过 {stall_secs} 秒没有任何进度，主动断开并重连"),
                                        format!("No progress for {stall_secs} seconds, disconnecting to reconnect")
                                    ),
                                );
                                tr!(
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
                            tr!(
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
                                message: tr!(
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
                        let retry_message = tr!(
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
                        tr!(
                            format!("（共重试 {} 次）", cp.retry_count),
                            format!(" ({} retries in total)", cp.retry_count)
                        )
                    } else {
                        String::new()
                    };
                    let message = tr!(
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
                    let message = tr!(
                        format!("上传已取消，可稍后继续（已重试 {} 次）", cp.retry_count),
                        format!(
                            "Upload cancelled, you can continue later ({} retries so far)",
                            cp.retry_count
                        )
                    );
                    activity::info(
                        activity::Category::Transfer,
                        tr!(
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
                            tr!("ResiliSSH 上传失败", "ResiliSSH Upload failed"),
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
        return Err(tr!("当前没有进行中的下载", "No download is in progress").into());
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
            message: tr!(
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
        return Err(tr!(
            "应用正在关闭，不能启动新任务",
            "The app is closing; new tasks cannot start"
        )
        .into());
    }
    if state.is_running {
        return Err(tr!("已有下载任务在进行中", "A download is already in progress").into());
    }

    if request.remote_path.trim().is_empty() {
        return Err(tr!("请填写远端文件路径", "Please enter a remote file path").into());
    }
    if request.local_path.trim().is_empty() {
        return Err(tr!("请填写本地保存路径", "Please enter a local save path").into());
    }

    let remote_path = request.remote_path.trim().to_string();
    let file_name = remote_file_name(&remote_path).map_err(CommandError::from)?;
    let resolved_local_path =
        resolve_local_path(&request.local_path, &file_name).map_err(CommandError::from)?;

    let saved_key_path = request.connection.key_path.clone();
    // 统一入口：校验主机与用户名、解析认证方式、展开跳板机链并检查层数。
    let config = build_connection_config(&request.connection)?;

    // 所有可能失败的准备工作都必须在写断点、置 is_running 之前完成：之后再出错的话
    // 没有工作线程来复位状态，此后每次开始都会报「已有任务在进行中」。
    let auth_kind = match &config.auth {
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
            && cp.host == request.connection.host
            && cp.port == request.connection.port
            && cp.username == request.connection.username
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
        host: request.connection.host.clone(),
        port: request.connection.port,
        username: request.connection.username.clone(),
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

    let local_path_string = request.local_path.clone();
    let checkpoint_for_thread = checkpoint.clone();
    let host_for_history = request.connection.host.clone();
    let username_for_history = request.connection.username.clone();
    let port_for_history = request.connection.port;

    // 批量中的文件不逐个写历史、不逐个发通知：几百个文件会把历史挤满、把通知中心刷屏，
    // 整批结束时由前端统一记一条历史、发一条汇总通知。
    let report_per_file = !request.in_batch;
    let connections = request.connections.unwrap_or(DEFAULT_CONNECTIONS);
    thread::spawn(move || {
        // 最先声明、最后析构：线程以任何方式结束（含 panic）都会把运行状态复位。
        let _reset = ResetRuntimeOnExit::<DownloadRuntime>::new(&app);
        activity::info(
            activity::Category::Transfer,
            tr!(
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
                                    tr!(
                                        format!("超过 {stall_secs} 秒没有任何进度，主动断开并重连"),
                                        format!("No progress for {stall_secs} seconds, disconnecting to reconnect")
                                    ),
                                );
                                tr!(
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
                            tr!(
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
                                message: tr!(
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
                        let retry_message = tr!(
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
                        tr!(
                            format!("（共重试 {} 次）", cp.retry_count),
                            format!(" ({} retries in total)", cp.retry_count)
                        )
                    } else {
                        String::new()
                    };
                    let message = tr!(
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
                    let message = tr!(
                        format!("下载已取消，可稍后继续（已重试 {} 次）", cp.retry_count),
                        format!(
                            "Download cancelled, you can continue later ({} retries so far)",
                            cp.retry_count
                        )
                    );
                    activity::info(
                        activity::Category::Transfer,
                        tr!(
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
                            tr!("ResiliSSH 下载失败", "ResiliSSH Download failed"),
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

// ---- 以下命令只是把界面的请求原样转给核心库 ----
// 约定：凡是会联网、等待其他线程或可能触发钥匙串授权弹窗的命令都标 async。
// Tauri 2 中非 async 命令跑在主线程，弱网下一次握手就能让整个窗口卡死几十秒。

#[tauri::command(async)]
fn probe_remote_upload(request: ProbeUploadRequest) -> Result<RemoteUploadProbe, CommandError> {
    probe::probe_remote_upload(request)
}

#[tauri::command(async)]
fn probe_remote_download(
    request: ProbeDownloadRequest,
) -> Result<RemoteDownloadProbe, CommandError> {
    probe::probe_remote_download(request)
}

#[tauri::command(async)]
fn create_remote_dir(request: CreateRemoteDirRequest) -> Result<RemoteDirListing, CommandError> {
    remote_browse::create_remote_dir(request)
}

#[tauri::command(async)]
fn list_remote_dir(request: ListRemoteDirRequest) -> Result<RemoteDirListing, CommandError> {
    remote_browse::list_remote_dir(request)
}

#[tauri::command(async)]
fn remote_paths_exist(request: RemotePathsRequest) -> Result<Vec<bool>, CommandError> {
    remote_browse::remote_paths_exist(request)
}

#[tauri::command(async)]
fn expand_remote_paths(
    request: RemotePathsRequest,
) -> Result<local_files::ExpandedPaths, CommandError> {
    remote_browse::expand_remote_paths(request)
}

#[tauri::command(async)]
fn save_batch(batch: SavedBatch) -> Result<(), String> {
    saved_batch::save_batch(batch)
}

#[tauri::command(async)]
fn load_batch() -> Result<Option<SavedBatch>, String> {
    saved_batch::load_batch()
}

#[tauri::command(async)]
fn clear_batch() -> Result<(), String> {
    saved_batch::clear_batch()
}

/// 命令行工具的名字：可执行文件以这个名字被调用时运行命令行模式（见 main.rs）。
const CLI_PROGRAM_NAME: &str = "resiliss";

/// 这次启动是不是在调用命令行工具。只看被调用时用的文件名（去掉目录），不看参数：
/// 图形界面由系统启动时也可能带参数，按参数猜容易误判；而名字是用户或安装包明确给出的。
/// 经由符号链接调用时，系统给出的就是链接的名字，所以 `/usr/local/bin/resiliss` 这样的链接同样有效。
pub fn is_cli_invocation(invoked_as: &std::ffi::OsStr) -> bool {
    std::path::Path::new(invoked_as)
        .file_name()
        .is_some_and(|name| name == CLI_PROGRAM_NAME)
}

pub fn run() {
    tauri::Builder::default()
        .plugin(log_plugin())
        .setup(|app| {
            // 核心库不认识窗口：由这里告诉它「新的一条活动记录怎么送到界面」。
            let handle = app.handle().clone();
            activity::init(move |entry| {
                let _ = handle.emit(activity::ACTIVITY_EVENT, entry.clone());
            });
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
            save_batch,
            load_batch,
            clear_batch,
            list_hosts,
            get_host,
            list_saved_checkpoints,
            clear_saved_checkpoint,
            clear_saved_download_checkpoint,
            list_saved_profiles,
            get_profile_secrets,
            set_language,
            expand_local_paths,
            expand_remote_paths,
            remote_paths_exist,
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
            list_remote_dir,
            create_remote_dir,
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
    fn command_line_mode_is_selected_by_program_name_only() {
        use std::ffi::OsStr;
        assert!(is_cli_invocation(OsStr::new("resiliss")));
        assert!(is_cli_invocation(OsStr::new("/usr/local/bin/resiliss")));
        assert!(is_cli_invocation(OsStr::new(
            "/Applications/ResiliSSH.app/Contents/MacOS/resiliss"
        )));
        // 应用自身的名字、以及名字里只是包含 resiliss 的路径，都是图形界面。
        assert!(!is_cli_invocation(OsStr::new(
            "/Applications/ResiliSSH.app/Contents/MacOS/ResiliSSH"
        )));
        assert!(!is_cli_invocation(OsStr::new("/opt/resiliss/ResiliSSH")));
        assert!(!is_cli_invocation(OsStr::new("")));
    }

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
}
