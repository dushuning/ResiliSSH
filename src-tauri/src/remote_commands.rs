//! 远端浏览 IPC 边界；不参与传输算法、运行时或持久化。
use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct ListRemoteDirRequest {
    host: String,
    port: u16,
    username: String,
    auth_type: String,
    password: Option<String>,
    key_path: Option<String>,
    key_passphrase: Option<String>,
    /// 经由的跳板机（与服务器配置里选的「经由」对应），可多级嵌套。
    #[serde(default)]
    jump: Option<Box<ConnectionRequest>>,
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
/// 连接参数 + 一组远端路径；展开文件夹、批量检查是否存在都用它。
pub(super) struct ExpandRemotePathsRequest {
    host: String,
    port: u16,
    username: String,
    auth_type: String,
    password: Option<String>,
    key_path: Option<String>,
    key_passphrase: Option<String>,
    /// 经由的跳板机（与服务器配置里选的「经由」对应），可多级嵌套。
    #[serde(default)]
    jump: Option<Box<ConnectionRequest>>,
    paths: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct CreateRemoteDirRequest {
    host: String,
    port: u16,
    username: String,
    auth_type: String,
    password: Option<String>,
    key_path: Option<String>,
    key_passphrase: Option<String>,
    /// 经由的跳板机（与服务器配置里选的「经由」对应），可多级嵌套。
    #[serde(default)]
    jump: Option<Box<ConnectionRequest>>,
    parent_path: String,
    dir_name: String,
}

// 约定：凡是会联网、等待其他线程或可能触发钥匙串授权弹窗的命令都标 async。
// Tauri 2 中非 async 命令跑在主线程，弱网下一次握手就能让整个窗口卡死几十秒。
#[tauri::command(async)]
pub(super) fn create_remote_dir(
    request: CreateRemoteDirRequest,
) -> Result<RemoteDirListing, CommandError> {
    if request.host.trim().is_empty() {
        return Err(crate::tr!("请填写主机", "Please enter a host").into());
    }
    if request.parent_path.trim().is_empty() {
        return Err(crate::tr!(
            "请先进入要创建目录的父路径",
            "Open the parent directory first before creating a folder"
        )
        .into());
    }

    let conn = ConnectionRequest {
        host: request.host,
        port: request.port,
        username: request.username,
        auth_type: request.auth_type,
        password: request.password,
        key_path: request.key_path,
        key_passphrase: request.key_passphrase,
        jump: request.jump,
    };
    let config = build_connection_config(&conn)?;
    create_remote_directory(&config, &request.parent_path, &request.dir_name)
}

#[tauri::command(async)]
pub(super) fn remote_paths_exist(
    request: ExpandRemotePathsRequest,
) -> Result<Vec<bool>, CommandError> {
    let conn = ConnectionRequest {
        host: request.host,
        port: request.port,
        username: request.username,
        auth_type: request.auth_type,
        password: request.password,
        key_path: request.key_path,
        key_passphrase: request.key_passphrase,
        jump: request.jump,
    };
    let config = build_connection_config(&conn)?;
    sftp_remote_paths_exist(&config, &request.paths)
}

/// 批量下载前统计本地已有多少同名文件。
#[tauri::command(async)]
pub(super) fn expand_remote_paths(
    request: ExpandRemotePathsRequest,
) -> Result<local_files::ExpandedPaths, CommandError> {
    let conn = ConnectionRequest {
        host: request.host,
        port: request.port,
        username: request.username,
        auth_type: request.auth_type,
        password: request.password,
        key_path: request.key_path,
        key_passphrase: request.key_passphrase,
        jump: request.jump,
    };
    let config = build_connection_config(&conn)?;
    let expanded = expand_sftp_remote_paths(&config, &request.paths)?;
    if !expanded.unreadable_dirs.is_empty() {
        activity::warn(
            activity::Category::Permission,
            crate::tr!(
                format!("以下远端目录无法读取，其中的文件不会下载：{}", expanded.unreadable_dirs.join("、")),
                format!(
                    "These remote folders could not be read; their files will not be downloaded: {}",
                    expanded.unreadable_dirs.join(", ")
                )
            ),
        );
    }
    report_skipped_entries(&expanded.skipped);
    Ok(expanded)
}

#[tauri::command(async)]
pub(super) fn list_remote_dir(
    request: ListRemoteDirRequest,
) -> Result<RemoteDirListing, CommandError> {
    if request.host.trim().is_empty() {
        return Err(crate::tr!("请填写主机", "Please enter a host").into());
    }
    if request.username.trim().is_empty() {
        return Err(crate::tr!("请填写用户名", "Please enter a username").into());
    }

    let conn = ConnectionRequest {
        host: request.host,
        port: request.port,
        username: request.username,
        auth_type: request.auth_type,
        password: request.password,
        key_path: request.key_path,
        key_passphrase: request.key_passphrase,
        jump: request.jump,
    };
    let config = build_connection_config(&conn)?;
    list_remote_directory(&config, request.path.as_deref())
}
