use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

/// 给每次原子写的临时文件一个独一无二的名字。
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 「读出 → 修改 → 写回」必须整体互斥：上传线程、下载线程和界面命令会同时追加历史或改服务器列表，
/// 各自读到旧内容再写回的话，后写的会把先写的那条更新悄悄盖掉。
static STORE_LOCK: Mutex<()> = Mutex::new(());

/// 应用数据只给当前用户读写：里面有服务器地址、用户名、路径和传输历史，钥匙串迁移失败时
/// 还可能暂留明文密码。默认位置的上级目录本身是私有的，但 `RESILISS_DATA_DIR` 可以指到任何地方，
/// 所以权限由自己保证，不依赖上级目录。
const PRIVATE_FILE_MODE: u32 = 0o600;
const PRIVATE_DIR_MODE: u32 = 0o700;

/// 逐级创建目录，新建的每一级都只允许当前用户访问；已存在的目录不改动（可能是用户指定的位置）。
pub(crate) fn create_private_dir(dir: &Path) -> Result<(), String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(PRIVATE_DIR_MODE)
        .create(dir)
        .map_err(|e| e.to_string())
}

/// 同时持有线程锁与进程间文件锁，GUI 和 CLI 的读改写不能相互覆盖。
pub struct StoreGuard {
    _thread: MutexGuard<'static, ()>,
    _file: fs::File,
}

/// 锁文件不能 rename 或删除，否则另一个进程会锁住不同 inode。
fn open_store_lock(dir: &Path) -> Result<fs::File, String> {
    create_private_dir(dir)?;
    let file = fs::OpenOptions::new()
        .mode(PRIVATE_FILE_MODE)
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(".store.lock"))
        .map_err(|e| e.to_string())?;
    loop {
        // SAFETY: 有效文件描述符；flock 不会访问 Rust 内存，文件存活期间持锁。
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(file);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error.to_string());
        }
    }
}

/// 不可重入，只在读改写的最外层取锁，失败时不允许继续进行无锁写入。
pub fn lock_store() -> Result<StoreGuard, String> {
    let thread = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let file = open_store_lock(&app_data_dir())?;
    Ok(StoreGuard {
        _thread: thread,
        _file: file,
    })
}

/// 原子写文件：先写同目录临时文件并 fsync，再 rename 覆盖目标。
/// 断点等关键状态用它持久化——若直接 fs::write 原地截断写，进程在写到一半时
/// 崩溃/掉电会留下损坏的 JSON，加载端解析失败后会静默丢弃全部续传进度。
/// rename 在同一文件系统内是原子操作，保证目标要么是旧内容要么是完整新内容。
pub fn atomic_write(path: &Path, contents: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    // 临时文件与目标同目录，确保 rename 不跨文件系统（跨文件系统 rename 非原子）。
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "invalid checkpoint path".to_string())?;
    // 临时文件名带进程号和序号：两个线程同时写同一个目标时若共用一个临时文件，
    // 内容会交错，再被 rename 成正式文件就是一份损坏的 JSON。
    let sequence = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".{file_name}.{}.{sequence}.tmp",
        std::process::id()
    ));
    let result = (|| {
        let mut f = fs::OpenOptions::new()
            .mode(PRIVATE_FILE_MODE)
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        f.write_all(contents).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        fs::rename(&tmp, path).map_err(|e| e.to_string())?;
        // 内容落盘与目录项落盘是两件事，rename 后同步目录以强化掉电恢复边界。
        if let Some(parent) = path.parent() {
            fs::File::open(parent)
                .and_then(|dir| dir.sync_all())
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// 覆盖数据目录的环境变量：端到端测试用它把断点、已信任指纹等写到临时目录，
/// 不污染用户真实的应用数据；也可用于同时运行多个互不干扰的实例。
pub const DATA_DIR_ENV: &str = "RESILISS_DATA_DIR";

/// 数据目录的名字，与应用同名。
const DATA_DIR_NAME: &str = "ResiliSSH";
/// 2.1 及更早版本用的目录名（项目最初的名字）。
const LEGACY_DATA_DIR_NAME: &str = "sshutil";

pub fn app_data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os(DATA_DIR_ENV).filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    // 每个进程只判断一次：这个函数每次读写数据都会被调用，而目录在运行期间不该再变。
    static DEFAULT_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DEFAULT_DIR
        .get_or_init(|| {
            // 测试进程绝不能碰真实的数据目录：没有指定临时目录的测试一旦在这里改了名，
            // 开发者机器上装着的旧版本就再也找不到自己的数据了。
            #[cfg(test)]
            let base = std::env::temp_dir().join(format!("resiliss-test-{}", std::process::id()));
            #[cfg(not(test))]
            let base = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."));
            adopt_legacy_data_dir(&base)
        })
        .clone()
}

/// 决定用哪个数据目录，必要时把旧名字的目录改成新名字。
///
/// 改名是文件系统的一步操作，不存在「搬了一半」的中间状态。改不成（权限、被别的进程抢先）
/// 就继续用仍然存在的那个，绝不因此从空数据开始——那等于让用户的服务器列表和断点凭空消失。
/// 代价：改名之后若退回旧版本，旧版会在旧名字下新建一个空目录，看不到这里的数据（数据仍在）。
fn adopt_legacy_data_dir(base: &Path) -> PathBuf {
    let current = base.join(DATA_DIR_NAME);
    let legacy = base.join(LEGACY_DATA_DIR_NAME);
    if !legacy.exists() {
        return current;
    }
    if current.exists() {
        // 两个都在：多半是改名后又运行过旧版本。以新目录为准，旧目录原样留着，不自动合并。
        log::warn!(
            "data_dir_both_exist using={} ignored={}",
            current.display(),
            legacy.display()
        );
        return current;
    }
    match fs::rename(&legacy, &current) {
        Ok(()) => {
            log::info!(
                "data_dir_renamed from={} to={}",
                legacy.display(),
                current.display()
            );
            current
        }
        // 图形界面和命令行工具同时首次启动时，另一个进程可能刚刚改完。
        Err(_) if current.exists() => current,
        Err(error) => {
            log::warn!(
                "data_dir_rename_failed keeping={} error={error}",
                legacy.display()
            );
            legacy
        }
    }
}

/// 断点文件所在目录的覆盖值，见 `set_checkpoint_dir`。
static CHECKPOINT_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// 让之后的断点读写改用指定目录（None 恢复默认）。命令行版本给每个传输任务一个独立目录：
/// 图形界面每个方向只有一份断点，命令行若共用它，两边同时使用或连续传不同文件时会互相覆盖。
pub fn set_checkpoint_dir(dir: Option<PathBuf>) {
    *CHECKPOINT_DIR.lock().unwrap_or_else(|e| e.into_inner()) = dir;
}

/// 断点目录是进程内的全局设置：改它的测试必须串行，统一拿这一把锁。
#[cfg(test)]
pub(crate) fn test_checkpoint_dir_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 断点文件所在目录：默认就是应用数据目录。
pub fn checkpoint_dir() -> PathBuf {
    CHECKPOINT_DIR
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(app_data_dir)
}

/// 读取一份断点文件；不存在时返回 None（没有未完成的任务）。
/// 读不出来或解析不了时带着路径记一条日志再返回错误：调用方大多把错误当作「没有断点」处理
/// （于是整份重传），不在这里留痕的话，用户看到的只是进度莫名归零，日志里却什么都查不到。
pub fn read_checkpoint_file<T: serde::de::DeserializeOwned>(
    path: &Path,
) -> Result<Option<T>, String> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            log::warn!("checkpoint_unreadable path={} error={e}", path.display());
            return Err(e.to_string());
        }
    };
    serde_json::from_str(&content).map(Some).map_err(|e| {
        log::warn!("checkpoint_unparsable path={} error={e}", path.display());
        e.to_string()
    })
}

/// 读取一份 JSON 存储；文件不存在时返回默认值（首次运行）。
/// 文件存在却解析不了（被外部改坏、磁盘故障）时，把它改名留作备份再按空数据继续：
/// 否则这份存储会永远读不出来——历史再也记不上，服务器列表的所有操作都报错，用户只能自己去删文件。
pub fn read_json_store<T: serde::de::DeserializeOwned + Default>(
    filename: &str,
) -> Result<T, String> {
    let path = app_data_dir().join(filename);
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
        Err(e) => return Err(e.to_string()),
    };
    match serde_json::from_str(&content) {
        Ok(value) => Ok(value),
        Err(e) => {
            let backup = path.with_file_name(format!("{filename}.corrupt-{}", new_id()));
            log::error!(
                "{} is not valid JSON ({e}); moving it to {} and starting empty",
                path.display(),
                backup.display()
            );
            fs::rename(&path, &backup).map_err(|e| e.to_string())?;
            // 只写日志文件的话，用户看到的就是「服务器列表突然空了」而不知道为什么、也不知道数据还在。
            // 记进活动日志：日志页会亮起未读错误，并且说明备份在哪。
            crate::activity::error(
                crate::activity::Category::Storage,
                crate::tr!(
                    format!(
                        "本地数据文件 {filename} 已损坏，无法读取。原文件已另存为 {}，应用按空数据继续；可以从这份备份里手动找回内容。",
                        backup.display()
                    ),
                    format!(
                        "The local data file {filename} is damaged and could not be read. It was kept as {} and the app continues with empty data; its contents can be recovered by hand from that copy.",
                        backup.display()
                    )
                ),
            );
            Ok(T::default())
        }
    }
}

pub fn write_json_file<T: serde::Serialize>(filename: &str, value: &T) -> Result<(), String> {
    let path = app_data_dir().join(filename);
    let json = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    // 连接配置、历史同样是用户状态，走原子写避免半截 JSON 导致整份数据读不出来。
    atomic_write(&path, json.as_bytes())
}

pub fn new_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    static ID_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let sequence = ID_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("{nanos}-{}-{sequence}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_data_dir_is_adopted_once_and_never_replaced_by_an_empty_one() {
        let base = std::env::temp_dir().join(format!("resiliss-datadir-{}", new_id()));
        let legacy = base.join(LEGACY_DATA_DIR_NAME);
        let current = base.join(DATA_DIR_NAME);

        // 全新安装：直接用新名字，不创建任何东西。
        fs::create_dir_all(&base).unwrap();
        assert_eq!(adopt_legacy_data_dir(&base), current);
        assert!(!current.exists());

        // 从旧版本升级：整个目录连同内容改名。
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("profiles.json"), b"{}").unwrap();
        assert_eq!(adopt_legacy_data_dir(&base), current);
        assert!(!legacy.exists());
        assert_eq!(fs::read(current.join("profiles.json")).unwrap(), b"{}");

        // 之后又出现了旧目录（运行过旧版本）：仍以新目录为准，旧的不动。
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("history.json"), b"[]").unwrap();
        assert_eq!(adopt_legacy_data_dir(&base), current);
        assert!(legacy.join("history.json").exists());
        assert!(!current.join("history.json").exists());

        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_legacy_data_dir_that_cannot_be_renamed_stays_in_use() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("resiliss-datadir-{}", new_id()));
        let legacy = base.join(LEGACY_DATA_DIR_NAME);
        fs::create_dir_all(&legacy).unwrap();
        // 上级目录只读：改名会失败。
        fs::set_permissions(&base, fs::Permissions::from_mode(0o500)).unwrap();
        let chosen = adopt_legacy_data_dir(&base);
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(chosen, legacy, "data must stay reachable where it is");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn checkpoint_reader_separates_missing_from_damaged() {
        let dir = std::env::temp_dir().join(format!("resiliss-checkpoint-{}", new_id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("checkpoint.json");
        // 不存在：正常情况，没有未完成的任务。
        assert_eq!(read_checkpoint_file::<serde_json::Value>(&path), Ok(None));
        fs::write(&path, br#"{"value":1}"#).unwrap();
        assert!(read_checkpoint_file::<serde_json::Value>(&path)
            .unwrap()
            .is_some());
        // 损坏：必须是错误而不是 None，调用方才有机会区分「没有断点」和「断点读不出来」。
        fs::write(&path, b"{ not json").unwrap();
        assert!(read_checkpoint_file::<serde_json::Value>(&path).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn atomic_replace_keeps_complete_json_and_cleans_temporary_files() {
        let dir = std::env::temp_dir().join(format!("resiliss-store-{}", new_id()));
        let path = dir.join("data.json");
        atomic_write(&path, br#"{"value":"old"}"#).unwrap();
        atomic_write(&path, br#"{"value":"new"}"#).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["value"], "new");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        // 新建的文件和目录只对当前用户开放，替换已有文件后同样如此。
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), PRIVATE_FILE_MODE);
        assert_eq!(mode(&dir), PRIVATE_DIR_MODE);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn independently_opened_store_lock_is_exclusive_until_released() {
        let dir = std::env::temp_dir().join(format!("resiliss-lock-{}", new_id()));
        let first = open_store_lock(&dir).unwrap();
        let second = fs::File::open(dir.join(".store.lock")).unwrap();
        // SAFETY: 独立打开的有效 fd，用非阻塞调用验证锁冲突而不挂住测试。
        assert_ne!(
            unsafe { libc::flock(second.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        drop(first);
        assert_eq!(
            unsafe { libc::flock(second.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        drop(second);
        fs::remove_dir_all(dir).unwrap();
    }
}
