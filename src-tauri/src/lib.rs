//! 图形界面这一层：窗口、命令转发、把引擎的进度和结果变成发给界面的事件。
//! 传输引擎、断点、预检、已保存的服务器等全部逻辑在核心库 `resiliss-core` 里，这里不实现业务规则。

mod task_events;

use resiliss_core::connection::{
    build_connection_config, build_jump_config, saved_secret_status, ConnectionRequest,
    HostKeyRequest, SavedSecretStatus, TrustHostKeyRequest,
};
use resiliss_core::job::{self, ChangedSource, DownloadPlan, TransferSpec, UploadPlan};
use resiliss_core::probe::{
    ProbeDownloadRequest, ProbeUploadRequest, RemoteDownloadProbe, RemoteUploadProbe,
};
use resiliss_core::remote_browse::{
    CreateRemoteDirRequest, ListRemoteDirRequest, RemotePathsRequest,
};
use resiliss_core::report::report_skipped_entries;
use resiliss_core::resume::{
    discard_download_checkpoint, discard_upload_checkpoint, ClearCheckpointOutcome,
    SavedCheckpoints,
};
use resiliss_core::runner::{
    run_transfer, Download, RetryNotice, RunOptions, TransferControls, TransferObserver,
    TransferUpdate, Upload,
};
use resiliss_core::saved_batch::SavedBatch;
use resiliss_core::{
    activity, checkpoint, command_error, download_checkpoint, history, i18n, local_files, probe,
    profiles, remote_browse, saved_batch, sftp, ssh_config, storage, tr,
};

use command_error::CommandError;
use task_events::{ProgressThrottle, TaskEvents};

use checkpoint::{list_checkpoints, CheckpointStatus};
use download_checkpoint::list_download_checkpoints;
use history::list_history;
use profiles::{
    delete_profile, list_profiles, profile_secrets, save_profile, update_profile_extras,
    ConnectionProfile, ProfileSecrets, SaveProfileRequest, UpdateProfileExtrasRequest,
};
use sftp::{
    abort_socket, inspect_host_key, local_sha256, open_handshake,
    run_remote_command as run_sftp_remote_command, test_connection as test_sftp_connection,
    AbortHandles, CommandContext, CommandOutcome, HostKeyInfo, RemoteDirListing,
    DEFAULT_CONNECTIONS,
};

use serde::{Deserialize, Serialize};
use ssh_config::{list_ssh_hosts, resolve_host, SshHostEntry};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_notification::NotificationExt;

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

/// 开始传输前的两项检查：应用没有在关闭，这个方向上没有任务在跑。
fn ensure_can_start(
    app: &AppHandle,
    already_running: bool,
    busy_message: &str,
) -> Result<(), CommandError> {
    if app.state::<CloseGate>().requested.load(Ordering::Relaxed) {
        return Err(tr!(
            "应用正在关闭，不能启动新任务",
            "The app is closing; new tasks cannot start"
        )
        .into());
    }
    if already_running {
        return Err(busy_message.into());
    }
    Ok(())
}

/// 事件按方向分开命名，字节数字段的名字也不同（界面的两套类型如此约定）。
#[derive(Clone, Copy)]
enum EventDirection {
    Upload,
    Download,
}

/// 把核心库报告的进度和结果变成发给界面的事件、系统通知。这是图形界面在一次传输里做的全部事情。
struct EventObserver {
    app: AppHandle,
    events: TaskEvents,
    direction: EventDirection,
    throttle: ProgressThrottle,
}

impl EventObserver {
    fn new(app: &AppHandle, events: TaskEvents, direction: EventDirection) -> Self {
        Self {
            app: app.clone(),
            events,
            direction,
            throttle: ProgressThrottle::default(),
        }
    }
}

impl TransferObserver for EventObserver {
    fn wants_progress(&self, status: &str) -> bool {
        self.throttle.should_emit(status)
    }

    fn update(&self, update: TransferUpdate) {
        // 发不出去（窗口已销毁）不影响传输本身，所以结果一律忽略。
        let _ = match self.direction {
            EventDirection::Upload => self.events.emit(
                &self.app,
                "upload-progress",
                UploadProgressEvent {
                    failure: update.failure,
                    uploaded_bytes: update.transferred_bytes,
                    total_bytes: update.total_bytes,
                    status: update.status,
                    message: update.message,
                    retry_count: update.retry_count,
                    verify_summary: update.verify_summary,
                    done_ranges: update.done_ranges,
                },
            ),
            EventDirection::Download => self.events.emit(
                &self.app,
                "download-progress",
                DownloadProgressEvent {
                    failure: update.failure,
                    downloaded_bytes: update.transferred_bytes,
                    total_bytes: update.total_bytes,
                    status: update.status,
                    message: update.message,
                    retry_count: update.retry_count,
                    verify_summary: update.verify_summary,
                    done_ranges: update.done_ranges,
                },
            ),
        };
    }

    fn retry(&self, notice: RetryNotice) {
        let _ = match self.direction {
            EventDirection::Upload => self.events.emit(
                &self.app,
                "upload-retry",
                UploadRetryEvent {
                    delay_ms: notice.delay_ms,
                    message: notice.message,
                    retry_count: notice.retry_count,
                },
            ),
            EventDirection::Download => self.events.emit(
                &self.app,
                "download-retry",
                DownloadRetryEvent {
                    delay_ms: notice.delay_ms,
                    message: notice.message,
                    retry_count: notice.retry_count,
                },
            ),
        };
    }

    fn notify(&self, title: &str, body: &str) {
        send_desktop_notification(&self.app, title, body);
    }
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
    ensure_can_start(
        &app,
        state.is_running,
        tr!("已有上传任务在进行中", "An upload is already in progress"),
    )?;

    // 这次传输对应哪份断点、接着传还是从头来、要不要取代别的断点，都由核心库决定（job 模块）。
    // 所有可能失败的检查都在 plan 里完成；之后才写断点、置 is_running——否则出错时没有工作线程
    // 来复位状态，此后每次开始都会报「已有任务在进行中」。
    // 统一入口：校验主机与用户名、解析认证方式、展开跳板机链并检查层数。
    let config = build_connection_config(&request.connection)?;
    let mut plan = job::plan_upload(&TransferSpec {
        config: &config,
        key_path: request.connection.key_path.as_deref(),
        local_path: &request.local_path,
        remote_path: &request.remote_path,
        force_overwrite: request.force_overwrite.unwrap_or(false),
        // 源文件变了时报错让用户决定，不悄悄丢掉已传的进度。
        changed_source: ChangedSource::Refuse,
    })?;
    let stale_remote_part = plan.commit()?;
    let UploadPlan {
        config,
        checkpoint,
        resolved_remote_path,
        resume,
        ..
    } = plan;

    let controls = TransferControls::default();
    state.cancel_flag = Some(controls.cancel.clone());
    state.abort_socket = Some(controls.aborts.clone());
    state.events = Some(events.clone());
    state.is_running = true;
    log::info!(
        "transfer_started direction=upload task_id={}",
        events.task_id
    );

    let options = RunOptions {
        config,
        local_path: request.local_path,
        remote_path: resolved_remote_path,
        resume,
        strict_chunk_verify: request.strict_chunk_verify.unwrap_or(true),
        connections: request.connections.unwrap_or(DEFAULT_CONNECTIONS),
        report_per_file: !request.in_batch,
        stale_remote_part,
    };
    let observer = Arc::new(EventObserver::new(&app, events, EventDirection::Upload));
    thread::spawn(move || {
        // 最先声明、最后析构：线程以任何方式结束（含 panic）都会把运行状态复位。
        let _reset = ResetRuntimeOnExit::<UploadRuntime>::new(&app);
        run_transfer::<Upload>(
            options,
            controls,
            Arc::new(Mutex::new(checkpoint)),
            observer,
        );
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
    // 与上传一样全程持锁：从「检查是否在运行」到「写断点、登记工作线程」之间只有本地磁盘操作，
    // 不会卡住关窗检查和取消。中途放锁的话，两次并发的开始请求里后到的那个会清掉先到者刚写好的断点。
    let mut state = runtime.lock().map_err(|e| e.to_string())?;
    ensure_can_start(
        &app,
        state.is_running,
        tr!("已有下载任务在进行中", "A download is already in progress"),
    )?;

    // 与上传相同：开始方案由核心库决定，全部检查通过后才落盘。
    // 统一入口：校验主机与用户名、解析认证方式、展开跳板机链并检查层数。
    let config = build_connection_config(&request.connection)?;
    let mut plan = job::plan_download(&TransferSpec {
        config: &config,
        key_path: request.connection.key_path.as_deref(),
        local_path: &request.local_path,
        remote_path: &request.remote_path,
        force_overwrite: request.force_overwrite.unwrap_or(false),
        // 源文件变了时报错让用户决定，不悄悄丢掉已传的进度。
        changed_source: ChangedSource::Refuse,
    })?;
    plan.commit()?;
    let DownloadPlan {
        config,
        checkpoint,
        resume,
        ..
    } = plan;

    let controls = TransferControls::default();
    state.cancel_flag = Some(controls.cancel.clone());
    state.abort_socket = Some(controls.aborts.clone());
    state.events = Some(events.clone());
    state.is_running = true;
    log::info!(
        "transfer_started direction=download task_id={}",
        events.task_id
    );

    let options = RunOptions {
        config,
        local_path: request.local_path,
        remote_path: checkpoint.remote_path.clone(),
        resume,
        strict_chunk_verify: request.strict_chunk_verify.unwrap_or(true),
        connections: request.connections.unwrap_or(DEFAULT_CONNECTIONS),
        report_per_file: !request.in_batch,
        stale_remote_part: None,
    };
    let observer = Arc::new(EventObserver::new(&app, events, EventDirection::Download));
    thread::spawn(move || {
        let _reset = ResetRuntimeOnExit::<DownloadRuntime>::new(&app);
        run_transfer::<Download>(
            options,
            controls,
            Arc::new(Mutex::new(checkpoint)),
            observer,
        );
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

/// 某个已保存的服务器在钥匙串里有没有密码 / 私钥口令。只回答有没有：界面用它决定要不要临时询问，
/// 密钥本身留在后端，连接时由后端自己取。读钥匙串可能等待系统授权框，所以是 async。
#[tauri::command(async)]
fn get_profile_secret_status(id: String) -> Result<SavedSecretStatus, String> {
    saved_secret_status(&id)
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

/// 发给界面的「用户想关闭应用」：由界面确认、收尾后再真正关窗（见前端的 closeFlow.ts）。
const CLOSE_REQUESTED_EVENT: &str = "transfer-close-requested";
const QUIT_MENU_ID: &str = "quit";
const QUIT_SHORTCUT: &str = "CmdOrCtrl+Q";

/// 默认菜单，只把「退出」换成自己的菜单项。
///
/// 系统自带的退出项直接让进程终止（AppKit 的 terminate:），应用没有机会拦下：不问一句、
/// 不等传输线程停下写完最后一份断点、未保存的服务器编辑也直接丢掉。换成普通菜单项后，
/// Cmd+Q 和菜单里的退出都走与点关闭按钮相同的流程。
/// 管不到的入口：Dock 图标右键的「退出」和系统关机，它们仍是直接终止——断点文件是原子写入的，
/// 不会损坏，只是最后约一秒的进度下次要重传。
fn app_menu(app: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{Menu, MenuItem, MenuItemKind};
    let menu = Menu::default(app)?;
    // 第一个子菜单是以应用命名的那个，退出项在它里面。
    let app_submenu = menu.items()?.into_iter().find_map(|item| match item {
        MenuItemKind::Submenu(submenu) => Some(submenu),
        _ => None,
    });
    let Some(app_submenu) = app_submenu else {
        log::warn!("app menu has no submenu; the system quit item stays in place");
        return Ok(menu);
    };
    let system_quit = app_submenu
        .items()?
        .into_iter()
        .rev()
        .find_map(|item| match item {
            MenuItemKind::Predefined(predefined) => Some(predefined),
            _ => None,
        });
    // 默认菜单里它是最后一项；框架改了菜单结构时宁可保留系统退出项，也不要删错别的。
    let Some(system_quit) = system_quit else {
        log::warn!("app menu has no predefined items; the system quit item stays in place");
        return Ok(menu);
    };
    app_submenu.remove(&system_quit)?;
    app_submenu.append(&MenuItem::with_id(
        app,
        QUIT_MENU_ID,
        tr!("退出 ResiliSSH", "Quit ResiliSSH"),
        true,
        Some(QUIT_SHORTCUT),
    )?)?;
    Ok(menu)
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
        .menu(app_menu)
        .on_menu_event(|app, event| {
            if event.id() == QUIT_MENU_ID {
                log::info!("quit_requested source=menu");
                let _ = app.emit(CLOSE_REQUESTED_EVENT, ());
            }
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let gate = window.state::<CloseGate>();
                if should_block_app_close(&gate) {
                    api.prevent_close();
                    let _ = window.emit(CLOSE_REQUESTED_EVENT, ());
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
            get_profile_secret_status,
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
