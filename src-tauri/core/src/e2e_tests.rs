//! 传输核心的端到端测试：对着一个真实的 sshd 上传、下载、中断后续传，并逐字节比对结果。
//!
//! 默认跳过。需要先启动一个测试用 sshd（见 scripts/e2e-sshd.sh），再运行：
//!   RESILISS_E2E_PORT=2299 RESILISS_E2E_KEY=/tmp/resiliss-sshd/client_ed25519 \
//!   RESILISS_E2E_HOSTKEY=/tmp/resiliss-sshd/host_ed25519.pub cargo test e2e -- --test-threads=1
//! 测试服务器就在本机，所以「远端文件」可以直接用 std::fs 读取来比对。
//! CI 中设置 RESILISS_E2E_REQUIRED=1：环境不全时直接失败，而不是静默跳过后显示「通过」。

use crate::checkpoint::{AuthKind, CheckpointStatus, UploadCheckpoint};
use crate::download_checkpoint::DownloadCheckpoint;
use crate::sftp::{
    download_with_resume, local_sha256, remote_free_bytes, remote_sha256, upload_with_resume,
    AbortHandles, AuthMethod, ConnectionConfig, DownloadError, FinalVerification,
    TransferCallbacks, UploadError,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const MB: u64 = 1024 * 1024;
/// 多数用例验证的是与连接数无关的行为，用单连接保持时序简单；并行另有专门的用例。
const SINGLE_CONNECTION: usize = 1;
/// 故意不是 1 MB 的整数倍，覆盖最后一个不满块。
const FILE_SIZE: usize = (5 * MB + 300 * 1024 + 17) as usize;
/// 中断续传测试在传到这里时取消。
const CANCEL_AT: u64 = 3 * MB;

struct Env {
    config: ConnectionConfig,
    work: PathBuf,
}

/// 断点文件、数据目录环境变量都是全局的，测试必须串行。
/// 与单元测试里改断点目录的用例共用同一把锁，两类测试也不会互相干扰。
fn serial() -> std::sync::MutexGuard<'static, ()> {
    crate::storage::test_checkpoint_dir_lock()
}

/// 为真时缺少测试环境视为失败（CI 用），否则跳过（本地开发默认没有测试 sshd）。
const E2E_REQUIRED_ENV: &str = "RESILISS_E2E_REQUIRED";

/// 读取测试环境；未配置时返回 None，测试直接跳过。
fn env(name: &str) -> Option<Env> {
    let env = try_env(name);
    if env.is_none() && std::env::var_os(E2E_REQUIRED_ENV).is_some() {
        panic!("{E2E_REQUIRED_ENV} is set but the e2e environment is incomplete (RESILISS_E2E_PORT/KEY/HOSTKEY)");
    }
    env
}

fn try_env(name: &str) -> Option<Env> {
    let port: u16 = std::env::var("RESILISS_E2E_PORT").ok()?.parse().ok()?;
    let key = std::env::var("RESILISS_E2E_KEY").ok()?;
    let host_pub = std::fs::read_to_string(std::env::var("RESILISS_E2E_HOSTKEY").ok()?).ok()?;

    // 上一个测试可能把会话留在了连接池里；每个测试都从「没有热连接」开始，互不影响。
    crate::sftp::clear_session_pool();
    let work = std::env::temp_dir().join(format!("resiliss-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let data = work.join("appdata");
    std::fs::create_dir_all(work.join("remote")).ok()?;
    std::fs::create_dir_all(work.join("local")).ok()?;
    std::fs::create_dir_all(&data).ok()?;
    // 预先信任测试服务器的主机密钥，格式与 trust_host_key 写入的一致。
    let mut parts = host_pub.split_whitespace();
    let (kind, blob) = (parts.next()?, parts.next()?);
    std::fs::write(
        data.join("known_hosts"),
        format!("[127.0.0.1]:{port} {kind} {blob}\n"),
    )
    .ok()?;
    std::env::set_var(crate::storage::DATA_DIR_ENV, &data);
    // 避免 ssh-agent 里用户自己的密钥参与认证，只用测试密钥。
    std::env::remove_var("SSH_AUTH_SOCK");

    Some(Env {
        config: ConnectionConfig {
            host: "127.0.0.1".into(),
            port,
            username: std::env::var("USER").ok()?,
            auth: AuthMethod::PrivateKey {
                key_path: key,
                passphrase: None,
            },
            jump: None,
        },
        work,
    })
}

/// 确定性的伪随机内容：块与块各不相同，错位写入一定会被比对发现。
fn sample_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

fn upload_checkpoint(local: &Path, remote: &str, env: &Env, size: u64) -> UploadCheckpoint {
    UploadCheckpoint {
        local_path: local.to_string_lossy().into(),
        remote_path: remote.into(),
        host: env.config.host.clone(),
        port: env.config.port,
        username: env.config.username.clone(),
        auth_kind: AuthKind::PrivateKey,
        file_size: size,
        status: CheckpointStatus::InProgress,
        staged: true,
        ..Default::default()
    }
}

struct Run {
    first_offset: Arc<AtomicU64>,
}

fn upload_callbacks(cancel_at: Option<(u64, Arc<AtomicBool>)>) -> (TransferCallbacks, Run) {
    let first_offset = Arc::new(AtomicU64::new(u64::MAX));
    let first = first_offset.clone();
    let callbacks = TransferCallbacks {
        on_progress: Box::new(move |done, _total, _status, _retries| {
            let _ = first.compare_exchange(u64::MAX, done, Ordering::Relaxed, Ordering::Relaxed);
            if let Some((at, flag)) = &cancel_at {
                if done >= *at {
                    flag.store(true, Ordering::Relaxed);
                }
            }
        }),
        on_retry: Box::new(|_, _, _| {}),
        on_activity: Box::new(|| {}),
    };
    (callbacks, Run { first_offset })
}

fn upload(
    env: &Env,
    local: &Path,
    remote: &str,
    strict: bool,
    checkpoint: &Arc<Mutex<UploadCheckpoint>>,
    cancel_at: Option<u64>,
) -> (Result<FinalVerification, UploadError>, u64) {
    let cancel = Arc::new(AtomicBool::new(false));
    let (callbacks, run) = upload_callbacks(cancel_at.map(|at| (at, cancel.clone())));
    let result = upload_with_resume(
        env.config.clone(),
        local,
        remote,
        cancel,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(strict)),
        Arc::new(AbortHandles::default()),
        checkpoint.clone(),
        callbacks,
        SINGLE_CONNECTION,
    );
    (result, run.first_offset.load(Ordering::Relaxed))
}

fn assert_same_file(a: &Path, b: &Path) {
    let (x, y) = (std::fs::read(a).unwrap(), std::fs::read(b).unwrap());
    assert_eq!(
        x.len(),
        y.len(),
        "size differs: {} vs {}",
        a.display(),
        b.display()
    );
    assert!(
        x == y,
        "content differs: {} vs {}",
        a.display(),
        b.display()
    );
}

fn upload_roundtrip(strict: bool, name: &str) {
    let _guard = serial();
    let Some(env) = env(name) else { return };
    let local = env.work.join("local/data.bin");
    std::fs::write(&local, sample_bytes(FILE_SIZE, 7)).unwrap();
    let remote = env.work.join("remote/data.bin");
    let remote_str = remote.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(upload_checkpoint(
        &local,
        &remote_str,
        &env,
        FILE_SIZE as u64,
    )));
    let (result, _) = upload(&env, &local, &remote_str, strict, &cp, None);
    result.expect("upload should succeed");
    assert_same_file(&local, &remote);
}

#[test]
fn e2e_upload_reliable_mode() {
    upload_roundtrip(true, "upload-reliable");
}

#[test]
fn e2e_upload_fast_mode() {
    upload_roundtrip(false, "upload-fast");
}

#[test]
fn e2e_upload_resumes_after_interruption() {
    let _guard = serial();
    let Some(env) = env("upload-resume") else {
        return;
    };
    let local = env.work.join("local/big.bin");
    std::fs::write(&local, sample_bytes(FILE_SIZE, 11)).unwrap();
    let remote = env.work.join("remote/big.bin");
    let remote_str = remote.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(upload_checkpoint(
        &local,
        &remote_str,
        &env,
        FILE_SIZE as u64,
    )));

    let (first, _) = upload(&env, &local, &remote_str, true, &cp, Some(CANCEL_AT));
    assert!(
        matches!(first, Err(UploadError::Cancelled)),
        "first run should be cancelled"
    );
    let verified = cp.lock().unwrap().verified_bytes;
    assert!(
        verified >= MB,
        "checkpoint should keep verified progress, got {verified}"
    );

    let (second, resumed_from) = upload(&env, &local, &remote_str, true, &cp, None);
    second.expect("resumed upload should succeed");
    assert!(
        resumed_from > 0,
        "second run must resume, not restart from 0"
    );
    assert_eq!(resumed_from % MB, 0, "resume offset must be block aligned");
    assert_same_file(&local, &remote);
}

#[test]
fn e2e_upload_overwrites_different_remote_file() {
    let _guard = serial();
    let Some(env) = env("upload-overwrite") else {
        return;
    };
    let local = env.work.join("local/app.jar");
    std::fs::write(&local, sample_bytes(FILE_SIZE, 21)).unwrap();
    let remote = env.work.join("remote/app.jar");
    // 远端已有一个更大的旧文件：新文件写完后必须被截断到正确大小。
    std::fs::write(&remote, sample_bytes(FILE_SIZE + 3 * MB as usize, 99)).unwrap();
    let remote_str = remote.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(upload_checkpoint(
        &local,
        &remote_str,
        &env,
        FILE_SIZE as u64,
    )));
    let cancel = Arc::new(AtomicBool::new(false));
    let (callbacks, _) = upload_callbacks(None);
    let result = upload_with_resume(
        env.config.clone(),
        &local,
        &remote_str,
        cancel,
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicBool::new(true)),
        Arc::new(AbortHandles::default()),
        cp,
        callbacks,
        SINGLE_CONNECTION,
    );
    result.expect("overwrite upload should succeed");
    assert_same_file(&local, &remote);
}

fn download_checkpoint(env: &Env, remote: &str, local: &str, size: u64) -> DownloadCheckpoint {
    DownloadCheckpoint {
        id: String::new(),
        local_path: local.into(),
        remote_path: remote.into(),
        host: env.config.host.clone(),
        port: env.config.port,
        username: env.config.username.clone(),
        auth_kind: AuthKind::PrivateKey,
        key_path: None,
        file_size: size,
        remote_mtime: None,
        downloaded_bytes: 0,
        verified_bytes: 0,
        retry_count: 0,
        failure_reason: None,
        status: CheckpointStatus::InProgress,
        staged: true,
        all_chunks_verified: false,
        done_ranges: Default::default(),
    }
}

fn download(
    env: &Env,
    remote: &str,
    local: &str,
    checkpoint: &Arc<Mutex<DownloadCheckpoint>>,
    cancel_at: Option<u64>,
) -> (Result<FinalVerification, DownloadError>, u64) {
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let first_offset = Arc::new(AtomicU64::new(u64::MAX));
    let first = first_offset.clone();
    let callbacks = TransferCallbacks {
        on_progress: Box::new(move |done, _total, _status, _retries| {
            let _ = first.compare_exchange(u64::MAX, done, Ordering::Relaxed, Ordering::Relaxed);
            if cancel_at.is_some_and(|at| done >= at) {
                flag.store(true, Ordering::Relaxed);
            }
        }),
        on_retry: Box::new(|_, _, _| {}),
        on_activity: Box::new(|| {}),
    };
    let result = download_with_resume(
        env.config.clone(),
        remote,
        local,
        cancel,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(true)),
        Arc::new(AbortHandles::default()),
        checkpoint.clone(),
        callbacks,
        SINGLE_CONNECTION,
    );
    (result, first_offset.load(Ordering::Relaxed))
}

#[test]
fn e2e_download_and_resume() {
    let _guard = serial();
    let Some(env) = env("download") else { return };
    let remote = env.work.join("remote/logs.tar");
    std::fs::write(&remote, sample_bytes(FILE_SIZE, 33)).unwrap();
    let remote_str = remote.to_string_lossy().to_string();
    let local = env.work.join("local/logs.tar");
    let local_str = local.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(download_checkpoint(
        &env,
        &remote_str,
        &local_str,
        FILE_SIZE as u64,
    )));

    let (first, _) = download(&env, &remote_str, &local_str, &cp, Some(CANCEL_AT));
    assert!(
        matches!(first, Err(DownloadError::Cancelled)),
        "first run should be cancelled"
    );

    let (second, resumed_from) = download(&env, &remote_str, &local_str, &cp, None);
    second.expect("resumed download should succeed");
    assert!(
        resumed_from > 0,
        "second run must resume, not restart from 0"
    );
    assert_same_file(&remote, &local);
}

#[test]
fn e2e_preflight_hash_and_free_space() {
    let _guard = serial();
    let Some(env) = env("preflight") else { return };
    let file = env.work.join("remote/same.bin");
    std::fs::write(&file, sample_bytes(2 * MB as usize, 5)).unwrap();
    let (session, _) = crate::sftp::connect_session(&env.config).expect("connect");
    let sftp = session.sftp().expect("sftp");
    let remote = remote_sha256(&session, &file.to_string_lossy()).expect("remote sha256");
    assert_eq!(Some(remote.clone()), local_sha256(&file));
    let size = file.metadata().unwrap().len();
    assert_eq!(
        crate::probe::matching_sha256(&session, &file.to_string_lossy(), &file, size, size, 0),
        Some(remote)
    );
    // 已存在的文件（走文件句柄）与尚未创建的子目录里的文件（走 df）都要能查到。
    let existing = remote_free_bytes(&session, sftp, &file.to_string_lossy());
    assert!(
        existing.is_some_and(|f| f > 0),
        "free space via file handle"
    );
    let pending = env.work.join("remote/not/yet/created/app.jar");
    let missing = remote_free_bytes(&session, sftp, &pending.to_string_lossy());
    assert!(
        missing.is_some_and(|f| f > 0),
        "free space via df on nearest existing dir"
    );
}

#[test]
fn e2e_expand_remote_folder_keeps_structure() {
    let _guard = serial();
    let Some(env) = env("expand") else { return };
    let dist = env.work.join("remote/dist");
    std::fs::create_dir_all(dist.join("js/vendor")).unwrap();
    std::fs::write(dist.join("index.html"), b"<html>").unwrap();
    std::fs::write(dist.join("js/app.js"), b"app").unwrap();
    std::fs::write(dist.join("js/vendor/lib.js"), b"lib").unwrap();
    std::fs::write(dist.join(".DS_Store"), b"junk").unwrap();
    // 指向目录树之外的符号链接不能被跟随，否则会把无关内容下载下来。
    std::os::unix::fs::symlink(env.work.join("local"), dist.join("outside")).unwrap();

    let expanded = crate::sftp::expand_remote_paths(&env.config, &[format!("{}/", dist.display())])
        .expect("expand");
    let got: Vec<(String, String)> = expanded
        .entries
        .iter()
        .map(|e| {
            (
                e.rel_dir.clone(),
                e.path.rsplit('/').next().unwrap().to_string(),
            )
        })
        .collect();
    let want = [
        ("dist", "index.html"),
        ("dist/js", "app.js"),
        ("dist/js/vendor", "lib.js"),
    ];
    assert_eq!(got, want.map(|(d, f)| (d.to_string(), f.to_string())));
    assert_eq!(expanded.entries[0].size, 6);
    assert!(!expanded.truncated);
    assert!(expanded.unreadable_dirs.is_empty());
    // 没有被跟随的符号链接要报告出来，而不是一声不响地少了一项。
    assert_eq!(
        expanded.skipped,
        vec![dist.join("outside").to_string_lossy().to_string()]
    );
}

/// 让测试 sshd 自己充当跳板机：先连上它，再经它的 direct-tcpip 转发连回它自己。
/// 链路与真实的「跳板机 → 内网服务器」完全相同，只是两跳恰好是同一台。
fn via_self_jump(mut env: Env) -> Env {
    let direct = env.config.clone();
    env.config.jump = Some(Box::new(direct));
    env
}

#[test]
fn e2e_upload_resumes_via_jump_host() {
    let _guard = serial();
    let Some(env) = env("jump-upload").map(via_self_jump) else {
        return;
    };
    let local = env.work.join("local/app.jar");
    std::fs::write(&local, sample_bytes(FILE_SIZE, 41)).unwrap();
    let remote = env.work.join("remote/app.jar");
    let remote_str = remote.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(upload_checkpoint(
        &local,
        &remote_str,
        &env,
        FILE_SIZE as u64,
    )));

    let (first, _) = upload(&env, &local, &remote_str, true, &cp, Some(CANCEL_AT));
    assert!(
        matches!(first, Err(UploadError::Cancelled)),
        "first run should be cancelled"
    );
    let (second, resumed_from) = upload(&env, &local, &remote_str, true, &cp, None);
    second.expect("resumed upload through the jump host should succeed");
    assert!(
        resumed_from > 0,
        "second run must resume, not restart from 0"
    );
    assert_same_file(&local, &remote);
}

#[test]
fn e2e_download_via_jump_host() {
    let _guard = serial();
    let Some(env) = env("jump-download").map(via_self_jump) else {
        return;
    };
    let remote = env.work.join("remote/dump.sql");
    std::fs::write(&remote, sample_bytes(FILE_SIZE, 43)).unwrap();
    let remote_str = remote.to_string_lossy().to_string();
    let local = env.work.join("local/dump.sql");
    let local_str = local.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(download_checkpoint(
        &env,
        &remote_str,
        &local_str,
        FILE_SIZE as u64,
    )));
    let (result, _) = download(&env, &remote_str, &local_str, &cp, None);
    result.expect("download through the jump host should succeed");
    assert_same_file(&remote, &local);
}

#[test]
fn e2e_jump_host_key_check_and_connection_test() {
    let _guard = serial();
    let Some(env) = env("jump-hostkey").map(via_self_jump) else {
        return;
    };
    let jump = env.config.jump.as_deref();
    let (session, _) = crate::sftp::open_handshake(&env.config.host, env.config.port, jump)
        .expect("handshake via jump");
    let info = crate::sftp::inspect_host_key(&session, &env.config.host, env.config.port)
        .expect("inspect");
    assert_eq!(serde_json::to_value(&info).unwrap()["status"], "trusted");
    let message = crate::sftp::test_connection(&env.config).expect("connection test via jump");
    assert!(message.contains(&env.config.host), "{message}");
}

/// 取消和弱网重连都靠 shutdown 第一跳的 TCP 来打断阻塞 IO；经跳板机时目标会话跑在本地 socket 上，
/// 必须同样被立即打断，而不是等 90 秒的读超时。
#[test]
fn e2e_abort_breaks_jump_connection_quickly() {
    /// 远小于 socket 读超时（90 秒），足以区分「被打断」与「等到超时」。
    const ABORT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);
    let _guard = serial();
    let Some(env) = env("jump-abort").map(via_self_jump) else {
        return;
    };
    let (session, abort) = crate::sftp::connect_session(&env.config).expect("connect via jump");
    let sftp = session.sftp().expect("sftp");
    crate::sftp::abort_socket(&abort);
    let started = std::time::Instant::now();
    let result = sftp.stat(&env.work);
    assert!(result.is_err(), "operation after abort must fail");
    assert!(
        started.elapsed() < ABORT_DEADLINE,
        "abort took {:?}",
        started.elapsed()
    );
}

/// 弱网下会无限次重连；每次断开后转发线程必须退出并关闭它持有的 socket，否则长时间运行会耗尽文件描述符。
#[test]
fn e2e_jump_tunnel_releases_resources_after_disconnect() {
    const CYCLES: usize = 5;
    /// 转发线程发现本地端关闭后立即退出，留足余量避免偶发的调度延迟。
    const SETTLE: std::time::Duration = std::time::Duration::from_millis(1500);
    /// 测试框架或日志自身可能临时多开一两个描述符。
    const TOLERANCE: usize = 2;
    let open_fds = || std::fs::read_dir("/dev/fd").map(|d| d.count()).unwrap_or(0);
    let _guard = serial();
    let Some(env) = env("jump-leak").map(via_self_jump) else {
        return;
    };
    // 先连一次，让一次性初始化（日志、known_hosts 读取等）占用的描述符不计入。
    drop(crate::sftp::connect_session(&env.config).expect("warm-up"));
    std::thread::sleep(SETTLE);
    let before = open_fds();
    for _ in 0..CYCLES {
        let (session, _abort) =
            crate::sftp::connect_session(&env.config).expect("connect via jump");
        session.sftp().expect("sftp").stat(&env.work).expect("stat");
    }
    std::thread::sleep(SETTLE);
    let after = open_fds();
    assert!(
        after <= before + TOLERANCE,
        "fds grew from {before} to {after} after {CYCLES} jump connections"
    );
}

/// 部署场景的关键保证：上传中途（含被取消、断线）目标路径上始终是完整的旧文件，
/// 只有校验通过后才一步换成新文件，并沿用旧文件的权限。
#[test]
fn e2e_staged_upload_never_exposes_partial_file() {
    use std::os::unix::fs::PermissionsExt;
    const EXECUTABLE: u32 = 0o755;
    let _guard = serial();
    let Some(env) = env("staged") else { return };
    let local = env.work.join("local/run.sh");
    std::fs::write(&local, sample_bytes(FILE_SIZE, 51)).unwrap();
    let remote = env.work.join("remote/run.sh");
    let old = sample_bytes(2 * MB as usize, 52);
    std::fs::write(&remote, &old).unwrap();
    std::fs::set_permissions(&remote, std::fs::Permissions::from_mode(EXECUTABLE)).unwrap();
    let remote_str = remote.to_string_lossy().to_string();
    let part = PathBuf::from(crate::sftp::staging_path(&remote_str));
    let cp = Arc::new(Mutex::new(upload_checkpoint(
        &local,
        &remote_str,
        &env,
        FILE_SIZE as u64,
    )));

    let (first, _) = upload(&env, &local, &remote_str, true, &cp, Some(CANCEL_AT));
    assert!(
        matches!(first, Err(UploadError::Cancelled)),
        "first run should be cancelled"
    );
    assert_eq!(
        std::fs::read(&remote).unwrap(),
        old,
        "target must still be the old file mid-upload"
    );
    assert!(part.exists(), "progress must live in the staging file");

    let (second, resumed_from) = upload(&env, &local, &remote_str, true, &cp, None);
    second.expect("resumed staged upload should succeed");
    assert!(
        resumed_from > 0,
        "second run must resume from the staging file"
    );
    assert_same_file(&local, &remote);
    assert!(
        !part.exists(),
        "staging file must be gone after the replace"
    );
    let mode = std::fs::metadata(&remote).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode, EXECUTABLE,
        "replaced file must keep the old file's permissions"
    );
}

/// 弱网下「改名成功但回复丢失」后会重试替换：第二次必须识别为已完成，而不是报错或重传；
/// 临时文件被外部删掉、目标又不完整时，必须作为永久错误停止，而不是无限重试。
#[test]
fn e2e_promote_is_idempotent() {
    let _guard = serial();
    let Some(env) = env("promote") else { return };
    let remote = env.work.join("remote/app.tar");
    let remote_str = remote.to_string_lossy().to_string();
    let part = crate::sftp::staging_path(&remote_str);
    let data = sample_bytes(MB as usize, 61);
    std::fs::write(&part, &data).unwrap();
    let (session, _) = crate::sftp::connect_session(&env.config).expect("connect");
    let size = data.len() as u64;
    let verify = || {
        use std::io::Read;
        let sftp = session.sftp().unwrap();
        let mut file = sftp.open(&remote).unwrap();
        let mut actual = Vec::new();
        file.read_to_end(&mut actual).unwrap();
        Ok(actual == data)
    };
    crate::sftp::promote_staged_file(&session, &part, &remote_str, size, verify, || {})
        .expect("first promote");
    crate::sftp::promote_staged_file(&session, &part, &remote_str, size, verify, || {})
        .expect("repeat promote is a no-op");
    assert_eq!(std::fs::read(&remote).unwrap(), data);
    let missing =
        crate::sftp::promote_staged_file(&session, &part, &remote_str, size + 1, verify, || {});
    assert!(
        matches!(missing, Err(UploadError::InvalidRemotePath(_))),
        "{missing:?}"
    );
    // 临时文件消失时，等长的旧版本不能伪装成成功提交；也不能被验证逻辑删除。
    let old = sample_bytes(data.len(), 62);
    std::fs::write(&remote, &old).unwrap();
    let mismatch =
        crate::sftp::promote_staged_file(&session, &part, &remote_str, size, verify, || {});
    assert!(
        matches!(mismatch, Err(UploadError::InvalidRemotePath(_))),
        "{mismatch:?}"
    );
    assert_eq!(std::fs::read(&remote).unwrap(), old);
}

/// 必须指向 ForceCommand internal-sftp 的独立服务，不能用普通 sshd 得到假阳性。
#[test]
#[ignore = "requires the SFTP-only test sshd; run with --ignored"]
fn e2e_sftp_only_replace_preserves_original() {
    assert_eq!(std::env::var("RESILISS_E2E_SFTP_ONLY").as_deref(), Ok("1"));
    let _guard = serial();
    let env = env("sftp-only-replace").expect("SFTP-only test environment required");
    let remote = env.work.join("remote/app.tar");
    let remote_str = remote.to_string_lossy().to_string();
    let part = crate::sftp::staging_path(&remote_str);
    let old = sample_bytes(4096, 71);
    let new = sample_bytes(4096, 72);
    std::fs::write(&remote, &old).unwrap();
    std::fs::write(&part, &new).unwrap();
    let (session, _) = crate::sftp::connect_session(&env.config).expect("connect");
    let result = crate::sftp::promote_staged_file(
        &session,
        &part,
        &remote_str,
        new.len() as u64,
        || Ok(false),
        || {},
    );
    assert!(
        matches!(result, Err(UploadError::InvalidRemotePath(_))),
        "{result:?}"
    );
    assert_eq!(
        std::fs::read(&remote).unwrap(),
        old,
        "original must survive unsupported replacement"
    );
    assert_eq!(
        std::fs::read(&part).unwrap(),
        new,
        "verified staging data must remain resumable"
    );
}

/// 升级前留下的断点（没有 staged 标记）数据就在目标文件里，必须按原方式续传完。
#[test]
fn e2e_legacy_checkpoint_resumes_in_place() {
    let _guard = serial();
    let Some(env) = env("legacy") else { return };
    let local = env.work.join("local/old.bin");
    std::fs::write(&local, sample_bytes(FILE_SIZE, 71)).unwrap();
    let remote = env.work.join("remote/old.bin");
    let remote_str = remote.to_string_lossy().to_string();
    let mut legacy = upload_checkpoint(&local, &remote_str, &env, FILE_SIZE as u64);
    legacy.staged = false;
    let cp = Arc::new(Mutex::new(legacy));

    let (first, _) = upload(&env, &local, &remote_str, true, &cp, Some(CANCEL_AT));
    assert!(matches!(first, Err(UploadError::Cancelled)));
    assert!(remote.exists(), "legacy uploads write the target directly");
    assert!(!PathBuf::from(crate::sftp::staging_path(&remote_str)).exists());
    let (second, resumed_from) = upload(&env, &local, &remote_str, true, &cp, None);
    second.expect("legacy resume should succeed");
    assert!(resumed_from > 0);
    assert_same_file(&local, &remote);
}

#[test]
fn e2e_remote_paths_exist_lists_each_directory_once() {
    let _guard = serial();
    let Some(env) = env("exists") else { return };
    let dir = env.work.join("remote/site");
    std::fs::create_dir_all(dir.join("js")).unwrap();
    std::fs::write(dir.join("index.html"), b"x").unwrap();
    std::fs::write(dir.join("js/app.js"), b"y").unwrap();
    let path = |p: &str| dir.join(p).to_string_lossy().to_string();
    let paths = [
        path("index.html"),
        path("about.html"),
        path("js/app.js"),
        path("css/site.css"),
    ];
    let exists = crate::sftp::remote_paths_exist(&env.config, &paths).expect("check");
    assert_eq!(exists, vec![true, false, true, false]);
}

/// 与上传对称：下载中途本地的同名旧文件保持完整，校验通过后才被替换。
#[test]
fn e2e_staged_download_never_exposes_partial_file() {
    let _guard = serial();
    let Some(env) = env("staged-download") else {
        return;
    };
    let remote = env.work.join("remote/report.pdf");
    std::fs::write(&remote, sample_bytes(FILE_SIZE, 81)).unwrap();
    let remote_str = remote.to_string_lossy().to_string();
    let local = env.work.join("local/report.pdf");
    let old = sample_bytes(MB as usize, 82);
    std::fs::write(&local, &old).unwrap();
    let local_str = local.to_string_lossy().to_string();
    let part = PathBuf::from(crate::sftp::staging_path(&local_str));
    let cp = Arc::new(Mutex::new(download_checkpoint(
        &env,
        &remote_str,
        &local_str,
        FILE_SIZE as u64,
    )));

    let (first, _) = download(&env, &remote_str, &local_str, &cp, Some(CANCEL_AT));
    assert!(
        matches!(first, Err(DownloadError::Cancelled)),
        "first run should be cancelled"
    );
    assert_eq!(
        std::fs::read(&local).unwrap(),
        old,
        "local file must still be the old one mid-download"
    );
    assert!(part.exists(), "progress must live in the staging file");

    let (second, resumed_from) = download(&env, &remote_str, &local_str, &cp, None);
    second.expect("resumed staged download should succeed");
    assert!(
        resumed_from > 0,
        "second run must resume from the staging file"
    );
    assert_same_file(&remote, &local);
    assert!(
        !part.exists(),
        "staging file must be gone after the replace"
    );
}

#[test]
fn e2e_legacy_download_checkpoint_resumes_in_place() {
    let _guard = serial();
    let Some(env) = env("legacy-download") else {
        return;
    };
    let remote = env.work.join("remote/old.iso");
    std::fs::write(&remote, sample_bytes(FILE_SIZE, 91)).unwrap();
    let remote_str = remote.to_string_lossy().to_string();
    let local = env.work.join("local/old.iso");
    let local_str = local.to_string_lossy().to_string();
    let mut legacy = download_checkpoint(&env, &remote_str, &local_str, FILE_SIZE as u64);
    legacy.staged = false;
    let cp = Arc::new(Mutex::new(legacy));

    let (first, _) = download(&env, &remote_str, &local_str, &cp, Some(CANCEL_AT));
    assert!(matches!(first, Err(DownloadError::Cancelled)));
    assert!(local.exists(), "legacy downloads write the target directly");
    let (second, resumed_from) = download(&env, &remote_str, &local_str, &cp, None);
    second.expect("legacy resume should succeed");
    assert!(resumed_from > 0);
    assert_same_file(&remote, &local);
}

fn connection_request(env: &Env) -> crate::connection::ConnectionRequest {
    crate::connection::ConnectionRequest {
        host: env.config.host.clone(),
        port: env.config.port,
        username: env.config.username.clone(),
        auth_type: "key".into(),
        password: None,
        key_path: std::env::var("RESILISS_E2E_KEY").ok(),
        key_passphrase: None,
        jump: None,
        profile_id: None,
    }
}

/// 清除断点时，临时文件已无法续传，应一并删除；但绝不能碰目标文件，
/// 也不能在当前连接是另一台服务器时乱删（只报告残留位置）。
#[test]
fn e2e_clearing_checkpoints_removes_staging_files() {
    let _guard = serial();
    let Some(env) = env("cleanup") else { return };
    let remote = env.work.join("remote/app.jar");
    let remote_str = remote.to_string_lossy().to_string();
    let remote_part = PathBuf::from(crate::sftp::staging_path(&remote_str));
    std::fs::write(&remote, b"current release").unwrap();
    let local = env.work.join("local/app.jar");

    // 当前连接是另一台服务器（用户名不同）：只报告，不删除。
    std::fs::write(&remote_part, b"partial").unwrap();
    crate::checkpoint::save_checkpoint(&upload_checkpoint(&local, &remote_str, &env, 100)).unwrap();
    let mut other = connection_request(&env);
    other.username = "someone-else".into();
    let outcome = crate::resume::discard_upload_checkpoint(Some(other), "").expect("clear");
    assert_eq!(
        outcome.leftover.as_deref(),
        Some(remote_part.to_string_lossy().as_ref())
    );
    assert!(
        remote_part.exists(),
        "must not delete when connected to a different server"
    );

    // 同一台服务器：删除临时文件，目标文件不动。
    crate::checkpoint::save_checkpoint(&upload_checkpoint(&local, &remote_str, &env, 100)).unwrap();
    let outcome = crate::resume::discard_upload_checkpoint(Some(connection_request(&env)), "")
        .expect("clear");
    assert!(outcome.leftover.is_none());
    assert!(!remote_part.exists(), "staging file should be removed");
    assert_eq!(std::fs::read(&remote).unwrap(), b"current release");
    assert!(crate::checkpoint::load_checkpoint().unwrap().is_none());

    // 旧版断点：半截数据就在目标文件里，绝不能删。
    let mut legacy = upload_checkpoint(&local, &remote_str, &env, 100);
    legacy.staged = false;
    crate::checkpoint::save_checkpoint(&legacy).unwrap();
    crate::resume::discard_upload_checkpoint(Some(connection_request(&env)), "").expect("clear");
    assert!(
        remote.exists(),
        "legacy checkpoints must never delete the target file"
    );

    // 下载：删除本地临时文件，本地已有的同名文件不动。
    let local_str = local.to_string_lossy().to_string();
    let local_part = PathBuf::from(crate::sftp::staging_path(&local_str));
    std::fs::write(&local, b"old copy").unwrap();
    std::fs::write(&local_part, b"partial").unwrap();
    crate::download_checkpoint::save_download_checkpoint(&download_checkpoint(
        &env,
        &remote_str,
        &local_str,
        100,
    ))
    .unwrap();
    crate::resume::discard_download_checkpoint("").expect("clear download");
    assert!(!local_part.exists(), "local staging file should be removed");
    assert_eq!(std::fs::read(&local).unwrap(), b"old copy");
}

/// 未完成传输留下的临时文件不应出现在远端目录列表里，以免被误选下载；普通隐藏文件照常返回，由界面决定是否显示。
#[test]
fn e2e_remote_listing_hides_staging_files() {
    let _guard = serial();
    let Some(env) = env("listing") else { return };
    let dir = env.work.join("remote/app");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("app.jar"), b"x").unwrap();
    std::fs::write(dir.join(".env"), b"y").unwrap();
    std::fs::write(dir.join(".app.jar.resiliss-part"), b"half").unwrap();
    let listing = crate::sftp::list_remote_directory(&env.config, Some(&dir.to_string_lossy()))
        .expect("list");
    let mut names: Vec<String> = listing.entries.iter().map(|e| e.name.clone()).collect();
    names.sort();
    assert_eq!(names, vec![".env".to_string(), "app.jar".to_string()]);
}

/// 远端路径填的是已存在的目录、又没带结尾的 `/`：文件必须落在「目录/本地文件名」，
/// 临时文件也必须建在该目录里。曾经临时文件按用户填的路径算、建在上一级，
/// 替换时被 `mv` 挪进目录、留成一个隐藏文件，上传却报告成功。
#[test]
fn e2e_upload_into_existing_directory_without_trailing_slash() {
    let _guard = serial();
    let Some(env) = env("upload-into-dir") else {
        return;
    };
    let local = env.work.join("local/data.bin");
    std::fs::write(&local, sample_bytes(FILE_SIZE, 91)).unwrap();
    let dir = env.work.join("remote/site");
    std::fs::create_dir_all(&dir).unwrap();
    let dir_str = dir.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(upload_checkpoint(
        &local,
        &dir_str,
        &env,
        FILE_SIZE as u64,
    )));

    let (result, _) = upload(&env, &local, &dir_str, true, &cp, None);
    result.expect("upload into a directory should succeed");

    let target = dir.join("data.bin");
    assert_same_file(&local, &target);
    assert_eq!(
        cp.lock().unwrap().remote_path,
        target.to_string_lossy(),
        "checkpoint must record the real target"
    );
    let leftovers: Vec<_> = [env.work.join("remote"), dir.clone()]
        .iter()
        .flat_map(|d| std::fs::read_dir(d).unwrap())
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| crate::sftp::is_staging_file(name))
        .collect();
    assert!(
        leftovers.is_empty(),
        "no staging file may be left behind: {leftovers:?}"
    );
}

/// 命令安静的时间超过会话的单次读取超时 / keepalive 间隔（30 秒）时不能被当成超时：
/// 重启类脚本常常先 sleep 再输出。允许的静默时长由 remote_command 自己计时。
#[test]
fn e2e_remote_command_survives_a_quiet_period() {
    /// 略长于会话超时与 keepalive 间隔。
    const QUIET_SECS: u32 = 35;
    let _guard = serial();
    let Some(env) = env("command-quiet") else {
        return;
    };
    let outcome = crate::sftp::run_remote_command(
        &env.config,
        &format!("sleep {QUIET_SECS}; echo 完成 {{file_name}}"),
        &crate::sftp::CommandContext {
            file_name: "a b.jar".into(),
            ..Default::default()
        },
        &AtomicBool::new(false),
        &Arc::new(Mutex::new(None)),
        |_| {},
    )
    .expect("command should run");
    assert!(
        !outcome.timed_out,
        "a quiet command must not be reported as timed out"
    );
    assert_eq!(outcome.exit_code, Some(0));
    assert_eq!(outcome.output_tail, vec!["完成 a b.jar".to_string()]);
}

/// 变量写在双引号、单引号、命令替换里，对着真实的 shell 验证：值原样出现，文件名里的
/// `$(…)` 和反引号不会被执行。以前写在双引号里的变量会让文件名中的命令在服务器上运行。
#[test]
fn e2e_command_variables_are_data_in_every_quoting_context() {
    let _guard = serial();
    let Some(env) = env("command-variables") else {
        return;
    };
    let marker = env.work.join("remote/injected");
    let hostile = format!(
        "$(touch '{0}')`touch '{0}'`;touch '{0}'.jar",
        marker.display()
    );
    let ctx = crate::sftp::CommandContext {
        remote_dir: "/opt/my app/".into(),
        file_name: hostile.clone(),
        remote_path: "/opt/my app/it's.jar".into(),
        files: vec!["a.jar".into(), "b c.jar".into()],
    };
    let run = |template: &str| {
        crate::sftp::run_remote_command(
            &env.config,
            template,
            &ctx,
            &AtomicBool::new(false),
            &Arc::new(Mutex::new(None)),
            |_| {},
        )
        .expect("command should run")
        .output_tail
    };

    assert_eq!(run("printf '%s\\n' {file_name}"), vec![hostile.clone()]);
    assert_eq!(
        run(r#"echo "done {file_name} end""#),
        vec![format!("done {hostile} end")]
    );
    assert_eq!(run("echo '{remote_path}'"), vec!["/opt/my app/it's.jar"]);
    assert_eq!(run("echo $(basename {remote_path})"), vec!["it's.jar"]);
    // {files}：不在引号里时每个文件名各是一个参数，带空格的也不会被拆开。
    assert_eq!(
        run("printf '[%s]\\n' {files}"),
        vec!["[a.jar]", "[b c.jar]"]
    );
    assert_eq!(run(r#"echo "sent {files}""#), vec!["sent a.jar b c.jar"]);
    // 脚本自己的变量和 stderr 合并仍然正常。
    assert_eq!(run("echo oops >&2; echo $0"), vec!["oops", "resiliss"]);
    assert!(
        !marker.exists(),
        "nothing from the file name may be executed"
    );
}

/// 连接阶段就点了停止：命令不能再发给服务器。以前会先执行、再在读输出的第一圈发现取消，
/// 界面显示「已停止」而命令其实已经跑了。
#[test]
fn e2e_command_cancelled_before_exec_never_runs() {
    let _guard = serial();
    let Some(env) = env("command-cancel-early") else {
        return;
    };
    let marker = env.work.join("remote/should-not-exist");
    let result = crate::sftp::run_remote_command(
        &env.config,
        &format!("touch '{}'", marker.display()),
        &crate::sftp::CommandContext::default(),
        // 模拟「握手还没完成用户就点了停止」：标记在连接建立之前已经置位。
        &AtomicBool::new(true),
        &Arc::new(Mutex::new(None)),
        |_| {},
    );
    assert!(
        result.is_err(),
        "a command stopped before exec must not report an outcome"
    );
    assert!(
        !marker.exists(),
        "the command must not have run on the server"
    );
}

/// 记录一次上传过程中出现过的进度状态，并可在指定进度处执行一个动作（只执行一次）。
fn observing_upload(
    env: &Env,
    local: &Path,
    remote: &str,
    strict: bool,
    checkpoint: &Arc<Mutex<UploadCheckpoint>>,
    at: Option<(u64, Box<dyn Fn() + Send + Sync>)>,
) -> (Result<FinalVerification, UploadError>, Vec<String>) {
    let statuses = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = statuses.clone();
    let fired = AtomicBool::new(false);
    let callbacks = TransferCallbacks {
        on_progress: Box::new(move |done, _total, status, _retries| {
            let mut seen = seen.lock().unwrap();
            if seen.last().map(String::as_str) != Some(status) {
                seen.push(status.to_string());
            }
            if let Some((offset, action)) = &at {
                if done >= *offset && !fired.swap(true, Ordering::Relaxed) {
                    action();
                }
            }
        }),
        on_retry: Box::new(|_, _, _| {}),
        on_activity: Box::new(|| {}),
    };
    let result = upload_with_resume(
        env.config.clone(),
        local,
        remote,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(strict)),
        Arc::new(AbortHandles::default()),
        checkpoint.clone(),
        callbacks,
        SINGLE_CONNECTION,
    );
    let statuses = statuses.lock().unwrap().clone();
    (result, statuses)
}

/// 数据已全部传到临时文件、只差校验和替换时被打断（取消、退出、断网）：再次开始必须直接补完
/// 剩下的步骤，不能把完整的临时文件当成「无可续传进度」删掉重传。
#[test]
fn e2e_fully_staged_upload_only_needs_verify_and_replace() {
    let _guard = serial();
    let Some(env) = env("staged-complete") else {
        return;
    };
    let local = env.work.join("local/app.jar");
    let data = sample_bytes(FILE_SIZE, 101);
    std::fs::write(&local, &data).unwrap();
    let remote = env.work.join("remote/app.jar");
    let remote_str = remote.to_string_lossy().to_string();
    let part = PathBuf::from(crate::sftp::staging_path(&remote_str));
    std::fs::write(&part, &data).unwrap();
    let mut checkpoint = upload_checkpoint(&local, &remote_str, &env, FILE_SIZE as u64);
    checkpoint.uploaded_bytes = FILE_SIZE as u64;
    checkpoint.verified_bytes = FILE_SIZE as u64;
    let cp = Arc::new(Mutex::new(checkpoint));

    let (result, first_offset) = upload(&env, &local, &remote_str, false, &cp, None);
    result.expect("verify + replace should succeed");
    assert_eq!(first_offset, FILE_SIZE as u64, "no data may be sent again");
    assert_same_file(&local, &remote);
    assert!(!part.exists());
}

/// 逐块校验只证明每一块「写完那一刻」是对的。之后远端数据若被破坏（服务器崩溃丢了未落盘的数据、
/// 别的程序改写了临时文件），每一块都早已通过校验，文件大小也对，只有最终的整文件哈希能发现。
/// 以前可靠模式在这种情况下会跳过整文件哈希并报告「校验通过」。
#[test]
fn e2e_final_hash_catches_damage_after_chunks_were_verified() {
    let _guard = serial();
    let Some(env) = env("late-damage") else {
        return;
    };
    let local = env.work.join("local/late.bin");
    std::fs::write(&local, sample_bytes(FILE_SIZE, 111)).unwrap();
    let remote = env.work.join("remote/late.bin");
    let remote_str = remote.to_string_lossy().to_string();
    let part = PathBuf::from(crate::sftp::staging_path(&remote_str));
    let cp = Arc::new(Mutex::new(upload_checkpoint(
        &local,
        &remote_str,
        &env,
        FILE_SIZE as u64,
    )));

    // 数据全部写出去之后再把第一块改坏（大小不变）：第一块所在的那一轮此时早已校验过。
    // 不能更早：校验是流水式的，刚写完的一轮可能还没等到服务器的回复，那时改坏会被逐轮校验发现并重传修好。
    let damaged = part.clone();
    let damage = Box::new(move || {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&damaged)
            .expect("staging file exists while uploading");
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(&[0_u8; 4096]).unwrap();
    });
    let (result, _) = observing_upload(
        &env,
        &local,
        &remote_str,
        true,
        &cp,
        Some((FILE_SIZE as u64, damage)),
    );
    assert!(
        matches!(result, Err(UploadError::HashMismatch)),
        "a strict upload must not report success for a damaged file: {result:?}"
    );
    assert!(
        !remote.exists(),
        "a file that failed verification must never be promoted"
    );
}

/// 记录一次传输里外壳收到的全部通知；可在进度到达某个位置时请求取消（只触发一次）。
struct RecordingObserver {
    updates: Mutex<Vec<crate::runner::TransferUpdate>>,
    notifications: Mutex<Vec<String>>,
    cancel_at: Option<(u64, Arc<AtomicBool>)>,
}

impl RecordingObserver {
    fn new(cancel_at: Option<(u64, Arc<AtomicBool>)>) -> Arc<Self> {
        Arc::new(Self {
            updates: Mutex::new(Vec::new()),
            notifications: Mutex::new(Vec::new()),
            cancel_at,
        })
    }

    fn last(&self) -> crate::runner::TransferUpdate {
        self.updates
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("at least one update")
    }

    fn statuses(&self) -> Vec<String> {
        let mut seen: Vec<String> = Vec::new();
        for update in self.updates.lock().unwrap().iter() {
            if seen.last() != Some(&update.status) {
                seen.push(update.status.clone());
            }
        }
        seen
    }
}

impl crate::runner::TransferObserver for RecordingObserver {
    fn update(&self, update: crate::runner::TransferUpdate) {
        if let Some((at, cancel)) = &self.cancel_at {
            if update.transferred_bytes >= *at {
                cancel.store(true, Ordering::Relaxed);
            }
        }
        self.updates.lock().unwrap().push(update);
    }
    fn retry(&self, _notice: crate::runner::RetryNotice) {}
    fn notify(&self, title: &str, _body: &str) {
        self.notifications.lock().unwrap().push(title.to_string());
    }
}

/// 图形界面「开始传输」背后的完整流程，不经过窗口直接跑一遍：
/// 开始方案 → 运行 → 中途取消（断点留下）→ 再次开始（在原断点上接着传）→ 完成（断点清除、写历史、通知）。
/// 这段流程以前写在界面的命令里，只能在真实窗口里手动验证。
#[test]
fn e2e_runner_drives_start_cancel_resume_and_finish_without_a_window() {
    use crate::job::{plan_download, plan_upload, ChangedSource, TransferSpec};
    use crate::runner::{run_transfer, status, Download, RunOptions, TransferControls, Upload};

    let _guard = serial();
    let Some(env) = env("runner") else {
        return;
    };
    let local = env.work.join("local/runner.bin");
    std::fs::write(&local, sample_bytes(FILE_SIZE, 118)).unwrap();
    let local_str = local.to_string_lossy().to_string();
    let remote = env.work.join("remote/runner.bin");
    let remote_str = remote.to_string_lossy().to_string();
    let upload_spec = TransferSpec {
        config: &env.config,
        key_path: None,
        changed_source: ChangedSource::Refuse,
        local_path: &local_str,
        remote_path: &remote_str,
        force_overwrite: false,
    };
    let run_upload = |cancel_at: Option<u64>| {
        let mut plan = plan_upload(&upload_spec).expect("plan");
        let stale_remote_part = plan.commit().expect("commit");
        let resumed_from = plan.checkpoint.uploaded_bytes;
        let controls = TransferControls::default();
        let observer = RecordingObserver::new(cancel_at.map(|at| (at, controls.cancel.clone())));
        let finished = run_transfer::<Upload>(
            RunOptions {
                config: plan.config.clone(),
                local_path: local_str.clone(),
                remote_path: plan.resolved_remote_path.clone(),
                resume: plan.resume,
                strict_chunk_verify: true,
                connections: SINGLE_CONNECTION,
                report_per_file: true,
                stale_remote_part,
            },
            controls,
            Arc::new(Mutex::new(plan.checkpoint)),
            observer.clone(),
        );
        (finished, resumed_from, observer)
    };

    // 第一次：传到一半取消。
    let (finished, _, observer) = run_upload(Some(CANCEL_AT));
    assert!(!finished);
    assert_eq!(observer.last().status, status::CANCELLED);
    assert!(
        observer.notifications.lock().unwrap().is_empty(),
        "a cancel is not announced"
    );
    let saved = crate::checkpoint::list_checkpoints();
    assert_eq!(saved.len(), 1, "the cancelled upload keeps its checkpoint");
    assert!(saved[0].uploaded_bytes >= CANCEL_AT);
    assert!(!remote.exists(), "nothing is promoted before verification");

    // 第二次：同一个任务，接着传完。
    let (finished, resumed_from, observer) = run_upload(None);
    assert!(finished);
    assert!(resumed_from >= CANCEL_AT, "resumed from {resumed_from}");
    let done = observer.last();
    assert_eq!(done.status, status::COMPLETED);
    assert_eq!(done.transferred_bytes, FILE_SIZE as u64);
    assert!(
        done.verify_summary.is_some(),
        "completion says how it was verified"
    );
    let statuses = observer.statuses();
    assert!(
        statuses.contains(&status::VERIFYING.to_string()),
        "{statuses:?}"
    );
    assert_eq!(
        *observer.notifications.lock().unwrap(),
        vec!["ResiliSSH".to_string()]
    );
    assert!(
        crate::checkpoint::list_checkpoints().is_empty(),
        "a finished task leaves no checkpoint"
    );
    assert_same_file(&local, &remote);
    let history = crate::history::list_history().expect("history");
    let outcomes: Vec<(&str, &str)> = history
        .iter()
        .map(|entry| (entry.direction.as_str(), entry.status.as_str()))
        .collect();
    assert_eq!(
        outcomes,
        vec![("upload", "completed"), ("upload", "cancelled")]
    );

    // 下载走同一个运行函数：下回来的文件与原文件一致，断点同样清除。
    let back = env.work.join("local/runner-back.bin");
    let back_str = back.to_string_lossy().to_string();
    let mut plan = plan_download(&TransferSpec {
        config: &env.config,
        key_path: None,
        changed_source: ChangedSource::Refuse,
        local_path: &back_str,
        remote_path: &remote_str,
        force_overwrite: false,
    })
    .expect("plan download");
    plan.commit().expect("commit download");
    let observer = RecordingObserver::new(None);
    let finished = run_transfer::<Download>(
        RunOptions {
            config: plan.config.clone(),
            local_path: back_str.clone(),
            remote_path: plan.checkpoint.remote_path.clone(),
            resume: plan.resume,
            strict_chunk_verify: true,
            connections: SINGLE_CONNECTION,
            // 批量中的文件：不逐个写历史、不逐个通知。
            report_per_file: false,
            stale_remote_part: None,
        },
        TransferControls::default(),
        Arc::new(Mutex::new(plan.checkpoint)),
        observer.clone(),
    );
    assert!(finished);
    assert_eq!(observer.last().status, status::COMPLETED);
    assert!(observer.notifications.lock().unwrap().is_empty());
    assert!(crate::download_checkpoint::list_download_checkpoints().is_empty());
    assert_same_file(&local, &back);
    assert_eq!(
        crate::history::list_history().expect("history").len(),
        2,
        "a file inside a batch is not recorded on its own"
    );
}

/// 测试用的小内存盘：挂载后只有十几 MB，用来真实地制造「服务器磁盘写满」。离开作用域时卸载。
struct RamDisk {
    device: String,
    mount: PathBuf,
}

impl RamDisk {
    /// 512 字节扇区的数量；32768 个扇区是 16 MB。
    const SECTORS: u32 = 32768;

    fn create(name: &str) -> Self {
        let run = |program: &str, args: &[&str]| {
            let output = std::process::Command::new(program)
                .args(args)
                .output()
                .unwrap_or_else(|e| panic!("{program} failed to start: {e}"));
            assert!(
                output.status.success(),
                "{program} {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        let device = run(
            "/usr/bin/hdiutil",
            &["attach", "-nomount", &format!("ram://{}", Self::SECTORS)],
        );
        run(
            "/usr/sbin/diskutil",
            &["erasevolume", "HFS+", name, &device],
        );
        Self {
            device,
            mount: PathBuf::from("/Volumes").join(name),
        }
    }
}

impl Drop for RamDisk {
    fn drop(&mut self) {
        let _ = std::process::Command::new("/usr/bin/hdiutil")
            .args(["detach", &self.device, "-force"])
            .output();
    }
}

/// 服务器磁盘写满：OpenSSH 只回一个笼统的「失败」，以前被当成瞬时错误无限重试
/// （每轮重传几 MB 再失败）。现在必须查出真实原因并停下，已传的部分留作断点。
#[test]
fn e2e_upload_stops_when_the_server_disk_is_full() {
    let _guard = serial();
    let Some(env) = env("disk-full") else {
        return;
    };
    let disk = RamDisk::create(&format!("resiliss-e2e-full-{}", std::process::id()));
    // 比整个内存盘还大，一定写不完。
    let size = (RamDisk::SECTORS as usize) * 512 + 8 * MB as usize;
    let local = env.work.join("local/too-big.bin");
    std::fs::write(&local, sample_bytes(size, 117)).unwrap();
    let remote_str = disk.mount.join("too-big.bin").to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(upload_checkpoint(
        &local,
        &remote_str,
        &env,
        size as u64,
    )));

    // 回归保护：万一又变回无限重试，重试几次后取消，让测试以断言失败结束而不是挂住。
    const RETRIES_BEFORE_GIVING_UP: u32 = 4;
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let result = upload_with_resume(
        env.config.clone(),
        &local,
        &remote_str,
        cancel,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AbortHandles::default()),
        cp.clone(),
        TransferCallbacks {
            on_progress: Box::new(|_, _, _, _| {}),
            on_retry: Box::new(move |count, _, _| {
                if count >= RETRIES_BEFORE_GIVING_UP {
                    flag.store(true, Ordering::Relaxed);
                }
            }),
            on_activity: Box::new(|| {}),
        },
        SINGLE_CONNECTION,
    );
    let error = result.expect_err("an upload larger than the disk cannot succeed");
    assert!(
        matches!(error, UploadError::RemoteStorageFull { .. }),
        "a full disk must stop the upload with its real cause: {error:?}"
    );
    let failure = error.failure();
    assert_eq!(failure.code, "remote_storage_full");
    assert!(!failure.retryable);
    assert!(
        cp.lock().unwrap().uploaded_bytes > 0,
        "what was written before the disk filled up stays resumable"
    );
}

/// 服务器能自己算哈希时，可靠模式也一定做整文件哈希（不占带宽），并如实上报校验方式。
#[test]
fn e2e_strict_upload_and_download_end_with_whole_file_hash() {
    let _guard = serial();
    let Some(env) = env("strict-final-hash") else {
        return;
    };
    let local = env.work.join("local/strict.bin");
    std::fs::write(&local, sample_bytes(FILE_SIZE, 116)).unwrap();
    let remote = env.work.join("remote/strict.bin");
    let remote_str = remote.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(upload_checkpoint(
        &local,
        &remote_str,
        &env,
        FILE_SIZE as u64,
    )));
    let (uploaded, _) = observing_upload(&env, &local, &remote_str, true, &cp, None);
    assert_eq!(
        uploaded.expect("strict upload should succeed"),
        FinalVerification::WholeFileHash(crate::sftp::sha256_of(&std::fs::read(&local).unwrap()))
    );

    let back = env.work.join("local/strict-back.bin");
    let back_str = back.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(download_checkpoint(
        &env,
        &remote_str,
        &back_str,
        FILE_SIZE as u64,
    )));
    // download() 这个辅助函数固定使用可靠模式。
    let (downloaded, _) = download(&env, &remote_str, &back_str, &cp, None);
    assert_eq!(
        downloaded.expect("strict download should succeed"),
        FinalVerification::WholeFileHash(crate::sftp::sha256_of(&std::fs::read(&local).unwrap()))
    );
    assert_same_file(&local, &back);
}

/// 只开放 SFTP 的服务器必须立刻给出确定结论，而不是让每个辅助命令各自等到超时。
#[test]
#[ignore = "requires the SFTP-only test sshd; run with --ignored"]
fn e2e_sftp_only_exec_probe_is_fast_and_definite() {
    assert_eq!(std::env::var("RESILISS_E2E_SFTP_ONLY").as_deref(), Ok("1"));
    let _guard = serial();
    let env = env("sftp-only-probe").expect("SFTP-only test environment required");
    let (session, _) = crate::sftp::connect_session(&env.config).expect("connect");
    let asked = std::time::Instant::now();
    assert_eq!(
        crate::sftp::probe_exec(&session),
        crate::sftp::ExecSupport::Unavailable
    );
    // 没有改会话超时：结论必须来自服务器的答复，而不是等出来的。
    assert!(
        asked.elapsed() < SFTP_ONLY_ANSWER_LIMIT,
        "probe took {:?}",
        asked.elapsed()
    );
}

/// 只开放 SFTP 的服务器上，一次完整的可靠模式上传（新文件）应当正常完成，
/// 且不会在「服务器端哈希」「原子替换」这些做不了的步骤上空等。
#[test]
#[ignore = "requires the SFTP-only test sshd; run with --ignored"]
fn e2e_sftp_only_strict_upload_completes_without_waiting_on_commands() {
    assert_eq!(std::env::var("RESILISS_E2E_SFTP_ONLY").as_deref(), Ok("1"));
    let _guard = serial();
    let env = env("sftp-only-upload").expect("SFTP-only test environment required");
    let local = env.work.join("local/plain.bin");
    std::fs::write(&local, sample_bytes(FILE_SIZE, 113)).unwrap();
    let remote = env.work.join("remote/plain.bin");
    let remote_str = remote.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(upload_checkpoint(
        &local,
        &remote_str,
        &env,
        FILE_SIZE as u64,
    )));
    let started = std::time::Instant::now();
    let (result, _) = observing_upload(&env, &local, &remote_str, true, &cp, None);
    // 服务器算不了哈希、这次又是一口气传完的：允许只凭逐块校验完成，并且如实上报。
    assert_eq!(
        result.expect("upload to an SFTP-only server should succeed"),
        FinalVerification::ChunksOnly
    );
    assert_same_file(&local, &remote);
    assert!(
        started.elapsed() < SFTP_ONLY_UPLOAD_LIMIT,
        "upload took {:?}",
        started.elapsed()
    );
}

/// 只开放 SFTP 的服务器上，可靠模式的下载一口气传完时不必把远端文件再读一遍：
/// 本地文件与每块收到时记下的哈希比对通过即可，并且如实上报没有做整文件哈希。
#[test]
#[ignore = "requires the SFTP-only test sshd; run with --ignored"]
fn e2e_sftp_only_strict_download_is_proven_from_received_blocks() {
    assert_eq!(std::env::var("RESILISS_E2E_SFTP_ONLY").as_deref(), Ok("1"));
    let _guard = serial();
    let env = env("sftp-only-download").expect("SFTP-only test environment required");
    let remote = env.work.join("remote/plain.bin");
    std::fs::write(&remote, sample_bytes(FILE_SIZE, 114)).unwrap();
    let remote_str = remote.to_string_lossy().to_string();
    let local = env.work.join("local/plain.bin");
    let local_str = local.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(download_checkpoint(
        &env,
        &remote_str,
        &local_str,
        FILE_SIZE as u64,
    )));
    let (result, _) = download(&env, &remote_str, &local_str, &cp, None);
    assert_eq!(
        result.expect("download from an SFTP-only server should succeed"),
        FinalVerification::ChunksOnly
    );
    assert_same_file(&local, &remote);
}

/// 目标已存在、服务器又只开放 SFTP：必须在发送任何数据之前就停下，预检也要给出同样的结论。
/// 以前要等整个文件传完并校验完，才在最后的替换步骤报错。
#[test]
#[ignore = "requires the SFTP-only test sshd; run with --ignored"]
fn e2e_sftp_only_existing_target_is_refused_before_any_data_is_sent() {
    assert_eq!(std::env::var("RESILISS_E2E_SFTP_ONLY").as_deref(), Ok("1"));
    let _guard = serial();
    let env = env("sftp-only-existing").expect("SFTP-only test environment required");
    let local = env.work.join("local/new.bin");
    std::fs::write(&local, sample_bytes(FILE_SIZE, 114)).unwrap();
    let remote = env.work.join("remote/existing.bin");
    let remote_str = remote.to_string_lossy().to_string();
    let old = sample_bytes(4096, 115);
    std::fs::write(&remote, &old).unwrap();

    let probe = crate::probe::probe_remote_upload(crate::probe::ProbeUploadRequest {
        connection: connection_request(&env),
        local_path: local.to_string_lossy().into_owned(),
        remote_path: remote_str.clone(),
    })
    .expect("preflight itself should succeed");
    assert_eq!(probe.action, "replace_unavailable");

    let cp = Arc::new(Mutex::new(upload_checkpoint(
        &local,
        &remote_str,
        &env,
        FILE_SIZE as u64,
    )));
    let (result, statuses) = observing_upload(&env, &local, &remote_str, true, &cp, None);
    assert!(
        matches!(result, Err(UploadError::InvalidRemotePath(_))),
        "{result:?}"
    );
    assert!(
        !statuses.iter().any(|s| s == "uploading"),
        "no data may be sent: {statuses:?}"
    );
    assert_eq!(
        std::fs::read(&remote).unwrap(),
        old,
        "original must survive"
    );
    assert!(
        !Path::new(&crate::sftp::staging_path(&remote_str)).exists(),
        "no staging file may be left behind"
    );
}

/// 本机回环上一次探测只要几毫秒；留足余量，但远小于会话的单次操作超时（约 30 秒）。
const SFTP_ONLY_ANSWER_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
/// 几 MB 的文件在本机回环上一两秒传完；任何一步落到「等超时」都会超过这个上限。
const SFTP_ONLY_UPLOAD_LIMIT: std::time::Duration = std::time::Duration::from_secs(15);

/// 上传途中本地文件被改写（如构建脚本重新生成了产物）：各块来自不同版本、逐块校验却都能通过，
/// 必须以明确的错误结束，目标路径上不能出现这个拼出来的文件。
#[test]
fn e2e_upload_stops_when_local_file_changes_midway() {
    let _guard = serial();
    let Some(env) = env("local-changed") else {
        return;
    };
    let local = env.work.join("local/build.bin");
    std::fs::write(&local, sample_bytes(FILE_SIZE, 121)).unwrap();
    let remote = env.work.join("remote/build.bin");
    let remote_str = remote.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(upload_checkpoint(
        &local,
        &remote_str,
        &env,
        FILE_SIZE as u64,
    )));

    let rewritten = local.clone();
    let rewrite =
        Box::new(move || std::fs::write(&rewritten, sample_bytes(FILE_SIZE, 122)).unwrap());
    let (result, _) = observing_upload(
        &env,
        &local,
        &remote_str,
        true,
        &cp,
        Some((CANCEL_AT, rewrite)),
    );
    assert!(
        matches!(result, Err(UploadError::LocalFileChanged)),
        "{result:?}"
    );
    assert!(
        !remote.exists(),
        "a file stitched from two versions must never reach the target path"
    );
}

/// 文件夹里常有空文件（`__init__.py`、`.gitkeep`）：下载必须和上传一样支持，而不是逐个报错。
#[test]
fn e2e_download_empty_file() {
    let _guard = serial();
    let Some(env) = env("download-empty") else {
        return;
    };
    let remote = env.work.join("remote/__init__.py");
    std::fs::write(&remote, b"").unwrap();
    let remote_str = remote.to_string_lossy().to_string();
    let local = env.work.join("local/__init__.py");
    let local_str = local.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(download_checkpoint(
        &env,
        &remote_str,
        &local_str,
        0,
    )));

    let (result, _) = download(&env, &remote_str, &local_str, &cp, None);
    result.expect("empty file download should succeed");
    assert_eq!(std::fs::read(&local).unwrap(), b"");
    assert!(!PathBuf::from(crate::sftp::staging_path(&local_str)).exists());
}

/// 续传前远端文件已被换成另一个版本：已下载的部分不能再用，必须明确报错而不是接着拼。
#[test]
fn e2e_download_stops_when_remote_file_changed_since_checkpoint() {
    let _guard = serial();
    let Some(env) = env("remote-changed") else {
        return;
    };
    let remote = env.work.join("remote/data.tar");
    std::fs::write(&remote, sample_bytes(FILE_SIZE, 131)).unwrap();
    let remote_str = remote.to_string_lossy().to_string();
    let local = env.work.join("local/data.tar");
    let local_str = local.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(download_checkpoint(
        &env,
        &remote_str,
        &local_str,
        FILE_SIZE as u64,
    )));

    let (first, _) = download(&env, &remote_str, &local_str, &cp, Some(CANCEL_AT));
    assert!(
        matches!(first, Err(DownloadError::Cancelled)),
        "first run should be cancelled"
    );
    // 同样大小、不同内容；把修改时间拨到明显不同，避免与第一次写入落在同一秒。
    std::fs::write(&remote, sample_bytes(FILE_SIZE, 132)).unwrap();
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(120);
    std::fs::File::options()
        .write(true)
        .open(&remote)
        .unwrap()
        .set_modified(later)
        .unwrap();

    let (second, _) = download(&env, &remote_str, &local_str, &cp, None);
    assert!(
        matches!(second, Err(DownloadError::RemoteFileChanged)),
        "{second:?}"
    );
    assert!(!local.exists(), "no file may appear at the destination");
}

/// 连续的短操作复用同一条连接：测试连接之后的预检、浏览不应各自重新握手。
#[test]
fn e2e_short_operations_reuse_one_connection() {
    let _guard = serial();
    let Some(env) = env("pool") else { return };
    crate::sftp::test_connection(&env.config).expect("test connection");
    assert!(
        crate::sftp::session_pool_has_idle(),
        "a successful test must leave a warm session"
    );
    let listing =
        crate::sftp::list_remote_directory(&env.config, Some(&env.work.to_string_lossy()))
            .expect("listing on the warm session");
    assert!(listing.entries.iter().any(|e| e.name == "remote"));
    assert!(
        crate::sftp::session_pool_has_idle(),
        "the session must be handed back after the operation"
    );
    // 换了凭据（这里是另一个用户名）就不能复用别人的会话。
    let mut other = env.config.clone();
    other.username = format!("{}-other", other.username);
    assert!(crate::sftp::list_remote_directory(&other, None).is_err());
    assert!(
        crate::sftp::session_pool_has_idle(),
        "a mismatching request must not consume the warm session"
    );
}

/// 用户报告的卡顿来源：测试连接、预检、传输各自握手一次。现在整条链路——以及批量里的下一个文件——
/// 都接着用同一条连接，活动日志里只应出现一次「已连接」；这条连接上的 SFTP 通道也只开一次，
/// 测试、准备、校验、替换各步不再各开各关（每次四个网络往返）。
#[test]
fn e2e_test_then_transfer_then_next_file_share_one_connection() {
    let _guard = serial();
    let Some(env) = env("pool-transfer") else {
        return;
    };
    let connects = || {
        crate::activity::entries()
            .iter()
            .filter(|entry| matches!(entry.category, crate::activity::Category::Connect))
            .count()
    };
    let channels = || crate::sftp::SFTP_CHANNELS_OPENED.load(Ordering::Relaxed);
    crate::activity::clear();
    let channels_before = channels();
    crate::sftp::test_connection(&env.config).expect("test connection");
    for name in ["a.bin", "b.bin"] {
        let local = env.work.join("local").join(name);
        std::fs::write(&local, sample_bytes(2 * MB as usize, 141)).unwrap();
        let remote = env.work.join("remote").join(name);
        let remote_str = remote.to_string_lossy().to_string();
        let cp = Arc::new(Mutex::new(upload_checkpoint(
            &local,
            &remote_str,
            &env,
            2 * MB,
        )));
        let (result, _) = upload(&env, &local, &remote_str, true, &cp, None);
        result.expect("upload on the warm session");
        assert_same_file(&local, &remote);
    }
    assert_eq!(
        connects(),
        1,
        "test + two uploads must run over a single SSH connection"
    );
    assert_eq!(
        channels() - channels_before,
        1,
        "every step on that connection must share one SFTP channel"
    );
}

/// 大到足以启用并行的文件大小（不是块大小的整数倍，覆盖末尾不满一块的情况）。
const PARALLEL_FILE_SIZE: usize = (40 * MB + 123_457) as usize;
const PARALLEL_CONNECTIONS: usize = 4;

/// 并行上传：返回结果，以及传输过程中同时存在的连接数峰值。
fn parallel_upload(
    env: &Env,
    local: &Path,
    remote: &str,
    strict: bool,
    checkpoint: &Arc<Mutex<UploadCheckpoint>>,
    cancel_at: Option<u64>,
) -> (Result<FinalVerification, UploadError>, usize) {
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let aborts = Arc::new(AbortHandles::default());
    let watched = aborts.clone();
    let peak = Arc::new(AtomicU64::new(0));
    let peak_seen = peak.clone();
    let callbacks = TransferCallbacks {
        on_progress: Box::new(move |done, _total, _status, _retries| {
            peak_seen.fetch_max(watched.count() as u64, Ordering::Relaxed);
            if cancel_at.is_some_and(|at| done >= at) {
                flag.store(true, Ordering::Relaxed);
            }
        }),
        on_retry: Box::new(|_, _, _| {}),
        on_activity: Box::new(|| {}),
    };
    let result = upload_with_resume(
        env.config.clone(),
        local,
        remote,
        cancel,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(strict)),
        aborts,
        checkpoint.clone(),
        callbacks,
        PARALLEL_CONNECTIONS,
    );
    (result, peak.load(Ordering::Relaxed) as usize)
}

/// 多条连接同时传一个文件的不同部分：结果必须逐字节一致，中途取消后续传只补没传完的部分。
#[test]
fn e2e_parallel_upload_and_resume() {
    let _guard = serial();
    let Some(env) = env("parallel-upload") else {
        return;
    };
    let local = env.work.join("local/big.iso");
    std::fs::write(&local, sample_bytes(PARALLEL_FILE_SIZE, 151)).unwrap();
    let remote = env.work.join("remote/big.iso");
    let remote_str = remote.to_string_lossy().to_string();
    let part = PathBuf::from(crate::sftp::staging_path(&remote_str));
    let cp = Arc::new(Mutex::new(upload_checkpoint(
        &local,
        &remote_str,
        &env,
        PARALLEL_FILE_SIZE as u64,
    )));

    let (first, peak) = parallel_upload(&env, &local, &remote_str, true, &cp, Some(20 * MB));
    assert!(
        matches!(first, Err(UploadError::Cancelled)),
        "first run should be cancelled: {first:?}"
    );
    assert!(
        peak > 1,
        "a large file must use more than one connection (peak {peak})"
    );
    let (done_before, ranges) = {
        let cp = cp.lock().unwrap();
        (cp.verified_bytes, cp.done_ranges.ranges().len())
    };
    // 取消点按「含各连接正在传的那一块」的进度触发，已完成并记入断点的会略少于它。
    assert!(
        done_before >= 10 * MB && done_before < PARALLEL_FILE_SIZE as u64,
        "partial progress: {done_before}"
    );
    assert!(ranges > 1, "parallel progress is not one contiguous prefix");
    assert!(
        part.exists() && !remote.exists(),
        "data lives in the staging file until verified"
    );

    let (second, _) = parallel_upload(&env, &local, &remote_str, true, &cp, None);
    second.expect("resumed parallel upload should succeed");
    assert_same_file(&local, &remote);
    assert!(!part.exists());
}

/// 快速模式的并行上传靠最后的整文件哈希把关（由服务器计算，不把文件读回来）。
#[test]
fn e2e_parallel_upload_fast_mode() {
    let _guard = serial();
    let Some(env) = env("parallel-fast") else {
        return;
    };
    let local = env.work.join("local/fast.iso");
    std::fs::write(&local, sample_bytes(PARALLEL_FILE_SIZE, 161)).unwrap();
    let remote = env.work.join("remote/fast.iso");
    let remote_str = remote.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(upload_checkpoint(
        &local,
        &remote_str,
        &env,
        PARALLEL_FILE_SIZE as u64,
    )));
    let (result, _) = parallel_upload(&env, &local, &remote_str, false, &cp, None);
    result.expect("parallel fast upload should succeed");
    assert_same_file(&local, &remote);
}

#[test]
fn e2e_parallel_download_and_resume() {
    let _guard = serial();
    let Some(env) = env("parallel-download") else {
        return;
    };
    let remote = env.work.join("remote/dump.sql");
    std::fs::write(&remote, sample_bytes(PARALLEL_FILE_SIZE, 171)).unwrap();
    let remote_str = remote.to_string_lossy().to_string();
    let local = env.work.join("local/dump.sql");
    let local_str = local.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(download_checkpoint(
        &env,
        &remote_str,
        &local_str,
        PARALLEL_FILE_SIZE as u64,
    )));

    let run = |cancel_at: Option<u64>| {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let callbacks = TransferCallbacks {
            on_progress: Box::new(move |done, _total, _status, _retries| {
                if cancel_at.is_some_and(|at| done >= at) {
                    flag.store(true, Ordering::Relaxed);
                }
            }),
            on_retry: Box::new(|_, _, _| {}),
            on_activity: Box::new(|| {}),
        };
        download_with_resume(
            env.config.clone(),
            &remote_str,
            &local_str,
            cancel,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AbortHandles::default()),
            cp.clone(),
            callbacks,
            PARALLEL_CONNECTIONS,
        )
    };
    let first = run(Some(20 * MB));
    assert!(
        matches!(first, Err(DownloadError::Cancelled)),
        "first run should be cancelled: {first:?}"
    );
    assert!(
        cp.lock().unwrap().done_ranges.ranges().len() > 1,
        "parallel progress is not one contiguous prefix"
    );
    assert!(
        !local.exists(),
        "no half-downloaded file at the destination"
    );
    run(None).expect("resumed parallel download should succeed");
    assert_same_file(&remote, &local);
}

/// 校验改由服务器自己算哈希后，这条路必须真的走得通——否则会一声不响地退回「读回来比对」，
/// 功能没坏但流量翻倍，没人会发现。
#[test]
fn e2e_server_side_hashing_matches_local() {
    use sha2::{Digest, Sha256};
    let _guard = serial();
    let Some(env) = env("remote-hash") else {
        return;
    };
    let file = env.work.join("remote/hash me.bin");
    let data = sample_bytes(FILE_SIZE, 181);
    std::fs::write(&file, &data).unwrap();
    let path = file.to_string_lossy().to_string();
    let (session, _) = crate::sftp::connect_session(&env.config).expect("connect");
    let never = AtomicBool::new(false);

    let whole = crate::sftp::remote_file_sha256(&session, &path, FILE_SIZE as u64, &never)
        .expect("whole-file hash");
    assert_eq!(whole.as_slice(), Sha256::digest(&data).as_slice());

    let mut hasher = crate::sftp::BlockHasher::start(&session, &path).expect("block hasher");
    // 中间的整块、以及末尾不满一块的那一段。
    let tail_start = 5 * MB as usize;
    for (offset, len) in [
        (2 * MB as usize, MB as usize),
        (tail_start, FILE_SIZE - tail_start),
    ] {
        let hash = hasher
            .hash(offset as u64, len as u64, &never)
            .expect("block hash");
        assert_eq!(
            hash.as_slice(),
            Sha256::digest(&data[offset..offset + len]).as_slice(),
            "block at {offset}"
        );
    }
}

/// 把 `data` 中从 `at` 起的 `len` 字节改掉，得到「只改了一小部分的新版本」。
fn altered(data: &[u8], at: usize, len: usize) -> Vec<u8> {
    let mut changed = data.to_vec();
    for byte in &mut changed[at..at + len] {
        *byte = byte.wrapping_add(1);
    }
    changed
}

/// 本次传输实际发送/接收了多少字节（按首次与最后一次进度之差估算）。
fn transferred_bytes<F: FnOnce(Box<dyn Fn(u64, u64, &str, u32) + Send + Sync>)>(run: F) -> u64 {
    let first = Arc::new(AtomicU64::new(u64::MAX));
    let last = Arc::new(AtomicU64::new(0));
    let (first_seen, last_seen) = (first.clone(), last.clone());
    run(Box::new(move |done, _total, _status, _retries| {
        let _ = first_seen.compare_exchange(u64::MAX, done, Ordering::Relaxed, Ordering::Relaxed);
        last_seen.fetch_max(done, Ordering::Relaxed);
    }));
    last.load(Ordering::Relaxed)
        .saturating_sub(first.load(Ordering::Relaxed))
}

/// 目标位置已有旧版本、新版本只改了其中一块：只应传变化的部分，结果仍须逐字节一致。
#[test]
fn e2e_upload_sends_only_changed_blocks() {
    const SIZE: usize = (12 * MB + 4321) as usize;
    let _guard = serial();
    let Some(env) = env("delta-upload") else {
        return;
    };
    let old = sample_bytes(SIZE, 191);
    let new = altered(&old, 5 * MB as usize + 100, 1000);
    let remote = env.work.join("remote/image.raw");
    std::fs::write(&remote, &old).unwrap();
    let local = env.work.join("local/image.raw");
    std::fs::write(&local, &new).unwrap();
    let remote_str = remote.to_string_lossy().to_string();
    let cp = Arc::new(Mutex::new(upload_checkpoint(
        &local,
        &remote_str,
        &env,
        SIZE as u64,
    )));

    let sent = transferred_bytes(|on_progress| {
        upload_with_resume(
            env.config.clone(),
            &local,
            &remote_str,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AbortHandles::default()),
            cp.clone(),
            TransferCallbacks {
                on_progress,
                on_retry: Box::new(|_, _, _| {}),
                on_activity: Box::new(|| {}),
            },
            SINGLE_CONNECTION,
        )
        .expect("delta upload should succeed");
    });
    assert_same_file(&local, &remote);
    // 变化的那一块，加上末尾不满一块的部分。
    assert!(
        sent <= 2 * MB,
        "only the changed block and the tail should be sent, got {sent} bytes"
    );
}

#[test]
fn e2e_download_fetches_only_changed_blocks() {
    const SIZE: usize = (12 * MB + 4321) as usize;
    let _guard = serial();
    let Some(env) = env("delta-download") else {
        return;
    };
    let old = sample_bytes(SIZE, 201);
    let new = altered(&old, 7 * MB as usize + 5, 2000);
    let remote = env.work.join("remote/db.dump");
    std::fs::write(&remote, &new).unwrap();
    let local = env.work.join("local/db.dump");
    std::fs::write(&local, &old).unwrap();
    let (remote_str, local_str) = (
        remote.to_string_lossy().to_string(),
        local.to_string_lossy().to_string(),
    );
    let cp = Arc::new(Mutex::new(download_checkpoint(
        &env,
        &remote_str,
        &local_str,
        SIZE as u64,
    )));

    let received = transferred_bytes(|on_progress| {
        download_with_resume(
            env.config.clone(),
            &remote_str,
            &local_str,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AbortHandles::default()),
            cp.clone(),
            TransferCallbacks {
                on_progress,
                on_retry: Box::new(|_, _, _| {}),
                on_activity: Box::new(|| {}),
            },
            SINGLE_CONNECTION,
        )
        .expect("delta download should succeed");
    });
    assert_same_file(&remote, &local);
    assert!(
        received <= 2 * MB,
        "only the changed block and the tail should be fetched, got {received} bytes"
    );
}

#[test]
fn e2e_preflight_errors_keep_protocol_identity() {
    use std::os::unix::fs::PermissionsExt;
    let _serial = serial();
    let Some(env) = env("preflight-errors") else {
        return;
    };
    let local = env.work.join("local/source.bin");
    std::fs::write(&local, b"source").unwrap();
    let missing = env.work.join("remote/auth-missing.bin");
    let download = crate::probe::probe_remote_download(crate::probe::ProbeDownloadRequest {
        connection: connection_request(&env),
        local_path: env
            .work
            .join("local/result.bin")
            .to_string_lossy()
            .into_owned(),
        remote_path: missing.to_string_lossy().into_owned(),
    });
    let error = download
        .err()
        .expect("missing remote file must fail preflight");
    assert_eq!(error.failure.code, "remote_not_found");
    assert!(!error.failure.retryable);

    let protected = env.work.join("remote/protected");
    std::fs::create_dir(&protected).unwrap();
    let permissions = std::fs::metadata(&protected).unwrap().permissions();
    std::fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o000)).unwrap();
    let upload = crate::probe::probe_remote_upload(crate::probe::ProbeUploadRequest {
        connection: connection_request(&env),
        local_path: local.to_string_lossy().into_owned(),
        remote_path: protected.join("target.bin").to_string_lossy().into_owned(),
    });
    // 在断言之前恢复测试目录权限，失败也不留下不可清理的测试目录。
    std::fs::set_permissions(&protected, permissions).unwrap();
    let error = upload
        .err()
        .expect("permission failure must not look like an absent destination");
    assert_eq!(error.failure.code, "remote_permission_denied");
    assert!(!error.failure.retryable);
}

/// 连发两个校验请求、之后再依次读回复：两个回复都要在，而且顺序与请求一致。
/// 回归：发请求时曾调用通道的 flush，它在 libssh2 里的含义是丢弃尚未读取的数据——
/// 上一个请求的回复若已到达就被清掉，读到的变成下一个请求的回复。逐个「发完就读」时暴露不出来。
#[test]
fn e2e_block_hasher_answers_queued_requests_in_order() {
    let _guard = serial();
    let Some(env) = env("queued-hash-requests") else {
        return;
    };
    let file = env.work.join("remote/queued.bin");
    let data = sample_bytes(4 * MB as usize, 119);
    std::fs::write(&file, &data).unwrap();
    let (session, _) = crate::sftp::connect_session(&env.config).expect("connect");
    let cancel = AtomicBool::new(false);
    let mut hasher = crate::sftp::BlockHasher::start(&session, &file.to_string_lossy())
        .expect("the test server allows commands");

    hasher.request(0, MB).unwrap();
    // 留出时间让第一个回复到达客户端：它必须在发出第二个请求之后仍然读得到。
    std::thread::sleep(QUEUED_REPLY_ARRIVAL);
    hasher.request(MB, 2 * MB).unwrap();

    let expected = |range: std::ops::Range<usize>| crate::sftp::sha256_of(&data[range]);
    let megabyte = MB as usize;
    assert_eq!(hasher.read_reply(&cancel), Ok(expected(0..megabyte)));
    assert_eq!(
        hasher.read_reply(&cancel),
        Ok(expected(megabyte..3 * megabyte))
    );
}

/// 本机回环上服务器几十毫秒内就能算完 1 MB 并把回复送到。
const QUEUED_REPLY_ARRIVAL: std::time::Duration = std::time::Duration::from_millis(300);

#[test]
fn e2e_missing_staged_download_never_accepts_same_size_old_file() {
    let _guard = serial();
    let Some(env) = env("missing-part") else {
        return;
    };
    let remote = env.work.join("remote/report.pdf");
    std::fs::write(&remote, sample_bytes(FILE_SIZE, 81)).unwrap();
    let remote_str = remote.to_string_lossy().to_string();
    let local = env.work.join("local/report.pdf");
    let old = sample_bytes(FILE_SIZE, 82);
    std::fs::write(&local, &old).unwrap();
    let local_str = local.to_string_lossy().to_string();
    let staging = crate::sftp::staging_path(&local_str);
    let cp = Arc::new(Mutex::new(download_checkpoint(
        &env,
        &remote_str,
        &local_str,
        FILE_SIZE as u64,
    )));

    let result = download_with_resume(
        env.config.clone(),
        &remote_str,
        &local_str,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(true)),
        Arc::new(AbortHandles::default()),
        cp,
        TransferCallbacks {
            on_progress: Box::new(move |_, _, status, _| {
                if status == "committing" {
                    std::fs::rename(&staging, format!("{staging}.moved")).unwrap();
                }
            }),
            on_retry: Box::new(|_, _, _| {}),
            on_activity: Box::new(|| {}),
        },
        SINGLE_CONNECTION,
    );
    assert!(
        matches!(result, Err(DownloadError::LocalIo(_))),
        "{result:?}"
    );
    assert_eq!(std::fs::read(&local).unwrap(), old);
}
