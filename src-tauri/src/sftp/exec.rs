//! 在服务器上执行辅助命令（算哈希、原子替换、查剩余空间）的公共入口，以及「这台服务器到底
//! 允不允许执行命令」的探测。
//!
//! 只开放 SFTP 的服务器（`ForceCommand internal-sftp`）不会拒绝执行请求，而是照样启动 SFTP 服务：
//! 较新的 OpenSSH 回一句说明后退出，较老的版本则一声不吭地等我们发 SFTP 报文。后一种情况下，
//! 每个辅助命令都要空等到超时才知道走不通——整文件哈希的等待时间按文件大小估算，10 GB 的文件
//! 就是半小时以上。这里用两个办法把它变成立刻就有的确定答案：
//!   1. 一次性命令发出后立即关闭输入端。真正的命令不读输入，不受影响；被强制换成 SFTP 服务的
//!      那一端读到「输入结束」会马上退出，通道随之关闭。
//!   2. 每次传输探测一次并记住结论，之后的辅助命令直接跳过，改走纯 SFTP 的做法。

use super::preflight::shell_quote;
use ssh2::{Channel, Session};
use std::io::{ErrorKind, Read};
use std::sync::Mutex;

/// 探测命令输出的标记。只要原样收到它，就说明服务器确实执行了我们给的命令。
const PROBE_MARK: &str = "resiliss-exec-ok";
/// 探测回复的长度上限：标记只有十几个字节，读到这么多还没有换行说明对面输出的是别的东西。
const MAX_PROBE_REPLY_BYTES: usize = 256;

/// 服务器是否允许执行命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecSupport {
    /// 命令确实被执行了。
    Available,
    /// 服务器给了确定的答复：执行的不是我们的命令（只开放 SFTP、受限 shell 等）。
    Unavailable,
    /// 没问出结果（超时、通道打不开、连接断开）。不能当成「不允许」：弱网下的一次超时
    /// 若被记成不允许，本可以原子替换的服务器会被误报为「无法安全替换」。
    Unknown,
}

/// 用户的登录 shell 可能是 fish / csh，重定向和 `||` 的写法并不通用，脚本统一交给 sh 执行。
pub(crate) fn sh(script: &str) -> String {
    format!("sh -c {}", shell_quote(script))
}

/// 执行一条不读输入的一次性脚本，返回可读取其输出的通道；通道打不开或请求被拒时返回 None。
/// 发出后立即关闭输入端，原因见模块说明。需要持续写入指令的常驻进程不能用它。
pub(crate) fn run_script(session: &Session, script: &str) -> Option<Channel> {
    let mut channel = session.channel_session().ok()?;
    channel.exec(&sh(script)).ok()?;
    if let Err(e) = channel.send_eof() {
        // 关不掉输入端只是少了「立刻失败」这层保障，命令本身照常执行，不因此放弃。
        log::debug!("exec_close_input_failed error={e}");
    }
    Some(channel)
}

/// 问一次服务器是否允许执行命令。约两个往返；只在结论确定时才值得缓存（见 `ExecGate`）。
pub fn probe(session: &Session) -> ExecSupport {
    let Some(mut channel) = run_script(session, &format!("echo {PROBE_MARK}")) else {
        return ExecSupport::Unknown;
    };
    let mut reply = Vec::new();
    let mut byte = [0_u8; 1];
    let support = loop {
        match channel.read(&mut byte) {
            // 通道正常关闭却没给出标记：执行的不是我们的命令。
            Ok(0) => break ExecSupport::Unavailable,
            Ok(_) if byte[0] == b'\n' => {
                break if reply == PROBE_MARK.as_bytes() {
                    ExecSupport::Available
                } else {
                    ExecSupport::Unavailable
                };
            }
            Ok(_) if reply.len() >= MAX_PROBE_REPLY_BYTES => break ExecSupport::Unavailable,
            Ok(_) => reply.push(byte[0]),
            Err(e) => {
                log::info!(
                    "exec_probe_inconclusive kind={:?} timed_out={} error={e}",
                    e.kind(),
                    e.kind() == ErrorKind::TimedOut
                );
                break ExecSupport::Unknown;
            }
        }
    };
    log::info!("exec_probe result={support:?}");
    support
}

/// 一次传输内共用的探测结论：主连接和各条辅助连接都要决定「走服务器端命令还是纯 SFTP」，
/// 问一次就够。只记确定的结论；没问出来时每次都放行，让具体的命令自己去试（它们失败后本来就会退回 SFTP）。
#[derive(Default)]
pub(crate) struct ExecGate(Mutex<Option<bool>>);

impl ExecGate {
    /// 是否值得尝试服务器端命令。结论未知时返回 true。
    pub(crate) fn allowed(&self, session: &Session) -> bool {
        if let Some(known) = self.cached() {
            return known;
        }
        match probe(session) {
            ExecSupport::Available => self.remember(true),
            ExecSupport::Unavailable => self.remember(false),
            ExecSupport::Unknown => true,
        }
    }

    fn cached(&self) -> Option<bool> {
        // 锁中毒只意味着另一条连接在探测时崩了，缓存的布尔值本身不会处于半写状态。
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn remember(&self, allowed: bool) -> bool {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(allowed);
        allowed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_are_wrapped_for_any_login_shell() {
        // 整个脚本作为一个参数交给 sh：csh 不会再去解释里面的 `2>&1` 和 `||`。
        assert_eq!(sh("a 2>&1 || b"), "sh -c 'a 2>&1 || b'");
        assert_eq!(sh("echo 'x'"), r#"sh -c 'echo '\''x'\'''"#);
    }

    #[test]
    fn gate_only_remembers_definite_answers() {
        let gate = ExecGate::default();
        assert_eq!(gate.cached(), None, "nothing is known before probing");
        assert!(!gate.remember(false));
        assert_eq!(gate.cached(), Some(false));
    }
}
