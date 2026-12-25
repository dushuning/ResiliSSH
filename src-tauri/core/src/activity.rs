//! 面向用户的活动日志：连接、认证、指纹、传输、校验各阶段发生了什么。
//!
//! 与 `log::` 诊断日志的区别：这里的每一条都是给人看的中文结论（「认证失败：密码错误」），
//! 实时推送到界面的「日志」页；同时也会写入诊断日志文件，便于事后排查。
//! 用全局 sink 而不是层层传 AppHandle：连接代码（sftp::client）位于调用链很深处，
//! 为了打日志去改十几个函数签名得不偿失。

use serde::Serialize;
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

/// 界面与内存中最多保留的条数：足够覆盖一次长时间弱网传输的重连过程，又不会无限增长。
const MAX_ENTRIES: usize = 500;
pub const ACTIVITY_EVENT: &str = "activity-log";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Info,
    Success,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Connect,
    Auth,
    HostKey,
    Network,
    Permission,
    Transfer,
    Verify,
    Command,
    /// 应用自己的本地数据（服务器列表、历史）出了问题。
    Storage,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActivityEntry {
    pub id: u64,
    pub ts_ms: i64,
    pub level: Level,
    pub category: Category,
    pub message: String,
}

/// 新记录的实时出口。
type EntryListener = Box<dyn Fn(&ActivityEntry) + Send>;

#[derive(Default)]
struct Sink {
    entries: VecDeque<ActivityEntry>,
    next_id: u64,
    /// 新记录的实时出口（图形界面注册为「发事件给窗口」）；命令行不注册，记录只进内存和日志文件。
    on_entry: Option<EntryListener>,
}

fn sink() -> &'static Mutex<Sink> {
    static SINK: OnceLock<Mutex<Sink>> = OnceLock::new();
    SINK.get_or_init(|| Mutex::new(Sink::default()))
}

/// 应用启动时注册实时出口；注册前产生的记录只进内存，界面打开后通过 `entries` 补拉。
/// 用回调而不是直接持有窗口句柄：核心库不认识界面框架，由外壳决定一条记录怎么送到用户眼前。
pub fn init(on_entry: impl Fn(&ActivityEntry) + Send + 'static) {
    if let Ok(mut s) = sink().lock() {
        s.on_entry = Some(Box::new(on_entry));
    }
}

pub fn record(level: Level, category: Category, message: impl Into<String>) {
    let message = message.into();
    match level {
        Level::Error => log::error!("[activity:{category:?}] {message}"),
        Level::Warn => log::warn!("[activity:{category:?}] {message}"),
        Level::Info | Level::Success => log::info!("[activity:{category:?}] {message}"),
    }

    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let Ok(mut s) = sink().lock() else { return };
    s.next_id += 1;
    let entry = ActivityEntry {
        id: s.next_id,
        ts_ms,
        level,
        category,
        message,
    };
    if s.entries.len() >= MAX_ENTRIES {
        s.entries.pop_front();
    }
    s.entries.push_back(entry.clone());
    if let Some(on_entry) = &s.on_entry {
        on_entry(&entry);
    }
}

pub fn info(category: Category, message: impl Into<String>) {
    record(Level::Info, category, message);
}

pub fn success(category: Category, message: impl Into<String>) {
    record(Level::Success, category, message);
}

pub fn warn(category: Category, message: impl Into<String>) {
    record(Level::Warn, category, message);
}

pub fn error(category: Category, message: impl Into<String>) {
    record(Level::Error, category, message);
}

pub fn entries() -> Vec<ActivityEntry> {
    sink()
        .lock()
        .map(|s| s.entries.iter().cloned().collect())
        .unwrap_or_default()
}

pub fn clear() {
    if let Ok(mut s) = sink().lock() {
        s.entries.clear();
    }
}

/// 把底层错误文本归到用户能理解的类别：用户最关心的是「是网络问题、权限问题还是密码问题」。
pub fn classify_failure(message: &str) -> Category {
    let lower = message.to_ascii_lowercase();
    if [
        "permission denied",
        "access denied",
        "read-only file system",
        "权限",
        "permission",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        Category::Permission
    } else if ["auth", "认证", "凭据", "credential"]
        .iter()
        .any(|k| lower.contains(k))
    {
        Category::Auth
    } else if ["指纹", "host key", "主机密钥", "fingerprint"]
        .iter()
        .any(|k| lower.contains(k))
    {
        Category::HostKey
    } else if [
        "timed out",
        "timeout",
        "reset",
        "broken pipe",
        "refused",
        "unreachable",
        "无响应",
        "no response",
        "连接失败",
        "connection failed",
        "tcp",
        "socket",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        Category::Network
    } else {
        Category::Transfer
    }
}

/// 日志里的字节数要让人一眼看懂，与前端 formatBytes 的口径保持一致（1024 进制）。
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    const STEP: f64 = 1024.0;
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= STEP && unit < UNITS.len() - 1 {
        value /= STEP;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_common_failures() {
        assert_eq!(
            classify_failure("SFTP 错误: Permission denied"),
            Category::Permission
        );
        assert_eq!(classify_failure("认证失败: [Session(-18)]"), Category::Auth);
        assert_eq!(
            classify_failure("Timed out waiting on socket"),
            Category::Network
        );
        assert_eq!(
            classify_failure("Connection reset by peer"),
            Category::Network
        );
        assert_eq!(classify_failure("SHA-256 校验未通过"), Category::Transfer);
    }

    /// 文案随界面语言切换，归类结果不能因语言不同而改变。
    #[test]
    fn english_messages_classify_like_chinese() {
        let pairs = [
            ("SFTP 错误: Permission denied", "SFTP error: Permission denied"),
            ("远端路径错误：/a\n没有写入权限，请检查该目录权限", "Remote path error: /a\nNo write permission; check the directory permissions"),
            ("认证失败: [Session(-18)]", "Authentication failed: [Session(-18)]"),
            ("服务器拒绝了提供的凭据", "The server rejected the credentials"),
            ("未信任的服务器（指纹 SHA256:x），请确认后再连接", "Untrusted server (host key fingerprint SHA256:x), please confirm before connecting"),
            ("服务器指纹已变化（SHA256:x）", "Server host key fingerprint changed (SHA256:x)"),
            ("连接失败，1 秒后重试: x", "Connection failed, retrying in 1 s: x"),
            ("传输超过 60 秒无响应", "Transfer had no response for 60 seconds"),
            ("SHA-256 校验未通过", "SHA-256 verification failed"),
        ];
        for (zh, en) in pairs {
            assert_eq!(classify_failure(zh), classify_failure(en), "{zh} vs {en}");
        }
    }

    #[test]
    fn formats_bytes_readably() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn ring_buffer_is_bounded() {
        for i in 0..(MAX_ENTRIES + 20) {
            info(Category::Transfer, format!("entry {i}"));
        }
        let all = entries();
        assert_eq!(all.len(), MAX_ENTRIES);
        assert_eq!(
            all.last().unwrap().message,
            format!("entry {}", MAX_ENTRIES + 19)
        );
    }
}
