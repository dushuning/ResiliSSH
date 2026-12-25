//! 连接参数：界面发来的请求形状，以及把它变成引擎连接配置的唯一入口。

use crate::profiles::{list_profiles, profile_secrets, ProfileSecrets};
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
    /// 这组连接参数来自哪个已保存的服务器。给出它、又没有带密码（或私钥口令）时，后端自己去
    /// 钥匙串里取——跳板机的凭据从不在界面上显示，没有理由先读到界面再原样传回来。
    #[serde(default)]
    pub profile_id: Option<String>,
}

/// 读取某个已保存服务器的密钥；做成参数是为了测试时不碰真实的钥匙串。
type SecretReader<'a> = &'a dyn Fn(&str) -> Result<ProfileSecrets, String>;

/// 请求里带了就用请求里的（用户刚输入的、临时提供的）；没带且指明了已保存的服务器，才去钥匙串取。
/// 两项都已带齐时不读钥匙串：读取可能触发系统的授权弹窗，不该为用不到的东西打扰用户。
fn resolve_secrets(
    request: &ConnectionRequest,
    read_saved: SecretReader<'_>,
) -> Result<ProfileSecrets, String> {
    let supplied = |value: &Option<String>| value.clone().filter(|v| !v.is_empty());
    let mut secrets = ProfileSecrets {
        password: supplied(&request.password),
        key_passphrase: supplied(&request.key_passphrase),
    };
    let needed_missing = match request.auth_type.as_str() {
        "password" => secrets.password.is_none(),
        // 私钥不一定有口令，是否需要只有试了才知道；没带就去看看有没有存过。
        "key" => secrets.key_passphrase.is_none(),
        _ => false,
    };
    if let Some(id) = request.profile_id.as_deref().filter(|_| needed_missing) {
        let saved = read_saved(id)?;
        secrets.password = secrets.password.or(saved.password);
        secrets.key_passphrase = secrets.key_passphrase.or(saved.key_passphrase);
    }
    Ok(secrets)
}

pub fn build_auth(request: &ConnectionRequest) -> Result<AuthMethod, String> {
    build_auth_with(request, &|id| saved_secrets_for(request, id))
}

/// 取出已保存服务器的密钥，前提是请求里的地址和用户名确实是那台服务器的。
/// 不核对的话，「用服务器 A 保存的密码去连另一台主机」只需要在请求里换个地址：密码会被发给
/// 一台用户从没为它保存过密码的机器。
fn saved_secrets_for(
    request: &ConnectionRequest,
    profile_id: &str,
) -> Result<ProfileSecrets, String> {
    let profile = list_profiles()?
        .into_iter()
        .find(|profile| profile.id == profile_id)
        .ok_or_else(|| {
            crate::tr!(
                "找不到对应的已保存服务器，可能已被删除",
                "The saved server no longer exists; it may have been deleted"
            )
            .to_string()
        })?;
    let same_endpoint = profile.host == request.host.trim()
        && profile.port == request.port
        && profile.username == request.username.trim();
    if !same_endpoint {
        log::warn!(
            "saved_secret_refused profile={profile_id} reason=endpoint_mismatch requested={}@{}:{}",
            request.username,
            request.host,
            request.port
        );
        return Err(crate::tr!(
            "连接参数与已保存的服务器不一致，不能使用它保存的密码",
            "The connection details differ from the saved server, so its saved password cannot be used"
        )
        .into());
    }
    profile_secrets(profile_id)
}

fn build_auth_with(
    request: &ConnectionRequest,
    read_saved: SecretReader<'_>,
) -> Result<AuthMethod, String> {
    let secrets = resolve_secrets(request, read_saved)?;
    match request.auth_type.as_str() {
        "password" => {
            let password = secrets
                .password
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
                passphrase: secrets.key_passphrase,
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

/// 某个已保存的服务器在钥匙串里存了哪些密钥——只回答「有没有」，不把内容交给界面。
/// 界面据此决定要不要向用户临时询问密码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct SavedSecretStatus {
    pub has_password: bool,
    pub has_key_passphrase: bool,
}

pub fn saved_secret_status(profile_id: &str) -> Result<SavedSecretStatus, String> {
    let saved = profile_secrets(profile_id)?;
    Ok(SavedSecretStatus {
        has_password: saved.password.is_some_and(|p| !p.is_empty()),
        has_key_passphrase: saved.key_passphrase.is_some_and(|p| !p.is_empty()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn request(
        auth_type: &str,
        password: Option<&str>,
        profile_id: Option<&str>,
    ) -> ConnectionRequest {
        ConnectionRequest {
            host: "bastion.example.com".into(),
            port: 22,
            username: "ops".into(),
            auth_type: auth_type.into(),
            password: password.map(str::to_string),
            key_path: Some("/keys/id_ed25519".into()),
            key_passphrase: None,
            jump: None,
            profile_id: profile_id.map(str::to_string),
        }
    }

    fn saved(password: &str, passphrase: &str) -> ProfileSecrets {
        ProfileSecrets {
            password: Some(password.into()).filter(|p: &String| !p.is_empty()),
            key_passphrase: Some(passphrase.into()).filter(|p: &String| !p.is_empty()),
        }
    }

    #[test]
    fn saved_secrets_are_read_only_when_the_request_lacks_them() {
        let reads = Cell::new(0);
        let keychain = |id: &str| {
            reads.set(reads.get() + 1);
            assert_eq!(id, "profile-1");
            Ok(saved("from-keychain", "saved-passphrase"))
        };

        // 请求里带了密码：用它，而且不去读钥匙串（读取可能弹系统授权框）。
        let supplied = build_auth_with(
            &request("password", Some("typed"), Some("profile-1")),
            &keychain,
        );
        assert!(matches!(supplied, Ok(AuthMethod::Password(p)) if p == "typed"));
        assert_eq!(reads.get(), 0);

        // 没带、指明了已保存的服务器：后端自己取。空字符串与没带同样对待。
        for missing in [None, Some("")] {
            let resolved =
                build_auth_with(&request("password", missing, Some("profile-1")), &keychain);
            assert!(matches!(resolved, Ok(AuthMethod::Password(p)) if p == "from-keychain"));
        }
        assert_eq!(reads.get(), 2);

        // 私钥登录：口令同样从钥匙串补上。
        let key = build_auth_with(&request("key", None, Some("profile-1")), &keychain);
        assert!(matches!(
            key,
            Ok(AuthMethod::PrivateKey { passphrase: Some(p), .. }) if p == "saved-passphrase"
        ));
    }

    #[test]
    fn a_missing_password_is_still_an_error_when_nothing_is_saved() {
        let empty = |_: &str| Ok(saved("", ""));
        assert!(build_auth_with(&request("password", None, Some("profile-1")), &empty).is_err());
        // 没有指明已保存的服务器：不读钥匙串，直接要求填写。
        let never =
            |_: &str| -> Result<ProfileSecrets, String> { panic!("must not read the keychain") };
        assert!(build_auth_with(&request("password", None, None), &never).is_err());
        // 钥匙串读取失败（如用户拒绝授权）要原样报出来，不能当成「没有密码」。
        let denied = |_: &str| Err("keychain access denied".to_string());
        let error =
            build_auth_with(&request("password", None, Some("profile-1")), &denied).unwrap_err();
        assert!(error.contains("denied"), "{error}");
    }
}
