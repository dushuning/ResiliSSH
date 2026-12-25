//! 远端浏览：列目录、建目录、展开文件夹、批量检查是否存在。
//! 只做「请求 → 连接参数 → 调用 SFTP」这一层，不参与传输算法、运行时或持久化。

use crate::command_error::CommandError;
use crate::connection::{build_connection_config, ConnectionRequest};
use crate::local_files::ExpandedPaths;
use crate::report::report_skipped_entries;
use crate::sftp::{self, RemoteDirListing};
use crate::{activity, tr};
use serde::Deserialize;

/// 连接参数与请求自己的字段在 JSON 里是平铺在一起的（`flatten`）：界面发来的形状不变，
/// 后端只保留一份连接字段的定义，不再每个请求各抄一遍、再手工拼回去。
#[derive(Debug, Deserialize)]
pub struct ListRemoteDirRequest {
    #[serde(flatten)]
    pub connection: ConnectionRequest,
    pub path: Option<String>,
}

/// 连接参数 + 一组远端路径；展开文件夹、批量检查是否存在都用它。
#[derive(Debug, Deserialize)]
pub struct RemotePathsRequest {
    #[serde(flatten)]
    pub connection: ConnectionRequest,
    pub paths: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateRemoteDirRequest {
    #[serde(flatten)]
    pub connection: ConnectionRequest,
    pub parent_path: String,
    pub dir_name: String,
}

pub fn create_remote_dir(
    request: CreateRemoteDirRequest,
) -> Result<RemoteDirListing, CommandError> {
    if request.parent_path.trim().is_empty() {
        return Err(tr!(
            "请先进入要创建目录的父路径",
            "Open the parent directory first before creating a folder"
        )
        .into());
    }
    let config = build_connection_config(&request.connection)?;
    sftp::create_remote_directory(&config, &request.parent_path, &request.dir_name)
}

pub fn remote_paths_exist(request: RemotePathsRequest) -> Result<Vec<bool>, CommandError> {
    let config = build_connection_config(&request.connection)?;
    sftp::remote_paths_exist(&config, &request.paths)
}

/// 把选中的远端路径展开成文件清单（文件夹递归展开，保留相对结构）。
pub fn expand_remote_paths(request: RemotePathsRequest) -> Result<ExpandedPaths, CommandError> {
    let config = build_connection_config(&request.connection)?;
    let expanded = sftp::expand_remote_paths(&config, &request.paths)?;
    if !expanded.unreadable_dirs.is_empty() {
        activity::warn(
            activity::Category::Permission,
            tr!(
                format!(
                    "以下远端目录无法读取，其中的文件不会下载：{}",
                    expanded.unreadable_dirs.join("、")
                ),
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

pub fn list_remote_dir(request: ListRemoteDirRequest) -> Result<RemoteDirListing, CommandError> {
    let config = build_connection_config(&request.connection)?;
    sftp::list_remote_directory(&config, request.path.as_deref())
}
