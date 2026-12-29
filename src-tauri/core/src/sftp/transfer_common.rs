//! 上传与下载共用的传输辅助：块对齐、退避等待、取消检查、重试计数、整文件哈希。
//!
//! 这些函数在 upload.rs / download.rs 里原本各有一份几乎逐字相同的实现，改一边忘另一边的风险很高
//! （可重试错误的关键字表就曾因此漂移）。两个方向的差异只在断点类型和错误类型上，
//! 用 `TransferCheckpoint` / `TransferError` 两个小 trait 抽象掉；真正因方向而不同的逻辑
//! （如续传偏移要同时看本地和远端）仍留在各自文件里。

use sha2::{Digest, Sha256};
use ssh2::{OpenFlags, OpenType, Session, Sftp};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

/// 固定块大小：续传时回退到块边界，避免“半块”脏数据。断点文件按此粒度记录，改动会让旧断点失效。
pub const CHUNK_SIZE: u64 = 1024 * 1024;
pub const HASH_READ_BUFFER_SIZE: usize = 256 * 1024;
/// 退避等待期间检查取消标志的间隔：足够短，用户点取消后不会明显迟滞。
const BACKOFF_POLL_MS: u64 = 200;

/// 方向相关的错误构造：协议和读写错误保留类型，文案仍由各方向的 Display 决定。
pub trait TransferError {
    fn cancelled() -> Self;
    fn is_cancelled(&self) -> bool;
    /// 建立连接阶段的失败（区别于连接建立之后传输中的失败）。
    fn connect(error: super::client::ConnectError) -> Self;
    fn is_connect(&self) -> bool;
    fn sftp(detail: String) -> Self;
    fn protocol(error: ssh2::Error) -> Self;
    fn remote_io(error: std::io::Error) -> Self;
    fn local_io(detail: String) -> Self;
}

/// 两种断点的共同字段。关联错误类型让通用函数直接返回该方向的错误，调用处的 `?` 无需标注类型。
pub trait TransferCheckpoint {
    type Error: TransferError;
    /// 已写入目标端的字节数（上传为远端、下载为本地），未必都经过校验。
    fn transferred_bytes(&self) -> u64;
    fn verified_bytes(&self) -> u64;
    fn retry_count(&self) -> u32;
    fn set_retry_count(&mut self, count: u32);
    fn mark_failed(&mut self);
    /// 目标端现有的每一块是否都做过读回比对（见各断点结构的同名字段）。
    fn all_chunks_verified(&self) -> bool;
}

fn lock_error<E: TransferError>(err: impl std::fmt::Display) -> E {
    E::sftp(err.to_string())
}

/// 临时文件后缀。放在目标同目录（rename 在同一文件系统内才是原子的），并以点开头，
/// 避免出现在常规的目录列表里被误当成正式文件。
const STAGING_SUFFIX: &str = ".resiliss-part";

/// 文件名（单个路径分量）在常见文件系统上的字节数上限。
const MAX_FILE_NAME_BYTES: usize = 255;
/// 文件名太长、需要截短时附加的摘要长度（十六进制字符数），用来区分截短后同名的文件。
const NAME_DIGEST_HEX: usize = 8;

/// 目标文件对应的临时文件路径：`/opt/app/app.jar` → `/opt/app/.app.jar.resiliss-part`。
/// 上传（远端路径）与下载（本地路径）共用同一命名，用户在两端看到的临时文件一致。
/// 临时文件名比原名长，原名已接近文件系统上限时直接加前后缀会创建失败（上传表现为无限重试、
/// 下载表现为本地错误），这时把原名截短并附上它的摘要。
pub fn staging_path(final_path: &str) -> String {
    let (dir, name) = match final_path.rsplit_once('/') {
        Some((dir, name)) => (Some(dir), name),
        None => (None, final_path),
    };
    let budget = MAX_FILE_NAME_BYTES - 1 - STAGING_SUFFIX.len();
    let staged_name = if name.len() <= budget {
        format!(".{name}{STAGING_SUFFIX}")
    } else {
        let digest = &hex_encode(&sha256_bytes(name.as_bytes()))[..NAME_DIGEST_HEX];
        // 截短点必须落在字符边界上，否则会切出半个多字节字符。
        let mut keep = budget - NAME_DIGEST_HEX - 1;
        while !name.is_char_boundary(keep) {
            keep -= 1;
        }
        format!(".{}~{digest}{STAGING_SUFFIX}", &name[..keep])
    };
    match dir {
        Some(dir) => format!("{dir}/{staged_name}"),
        None => staged_name,
    }
}

/// 是否是本程序的临时文件（只看文件名）。展开文件夹、列远端目录时都要排除：
/// 它们是未完成传输的半截数据，被当成普通文件上传或下载只会制造垃圾。
pub fn is_staging_file(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(STAGING_SUFFIX)
}

pub fn align_down(offset: u64) -> u64 {
    offset - (offset % CHUNK_SIZE)
}

/// libssh2 每次读取都会向服务器预先请求「本次缓冲区大小 × 这个倍数」的数据（sftp_read 的 max_read_ahead）。
const SFTP_READ_AHEAD_FACTOR: u64 = 4;
/// 单次读取的下限：接近边界时也不把读取切得过碎。此时预读最多越过边界这个值的几倍，浪费可以忽略。
const MIN_BOUNDED_READ: usize = 8 * 1024;

/// 这次读取最多读多少字节，才能让 libssh2 的预读基本不越过 `until_boundary`（距离本次任务终点的字节数）。
/// 越过去的预读数据服务器照样会发，我们却用不上：之后一换位置（libssh2 的 seek）它们就被整批作废，
/// 等于白占带宽。此前每下 1 MB 就换一次位置、每次作废约 3 MB 预读，下载因此只有带宽的四分之一。
pub fn bounded_read_len(want: usize, until_boundary: u64) -> usize {
    let within_read_ahead = (until_boundary / SFTP_READ_AHEAD_FACTOR) as usize;
    want.min(within_read_ahead.max(MIN_BOUNDED_READ)).max(1)
}

/// 直接对内存字节求 SHA-256：刚传输的块内容已在缓冲区里，与另一端读回结果比对时省去一次读取。
pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

pub fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 分段睡眠而不是一次睡满：退避最长 15 秒，期间用户点取消要能及时生效。
pub fn sleep_backoff<E: TransferError>(cancel_flag: &AtomicBool, backoff_ms: u64) -> Result<(), E> {
    let mut waited = 0_u64;
    while waited < backoff_ms {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err(E::cancelled());
        }
        thread::sleep(Duration::from_millis(BACKOFF_POLL_MS));
        waited += BACKOFF_POLL_MS;
    }
    Ok(())
}

/// 取消时同时把断点标记为失败：断点仍保留进度，下次可继续，但不能被当成「仍在进行」。
pub fn ensure_not_cancelled<C: TransferCheckpoint>(
    cancel_flag: &AtomicBool,
    checkpoint: &Mutex<C>,
) -> Result<(), C::Error> {
    if cancel_flag.load(Ordering::Relaxed) {
        checkpoint.lock().map_err(lock_error)?.mark_failed();
        return Err(C::Error::cancelled());
    }
    Ok(())
}

pub fn increment_retry_count<C: TransferCheckpoint>(
    checkpoint: &Mutex<C>,
) -> Result<u32, C::Error> {
    let mut cp = checkpoint.lock().map_err(lock_error)?;
    let next = cp.retry_count().saturating_add(1);
    cp.set_retry_count(next);
    Ok(next)
}

pub fn current_retry_count<C: TransferCheckpoint>(checkpoint: &Mutex<C>) -> u32 {
    checkpoint.lock().map(|cp| cp.retry_count()).unwrap_or(0)
}

/// 旧版断点没有 verified 字段，只能信任已传字节中块对齐的部分（最后半块可能是脏数据）。
pub fn effective_verified_bytes<C: TransferCheckpoint>(cp: &C) -> u64 {
    if cp.verified_bytes() > 0 {
        return cp.verified_bytes();
    }
    align_down(cp.transferred_bytes())
}

/// 进度回调：已传字节数、总字节数、阶段名、累计重试次数。上传和下载共用同一个签名，
/// 这样两个方向的调用方（图形界面、命令行）可以用同一套代码接进度。
pub type ProgressCallback = Box<dyn Fn(u64, u64, &str, u32) + Send + Sync>;
/// 重试回调：第几次重试、多少毫秒后重连、失败原因。
pub type RetryCallback = Box<dyn Fn(u32, u64, &str) + Send + Sync>;

/// 断点文件多久写一次盘。
///
/// 以前每完成一块（1 MB）就写一次：原子写要强制刷盘两次，下载还要先把数据文件强制刷盘一次，
/// 而 macOS 的强制刷盘（F_FULLFSYNC）要等硬盘把缓存真正写到介质，一次就是几毫秒到几十毫秒。
/// 快速链路上，传输速度被这三次刷盘卡在几十 MB/s。改成按时间写：进度始终先记在内存里，
/// 每隔这么久（以及传输结束、出错、取消时）才落盘一次。
///
/// 代价是进程被强杀或断电时，最多丢掉这么久的进度记录——丢的只是「记录」，已传的数据仍在，
/// 下次续传会把这一小段重传一遍，不影响正确性。断点永远只会少报、不会多报。
pub const CHECKPOINT_SAVE_INTERVAL: Duration = Duration::from_secs(1);

/// 决定「这一次要不要把断点写盘」的节拍器，一次传输的各条连接共用。
pub struct SavePacer(Mutex<Instant>);

impl Default for SavePacer {
    fn default() -> Self {
        Self(Mutex::new(Instant::now()))
    }
}

impl SavePacer {
    /// 距上次写盘已满一个间隔时返回 true，并把这一次记在调用方名下：
    /// 同一时刻只会有一条连接拿到 true，其余的继续传输，不排队等写盘。
    pub fn claim(&self) -> bool {
        let mut last = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if last.elapsed() < CHECKPOINT_SAVE_INTERVAL {
            return false;
        }
        *last = Instant::now();
        true
    }
}

/// 一次成功的传输最终是靠什么确认内容一致的。界面和回执据此如实描述，不把「逐块校验」说成「整文件哈希一致」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalVerification {
    /// 整个文件的 SHA-256 在两端比对一致。
    WholeFileHash([u8; 32]),
    /// 每一块写入后都校验过，但没有做整文件哈希（服务器算不了哈希，且这次是一口气传完的）。
    ChunksOnly,
}

impl FinalVerification {
    pub fn sha256(&self) -> Option<String> {
        match self {
            Self::WholeFileHash(hash) => Some(hex_encode(hash)),
            Self::ChunksOnly => None,
        }
    }
}

/// 保留最终比对过的摘要，避免导出凭证时重新读取可能已经改变的文件。
#[derive(Default)]
pub struct VerificationRecord(Mutex<Option<[u8; 32]>>);

impl VerificationRecord {
    pub fn whole_file_hash_matched(&self, hash: [u8; 32]) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(hash);
    }

    pub fn outcome(&self) -> FinalVerification {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).map_or(
            FinalVerification::ChunksOnly,
            FinalVerification::WholeFileHash,
        )
    }
}

/// 这次传输是否「一口气传完」：本次进程从零开始，且途中没有任何一条连接断过。
///
/// 逐块校验只能证明每一块「写完那一刻」是对的。之后服务器若崩溃重启、丢掉了还没落盘的数据，
/// 客户端看到的只是断线，重连续传后文件大小照样达标，中间却可能留下空洞；跨进程续传时，
/// 断点里「全部块已校验」的记录也是原样继承来的。这两种情况下，只有整文件哈希能发现问题，
/// 所以跳过整文件哈希的前提除了「每块都校验过」，还必须是这个标记为真。
#[derive(Default)]
pub struct CleanRun(AtomicBool);

impl CleanRun {
    /// 准备阶段调用：从零开始（没有沿用任何断点进度）才算干净的开始。
    pub fn begin(&self, from_scratch: bool) {
        self.0.store(from_scratch, Ordering::Relaxed);
    }

    /// 任何一条连接在传输途中失败时调用。
    pub fn interrupt(&self) {
        self.0.store(false, Ordering::Relaxed);
    }

    pub fn is_clean(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// 弱网可靠模式下每块都已读回比对过，全部块校验通过时整文件哈希只是重复劳动，可以跳过。
/// 这只是必要条件之一：调用方还要结合 `CleanRun`，并且只在服务器算不了哈希时才真正跳过
/// （服务器端哈希不占带宽，能做就一定做）。
/// 前提是「每一块」都读回过：先用快速模式传了一部分、再切到可靠模式续传时，前面那部分
/// 从未校验，必须照常做整文件哈希——所以看的是断点里的记录，而不只是当前的模式。
pub fn should_skip_full_file_hash<C: TransferCheckpoint>(
    strict_chunk_verify: &AtomicBool,
    checkpoint: &Mutex<C>,
    file_size: u64,
) -> Result<bool, C::Error> {
    if !strict_chunk_verify.load(Ordering::Relaxed) {
        return Ok(false);
    }
    let cp = checkpoint.lock().map_err(lock_error)?;
    Ok(cp.all_chunks_verified()
        && cp.verified_bytes() == file_size
        && cp.transferred_bytes() >= file_size)
}

/// 离开作用域时关掉 keepalive，包括中途出错或被取消提前返回的路径。
struct KeepaliveGuard<'a>(&'a Session);

impl Drop for KeepaliveGuard<'_> {
    fn drop(&mut self) {
        super::client::disable_keepalive(self.0);
    }
}

/// 哈希大文件可能要几十秒，期间 SSH 连接上没有任何流量；顺带发 keepalive，
/// 防止 NAT/防火墙或服务器 ClientAlive 把空闲连接掐掉，导致随后读远端时又得重连。
pub fn sha256_local_file<C: TransferCheckpoint>(
    session: &Session,
    path: &Path,
    cancel_flag: &AtomicBool,
    checkpoint: &Mutex<C>,
) -> Result<[u8; 32], C::Error> {
    let mut file = File::open(path).map_err(|e| C::Error::local_io(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; HASH_READ_BUFFER_SIZE];
    // 只在这段「连接上没有任何流量」的时间里开 keepalive，算完立刻关掉（原因见 client::enable_keepalive）。
    super::client::enable_keepalive(session);
    let _restore = KeepaliveGuard(session);
    loop {
        ensure_not_cancelled(cancel_flag, checkpoint)?;
        // keepalive_send 内部按 set_keepalive 的间隔节流，每轮调用并不会真的每次发包。
        if let Err(e) = session.keepalive_send() {
            log::debug!("keepalive during local hash failed: {e}");
        }
        let read_bytes = file
            .read(&mut buffer)
            .map_err(|e| C::Error::local_io(e.to_string()))?;
        if read_bytes == 0 {
            break;
        }
        hasher.update(&buffer[..read_bytes]);
    }
    Ok(hasher.finalize().into())
}

/// 只哈希前 `size` 字节：以本地/断点记录的大小为准，远端若多出尾部数据会在大小校验处暴露。
pub fn sha256_remote_file<C: TransferCheckpoint>(
    sftp: &Sftp,
    remote_path: &str,
    size: u64,
    cancel_flag: &AtomicBool,
    checkpoint: &Mutex<C>,
) -> Result<[u8; 32], C::Error> {
    let mut remote_file = sftp
        .open_mode(Path::new(remote_path), OpenFlags::READ, 0, OpenType::File)
        .map_err(C::Error::protocol)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; HASH_READ_BUFFER_SIZE];
    let mut remaining = size;
    while remaining > 0 {
        ensure_not_cancelled(cancel_flag, checkpoint)?;
        let to_read = (buffer.len() as u64).min(remaining) as usize;
        let read_bytes = remote_file
            .read(&mut buffer[..to_read])
            .map_err(C::Error::remote_io)?;
        if read_bytes == 0 {
            return Err(C::Error::sftp(
                crate::tr!(
                    "读取远端文件用于校验时意外结束",
                    "Remote file ended unexpectedly while reading for verification"
                )
                .into(),
            ));
        }
        hasher.update(&buffer[..read_bytes]);
        remaining -= read_bytes as u64;
    }
    Ok(hasher.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 手动运行的测速：`cargo test --release hash_throughput -- --ignored --nocapture`。
    /// 哈希速度决定了校验阶段的耗时，调整编译优化级别或哈希库的配置后用它复核。
    #[test]
    #[ignore = "manual throughput measurement"]
    fn hash_throughput() {
        const SAMPLE_BYTES: usize = 256 * 1024 * 1024;
        let data = vec![0x5a_u8; SAMPLE_BYTES];
        let started = Instant::now();
        let digest = sha256_bytes(&data);
        let seconds = started.elapsed().as_secs_f64();
        println!(
            "sha256: {:.0} MB/s ({} bytes in {seconds:.3} s, first byte {:02x})",
            SAMPLE_BYTES as f64 / (1024.0 * 1024.0) / seconds,
            SAMPLE_BYTES,
            digest[0]
        );
    }

    #[test]
    fn save_pacer_grants_one_save_per_interval() {
        let pacer = SavePacer::default();
        assert!(
            !pacer.claim(),
            "nothing to save right after the transfer starts"
        );
        // 把「上次写盘」拨到一个间隔之前：此时只应放行一次。
        *pacer.0.lock().unwrap() = Instant::now() - CHECKPOINT_SAVE_INTERVAL;
        assert!(pacer.claim());
        assert!(
            !pacer.claim(),
            "a second connection must not queue up behind the first save"
        );
    }

    #[test]
    fn clean_run_requires_a_fresh_start_and_no_interruption() {
        let run = CleanRun::default();
        assert!(
            !run.is_clean(),
            "unknown until the transfer has been prepared"
        );
        run.begin(true);
        assert!(run.is_clean());
        run.interrupt();
        assert!(
            !run.is_clean(),
            "a dropped connection ends the clean run for good"
        );
        // 续传（沿用了断点进度）从一开始就不算干净。
        run.begin(false);
        assert!(!run.is_clean());
    }

    #[test]
    fn align_down_snaps_to_chunk_start() {
        assert_eq!(align_down(0), 0);
        assert_eq!(align_down(CHUNK_SIZE - 1), 0);
        assert_eq!(align_down(3 * CHUNK_SIZE + 7), 3 * CHUNK_SIZE);
    }

    #[test]
    fn staging_path_is_hidden_sibling() {
        assert_eq!(
            staging_path("/opt/app/app.jar"),
            "/opt/app/.app.jar.resiliss-part"
        );
        assert_eq!(staging_path("app.jar"), ".app.jar.resiliss-part");
    }

    #[test]
    fn staging_name_never_exceeds_the_file_name_limit() {
        // 81 个汉字 = 243 字节：原名合法，但直接加前后缀会超过 255 字节。
        let long = "长".repeat(81);
        let staged = staging_path(&format!("/data/{long}"));
        let name = staged.rsplit('/').next().unwrap();
        assert!(name.len() <= MAX_FILE_NAME_BYTES, "{} bytes", name.len());
        assert!(is_staging_file(name));
        // 截短后仍能区分不同的原名。
        let other = staging_path(&format!("/data/{}短", "长".repeat(80)));
        assert_ne!(staged, other);
    }

    #[test]
    fn staging_files_are_recognized_by_name() {
        assert!(is_staging_file(".app.jar.resiliss-part"));
        assert!(!is_staging_file("app.jar"));
        assert!(!is_staging_file("app.jar.resiliss-part"));
    }

    #[test]
    fn reads_shrink_so_read_ahead_stays_inside_the_piece() {
        const MB: usize = 1024 * 1024;
        // 离终点还远：按需要的量读，预读（×4）仍在范围内。
        assert_eq!(bounded_read_len(MB, 8 * MB as u64), MB);
        // 只剩 1 MB：一次最多读四分之一，预读正好到终点。
        assert_eq!(bounded_read_len(MB, MB as u64), MB / 4);
        // 快到终点时不再无限切小。
        assert_eq!(bounded_read_len(MB, 1024), MIN_BOUNDED_READ);
        assert_eq!(bounded_read_len(100, 1024), 100);
    }

    #[test]
    fn hex_encode_is_lowercase() {
        assert_eq!(hex_encode(&[0x00, 0xab, 0xff]), "00abff");
    }

    #[test]
    fn sleep_backoff_returns_immediately_when_cancelled() {
        #[derive(Debug, PartialEq)]
        struct E(&'static str);
        impl TransferError for E {
            fn cancelled() -> Self {
                E("cancelled")
            }
            fn is_cancelled(&self) -> bool {
                self.0 == "cancelled"
            }
            fn connect(_: crate::sftp::ConnectError) -> Self {
                E("connect")
            }
            fn is_connect(&self) -> bool {
                self.0 == "connect"
            }
            fn sftp(_: String) -> Self {
                E("sftp")
            }
            fn protocol(_: ssh2::Error) -> Self {
                E("protocol")
            }
            fn remote_io(_: std::io::Error) -> Self {
                E("remote_io")
            }
            fn local_io(_: String) -> Self {
                E("io")
            }
        }
        let flag = AtomicBool::new(true);
        assert_eq!(sleep_backoff::<E>(&flag, 60_000), Err(E("cancelled")));
    }
}
