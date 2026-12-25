//! 短时保留刚用过的 SSH 会话，让紧接着的下一步直接复用。
//!
//! 一次完整的 SSH 连接（TCP、密钥交换、认证）大约十几个网络往返，高延迟链路上要好几秒，
//! 经跳板机还要翻倍。而用户的一次操作往往连续触发好几个需要连接的步骤：
//! 测试连接 → 预检 → 开始传输；浏览远端目录时每点一层都是一次；批量传输更是每个文件预检一次、
//! 传输一次。逐次重连时，用户感受到的就是「点了没反应」。
//!
//! 这里只留一个空闲会话（应用同一时间只面向一台服务器），按连接配置的摘要匹配：
//! 主机、用户、凭据或跳板机链任何一项不同都不会复用。空闲超过 IDLE_TTL 自动断开。

use super::client::{
    connect_session, hurry_failed_session, is_responsive, ConnectError, ConnectionConfig,
    SftpSession,
};
use sha2::{Digest, Sha256};
use std::net::TcpStream;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

/// 空闲会话最多保留多久。要覆盖「看完预检结果、点确认」的间隔，又不能让一条没人用的连接
/// 长时间挂在服务器上；也必须远小于跳板机转发线程的空闲上限，否则会被它先掐断。
const IDLE_TTL: Duration = Duration::from_secs(45);
/// 交还后这么短的时间内再取用，不做探活。
const TRUST_WITHOUT_PROBE: Duration = Duration::from_secs(2);

struct Idle {
    key: [u8; 32],
    session: SftpSession,
    abort: TcpStream,
    stored_at: Instant,
}

struct Pool {
    idle: Option<Idle>,
    expiry_running: bool,
}

static POOL: Mutex<Pool> = Mutex::new(Pool {
    idle: None,
    expiry_running: false,
});

fn lock() -> std::sync::MutexGuard<'static, Pool> {
    // 持锁期间只做取放，不会 panic；即便锁中毒，里面的数据也仍然一致。
    POOL.lock().unwrap_or_else(|e| e.into_inner())
}

/// 连接配置的摘要。只存摘要而不存配置本身：池不应该成为又一个长期持有密码的地方。
fn config_key(config: &ConnectionConfig) -> [u8; 32] {
    fn feed(hasher: &mut Sha256, config: &ConnectionConfig) {
        // Debug 输出包含全部字段（含凭据），字段之间有结构分隔，不会因拼接产生歧义。
        hasher.update(
            format!(
                "{:?}|{}|{:?}|{:?}",
                config.host, config.port, config.username, config.auth
            )
            .as_bytes(),
        );
        if let Some(jump) = &config.jump {
            hasher.update(b"|via|");
            feed(hasher, jump);
        }
    }
    let mut hasher = Sha256::new();
    feed(&mut hasher, config);
    hasher.finalize().into()
}

/// 取出与该配置匹配、未过期且探活通过的空闲会话。
fn take(config: &ConnectionConfig) -> Option<(SftpSession, TcpStream)> {
    let key = config_key(config);
    let idle = {
        let mut pool = lock();
        match &pool.idle {
            Some(idle) if idle.key == key => pool.idle.take(),
            _ => None,
        }
    }?;
    // 探活要走网络（两个往返），必须在释放锁之后做。刚刚才成功用过的会话不必探：
    // 一次操作里连着好几步各取一次会话，每步都探一遍，高延迟链路上白白多等。
    // 万一它恰好在这一两秒里断了，接下来的操作会失败并走各自的重连，与探活漏判时的结果相同。
    let idle_for = idle.stored_at.elapsed();
    let needs_probe = idle_for > TRUST_WITHOUT_PROBE;
    if idle_for > IDLE_TTL || (needs_probe && !is_responsive(&idle.session)) {
        log::debug!(
            "pooled session for {} is stale, reconnecting",
            config.endpoint()
        );
        return None;
    }
    log::info!("reusing warm session for {}", config.endpoint());
    Some((idle.session, idle.abort))
}

/// 复用空闲会话，没有可用的就新建连接。返回值与 `connect_session` 相同。
pub fn acquire(config: &ConnectionConfig) -> Result<(SftpSession, TcpStream), ConnectError> {
    match take(config) {
        Some(warm) => Ok(warm),
        None => connect_session(config),
    }
}

/// 把仍然完好的会话交还，供下一步复用（它已经开好的 SFTP 通道一并保留）。
/// 只应在操作成功后调用：出过错的会话可能已经断了，通道里也可能留着没收完的回复。
pub fn release(config: &ConnectionConfig, session: SftpSession, abort: TcpStream) {
    let (previous, start_worker) = {
        let mut pool = lock();
        let start = !pool.expiry_running;
        pool.expiry_running = true;
        let idle = Idle {
            key: config_key(config),
            session,
            abort,
            stored_at: Instant::now(),
        };
        (pool.idle.replace(idle), start)
    };
    drop(previous);
    if !start_worker {
        return;
    }

    // 同一时间最多一个清理线程；新会话只延长期限，不为每个小文件再建一条睡眠线程。
    let spawned = thread::Builder::new()
        .name("ssh-pool-expiry".into())
        .spawn(move || loop {
            let (expired, delay) = {
                let mut pool = lock();
                match pool.idle.as_ref().map(|idle| idle.stored_at.elapsed()) {
                    Some(elapsed) if elapsed < IDLE_TTL => (None, Some(IDLE_TTL - elapsed)),
                    _ => {
                        pool.expiry_running = false;
                        (pool.idle.take(), None)
                    }
                }
            };
            drop(expired); // SSH 析构不得持有池锁。
            match delay {
                Some(delay) => thread::sleep(delay),
                None => break,
            }
        });
    if let Err(e) = spawned {
        log::warn!("cannot start pool expiry thread, dropping session: {e}");
        let idle = {
            let mut pool = lock();
            pool.expiry_running = false;
            pool.idle.take()
        };
        drop(idle);
    }
}

/// 在复用（或新建）的会话上执行一个短操作，成功后把会话留给下一步。
pub fn with_session<T>(
    config: &ConnectionConfig,
    operation: impl FnOnce(&SftpSession) -> Result<T, String>,
) -> Result<T, String> {
    with_session_typed(config, |session| {
        operation(session).map_err(crate::command_error::CommandError::from)
    })
    .map_err(|error| error.to_string())
}

/// 保留连接/协议错误类型供 IPC 分类，旧字符串调用者经上面的适配器兼容。
pub fn with_session_typed<T>(
    config: &ConnectionConfig,
    operation: impl FnOnce(&SftpSession) -> Result<T, crate::command_error::CommandError>,
) -> Result<T, crate::command_error::CommandError> {
    let (session, abort) = acquire(config)?;
    let result = operation(&session);
    if result.is_ok() {
        release(config, session, abort);
    } else {
        hurry_failed_session(&session);
    }
    result
}

/// 立即断开空闲会话，隔离相邻测试的连接。
#[cfg(test)]
pub fn clear() {
    let idle = lock().idle.take();
    drop(idle);
}

/// 当前是否留有空闲会话（端到端测试用来确认复用确实发生）。
#[cfg(test)]
pub fn has_idle() -> bool {
    lock().idle.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sftp::AuthMethod;

    fn config(password: &str, jump: Option<ConnectionConfig>) -> ConnectionConfig {
        ConnectionConfig {
            host: "example.com".into(),
            port: 22,
            username: "deploy".into(),
            auth: AuthMethod::Password(password.into()),
            jump: jump.map(Box::new),
        }
    }

    #[test]
    fn key_changes_with_any_connection_detail() {
        let base = config_key(&config("a", None));
        assert_eq!(base, config_key(&config("a", None)));
        assert_ne!(
            base,
            config_key(&config("b", None)),
            "credentials must be part of the key"
        );
        assert_ne!(
            base,
            config_key(&config("a", Some(config("a", None)))),
            "jump chain must be part of the key"
        );
    }
}
