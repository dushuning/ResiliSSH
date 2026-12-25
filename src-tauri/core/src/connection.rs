//! 连接参数：界面发来的请求形状，以及把它变成引擎连接配置的唯一入口。

use crate::sftp::{AuthMethod, ConnectionConfig, MAX_JUMP_HOPS};
use serde::Deserialize;

/// 经跳板机时要先连上（并认证）跳板机才能拿到目标的公钥，所以也带上 jump。
#[derive(Debug, Deserialize)]
pub struct HostKeyRequest {
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub jump: Option<Box<ConnectionRequest>>,
}

#[derive(Debug, Deserialize)]
pub struct TrustHostKeyRequest {
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    #[serde(default)]
    pub jump: Option<Box<ConnectionRequest>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConnectionRequest {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth_type: String,
    pub password: Option<String>,
    pub key_path: Option<String>,
    pub key_passphrase: Option<String>,
    /// 经由的跳板机（与服务器配置里选的「经由」对应），可多级嵌套。
    #[serde(default)]
    pub jump: Option<Box<ConnectionRequest>>,
}

pub fn build_auth(request: &ConnectionRequest) -> Result<AuthMethod, String> {
    match request.auth_type.as_str() {
        "password" => {
            let password = request
                .password
                .clone()
                .filter(|p| !p.is_empty())
                .ok_or_else(|| crate::tr!("请填写密码", "Please enter a password").to_string())?;
            Ok(AuthMethod::Password(password))
        }
        "key" => {
            // 手输的 `~/.ssh/id_ed25519` 保存时能通过存在性检查，libssh2 却不会展开 `~`；
            // 在所有连接共用的入口统一展开，保存过的旧配置也一并生效。
            let key_path = request
                .key_path
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(crate::ssh_config::expand_home)
                .ok_or_else(|| {
                    crate::tr!("请选择私钥文件", "Please choose a private key file").to_string()
                })?;
            Ok(AuthMethod::PrivateKey {
                key_path,
                passphrase: request.key_passphrase.clone().filter(|p| !p.is_empty()),
            })
        }
        _ => Err(crate::tr!("未知认证方式", "Unknown authentication method").into()),
    }
}

/// 把界面（或保存的服务器）给出的连接参数变成引擎用的连接配置。所有带连接参数的入口都经过这里，
/// 校验只写这一处：以前各个命令各查各的，有的查主机和用户名，有的只查主机，有的都不查。
pub fn build_connection_config(request: &ConnectionRequest) -> Result<ConnectionConfig, String> {
    if request.host.trim().is_empty() {
        return Err(crate::tr!("请填写主机", "Please enter a host").into());
    }
    if request.username.trim().is_empty() {
        return Err(crate::tr!("请填写用户名", "Please enter a username").into());
    }
    let config = ConnectionConfig {
        host: request.host.clone(),
        port: request.port,
        username: request.username.clone(),
        auth: build_auth(request)?,
        jump: build_jump_config(request.jump.as_deref())?,
    };
    if config.jump_hops() > MAX_JUMP_HOPS {
        return Err(crate::tr!(
            format!("跳板机最多 {MAX_JUMP_HOPS} 级，请检查服务器的「经由」设置是否形成了循环"),
            format!("At most {MAX_JUMP_HOPS} jump hosts are supported; check that the \"via\" settings do not form a loop")
        ));
    }
    Ok(config)
}

/// 跳板机的凭据缺失时给出指向跳板机本身的提示，否则用户只会看到一句「请填写密码」而不知道是哪台。
pub fn build_jump_config(
    jump: Option<&ConnectionRequest>,
) -> Result<Option<Box<ConnectionConfig>>, String> {
    let Some(jump) = jump else { return Ok(None) };
    if jump.host.trim().is_empty() || jump.username.trim().is_empty() {
        return Err(crate::tr!(
            "跳板机缺少主机或用户名",
            "The jump host is missing a host or username"
        )
        .into());
    }
    build_connection_config(jump)
        .map(|c| Some(Box::new(c)))
        .map_err(|e| {
            crate::tr!(
                format!("跳板机 {}@{}：{e}", jump.username, jump.host),
                format!("Jump host {}@{}: {e}", jump.username, jump.host)
            )
        })
}
