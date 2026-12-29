//! 同一数据目录下，桌面端、命令行和断点清理共用目标锁。
//! 锁从读取断点之前持有到工作线程退出，网络操作不占用全局存储锁。
use crate::{storage, tr};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[must_use = "keep this reservation until the transfer or cleanup finishes"]
pub struct Reservation {
    _file: File,
    path: PathBuf,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // 此时仍持有文件锁。异常退出若留下空文件，下次仍可重新加锁。
        let _ = fs::remove_file(&self.path);
    }
}

fn claim(key: &[u8]) -> Result<Reservation, String> {
    let dir = storage::app_data_dir().join("target-locks");
    storage::create_private_dir(&dir)?;
    let path = dir.join(format!("{:x}", Sha256::digest(key)));
    let describe = |error: std::io::Error| error.to_string();
    loop {
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(describe)?;
        match file.try_lock() {
            Ok(()) => (),
            Err(fs::TryLockError::WouldBlock) => {
                return Err(tr!(
                    "其他任务正在使用此目标，请等待其完成后重试。",
                    "Another task is using this destination. Wait for it to finish and try again."
                )
                .into())
            }
            Err(fs::TryLockError::Error(error)) => return Err(describe(error)),
        }
        // open 与 try_lock 之间，前任持有者可能刚好删除了旧文件。
        // 不能锁住已经没有目录项的 inode 后继续，否则新进程可以同时持有新文件。
        if file.metadata().map_err(describe)?.nlink() != 0 {
            return Ok(Reservation { _file: file, path });
        }
    }
}

pub(crate) fn upload(host: &str, port: u16, remote: &str) -> Result<Reservation, String> {
    // 同一服务器上的共享目录可以由不同账号写入。保留远端文件名大小写。
    let normalized: PathBuf = Path::new(remote).components().collect();
    claim(
        format!(
            "put\0{}\0{port}\0{}",
            host.to_ascii_lowercase(),
            normalized.display()
        )
        .as_bytes(),
    )
}

pub(crate) fn download(local: &str) -> Result<Reservation, String> {
    // 对已存在的父目录解析符号链接；尚未创建的目录逐段拼回。最终文件本身可能被替换。
    let path = std::path::absolute(local).map_err(|e| e.to_string())?;
    let resolved = path
        .ancestors()
        .skip(1)
        .find_map(|parent| {
            Some(
                parent
                    .canonicalize()
                    .ok()?
                    .join(path.strip_prefix(parent).ok()?),
            )
        })
        .unwrap_or(path);
    let key = format!("get\0{}", resolved.display());
    let key = if crate::local_files::case_sensitive(resolved.parent().unwrap_or(&resolved)) {
        key
    } else {
        key.to_lowercase()
    };
    claim(key.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_processes_cannot_claim_the_same_destination() {
        const CHILD: &str = "RESILISS_TEST_CHILD_TARGET";
        if let Ok(target) = std::env::var(CHILD) {
            assert!(upload("SERVER", 22, &target).is_err());
            assert!(upload("server", 23, &target).is_ok());
            assert!(download(&target).is_ok());
            return;
        }
        let target = format!("/releases/{}", storage::new_id());
        let guard = upload("server", 22, &target).unwrap();
        let root = guard.path.parent().unwrap().parent().unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "destination::tests::separate_processes_cannot_claim_the_same_destination",
            ])
            .env(storage::DATA_DIR_ENV, root)
            .env(CHILD, &target)
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stdout)
        );
        assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
        drop(guard);
        assert!(upload("server", 22, &target).is_ok());
    }
}
