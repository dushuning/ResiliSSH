//! 把用户拖入/选择的路径展开成待上传的文件列表：文件原样保留，文件夹递归展开，
//! 并记录每个文件相对所选文件夹的目录，用于在远端还原同样的目录结构。

use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

/// 查询目标所在卷。目录尚未创建时逐级回退，查询失败时保守地视为不区分大小写。
#[cfg(target_os = "macos")]
pub fn case_sensitive(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    for parent in path.ancestors() {
        let Ok(name) = CString::new(parent.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: name 在调用期间有效且以 NUL 结尾，pathconf 不保留指针。
        let result = unsafe { libc::pathconf(name.as_ptr(), libc::_PC_CASE_SENSITIVE) };
        if result >= 0 {
            return result != 0;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::NotFound {
            break;
        }
    }
    false
}

#[cfg(not(target_os = "macos"))]
pub fn case_sensitive(_: &Path) -> bool {
    true
}

/// 单次最多展开的文件数：防止误把整个家目录拖进来，生成一个几十万项的队列。
pub(crate) const MAX_EXPANDED_FILES: usize = 10_000;
/// 这些是系统或编辑器生成的杂项，上传到服务器没有意义。
const IGNORED_NAMES: &[&str] = &[".DS_Store", "Thumbs.db", ".localized"];

/// 远端文件夹展开（下载）沿用同一份忽略列表，两个方向对「杂项文件」的判断保持一致。
/// 本程序的临时文件（未完成传输的半截数据）同样排除，否则会被当成普通文件传出去。
pub(crate) fn is_ignored_name(name: &str) -> bool {
    IGNORED_NAMES.contains(&name) || crate::sftp::is_staging_file(name)
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LocalEntry {
    pub path: String,
    /// 远端相对目录，不含首尾斜杠；直接选中的文件为空串。
    /// 例：拖入 `/a/dist`，其中的 `/a/dist/js/app.js` 得到 `dist/js`。
    pub rel_dir: String,
    pub size: u64,
}

#[derive(Debug, Serialize)]
pub struct ExpandedPaths {
    pub entries: Vec<LocalEntry>,
    /// 超过上限被截断时为 true，界面需要提醒用户。
    pub truncated: bool,
    /// 无权限等原因读不了的子目录。不能静默跳过：用户会以为整个文件夹都传完了。
    pub unreadable_dirs: Vec<String>,
    /// 存在但不会传输的条目：文件夹里的符号链接（不跟随，避免成环或把树外的内容带进来）、
    /// 设备和套接字之类的特殊文件、名字不是合法 UTF-8 的文件，以及选中后已经不存在的路径。
    /// 同样要告诉用户：否则结果页显示「全部成功」，实际却少了东西。
    pub skipped: Vec<String>,
}

impl ExpandedPaths {
    /// 记下一个不会传输的条目，并在日志里留下原因。
    pub fn skip(&mut self, path: String, reason: &str) {
        log::warn!("transfer_entry_skipped path={path} reason={reason}");
        self.skipped.push(path);
    }
}

pub fn expand_local_paths(paths: &[String]) -> ExpandedPaths {
    let mut out = ExpandedPaths {
        entries: Vec::new(),
        truncated: false,
        unreadable_dirs: Vec::new(),
        skipped: Vec::new(),
    };
    for raw in paths {
        // 在处理下一个之前判断：恰好装满、后面也没有更多内容时不算被截断。
        if out.entries.len() >= MAX_EXPANDED_FILES {
            out.truncated = true;
            break;
        }
        let path = PathBuf::from(raw);
        // 用户亲手选中的条目跟随符号链接：拖进来一个指向文件或目录的链接，意图就是传它指向的内容，
        // 不跟随的话它既不是文件也不是目录，会被一声不响地丢掉。递归进入目录后不再跟随（见 walk），
        // 避免链接成环或把树外的内容带进来。
        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            Err(e) => {
                out.skip(raw.clone(), &format!("cannot stat: {e}"));
                continue;
            }
        };
        if meta.is_file() {
            push_file(&mut out.entries, &path, String::new(), meta.len());
        } else if meta.is_dir() {
            let root_name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            walk(&path, &root_name, &mut out);
        } else {
            out.skip(raw.clone(), "not a regular file or directory");
        }
    }
    out.entries.truncate(MAX_EXPANDED_FILES);
    out
}

fn push_file(entries: &mut Vec<LocalEntry>, path: &Path, rel_dir: String, size: u64) {
    let ignored = path
        .file_name()
        .is_some_and(|n| is_ignored_name(&n.to_string_lossy()));
    if !ignored {
        entries.push(LocalEntry {
            path: path.to_string_lossy().to_string(),
            rel_dir,
            size,
        });
    }
}

fn walk(dir: &Path, rel_dir: &str, out: &mut ExpandedPaths) {
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(e) => {
            log::warn!("cannot read local dir {}: {e}", dir.display());
            out.unreadable_dirs.push(dir.to_string_lossy().to_string());
            return;
        }
    };
    // 排序让上传顺序稳定、可预期（与 Finder 中看到的顺序一致）。
    let mut children: Vec<_> = read.flatten().collect();
    children.sort_by_key(|e| e.file_name());
    for child in children {
        if out.entries.len() >= MAX_EXPANDED_FILES {
            out.truncated = true;
            return;
        }
        let path = child.path();
        let shown = path.to_string_lossy().to_string();
        // 路径之后要以字符串形式交给传输引擎：名字不是合法 UTF-8 的文件转成字符串后已经不是原来的路径，
        // 打不开。与其让它在传输时以「文件不存在」失败，不如现在就列为跳过。
        let Some(name) = child.file_name().to_str().map(str::to_string) else {
            out.skip(shown, "file name is not valid UTF-8");
            continue;
        };
        let meta = match path.symlink_metadata() {
            Ok(meta) => meta,
            Err(e) => {
                out.skip(shown, &format!("cannot stat: {e}"));
                continue;
            }
        };
        if meta.is_file() {
            push_file(&mut out.entries, &path, rel_dir.to_string(), meta.len());
        } else if meta.is_dir() {
            walk(&path, &format!("{rel_dir}/{name}"), out);
        } else if meta.file_type().is_symlink() {
            out.skip(shown, "symbolic link inside a folder is not followed");
        } else {
            out.skip(shown, "special file");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_that_will_not_be_transferred_are_reported() {
        let root =
            std::env::temp_dir().join(format!("resiliss-expand-skip-{}", std::process::id()));
        let dist = root.join("dist");
        fs::create_dir_all(&dist).unwrap();
        fs::write(dist.join("app.js"), b"x").unwrap();
        // 文件夹里的符号链接不跟随：以前它既不是文件也不是目录，被一声不响地丢掉。
        std::os::unix::fs::symlink(dist.join("app.js"), dist.join("current.js")).unwrap();
        let gone = root.join("deleted-after-selection.txt");

        let result = expand_local_paths(&[
            dist.to_string_lossy().to_string(),
            gone.to_string_lossy().to_string(),
        ]);
        assert_eq!(result.entries.len(), 1, "only the real file is transferred");
        assert_eq!(
            result.skipped,
            vec![
                dist.join("current.js").to_string_lossy().to_string(),
                gone.to_string_lossy().to_string(),
            ]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn expands_folder_keeping_structure_and_skips_junk() {
        let root = std::env::temp_dir().join(format!("resiliss-expand-{}", std::process::id()));
        let dist = root.join("dist");
        fs::create_dir_all(dist.join("js")).unwrap();
        fs::write(dist.join("index.html"), b"<html>").unwrap();
        fs::write(dist.join("js/app.js"), b"x").unwrap();
        fs::write(dist.join(".DS_Store"), b"junk").unwrap();
        fs::write(dist.join(".index.html.resiliss-part"), b"half").unwrap();
        let single = root.join("notes.txt");
        fs::write(&single, b"hi").unwrap();

        let result = expand_local_paths(&[
            dist.to_string_lossy().to_string(),
            single.to_string_lossy().to_string(),
        ]);
        let rel: Vec<(&str, String)> = result
            .entries
            .iter()
            .map(|e| {
                (
                    e.rel_dir.as_str(),
                    Path::new(&e.path)
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .to_string(),
                )
            })
            .collect();
        assert_eq!(
            rel,
            vec![
                ("dist", "index.html".to_string()),
                ("dist/js", "app.js".to_string()),
                ("", "notes.txt".to_string()),
            ]
        );
        assert!(!result.truncated);
        assert!(result.unreadable_dirs.is_empty());
        fs::remove_dir_all(&root).ok();
    }
}
