use crate::checkpoint::AuthKind;
use crate::secrets::{delete_secret, load_secret, store_secret, SecretKind};
use crate::storage::{lock_store, new_id, read_json_store, write_json_file};
use serde::{Deserialize, Serialize};

const PROFILES_FILE: &str = "profiles.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionProfile {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth_kind: AuthKind,
    pub key_path: Option<String>,
    /// 磁盘上恒为 None（真实值在钥匙串，按需通过 `profile_secrets` 读取）。
    /// 保留 `serde(default)` 以便读取旧版本写入的明文字段并迁移。
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub key_passphrase: Option<String>,
    pub created_at: i64,
    /// 收藏的远端目录：同一台服务器反复往固定几个目录传，省去每次手敲路径。
    #[serde(default)]
    pub bookmarks: Vec<String>,
    /// 常用的「传完后执行」命令，如重启服务；按服务器保存，因为命令依赖目标机环境。
    #[serde(default)]
    pub post_commands: Vec<String>,
    /// 是否把密码/口令存进钥匙串。关闭时只在本次运行中使用用户输入的值，
    /// 下次选中该服务器不访问钥匙串，直接要求重新输入。旧配置默认视为开启（与之前行为一致）。
    #[serde(default = "default_true")]
    pub remember_secrets: bool,
    /// 经由哪台已保存的服务器连接（跳板机）。引用而不是复制一份地址和凭据：
    /// 跳板机改密码、换地址时只需改一处，凭据也仍只存在它自己的钥匙串条目里。
    #[serde(default)]
    pub jump_profile_id: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ProfileStore {
    profiles: Vec<ConnectionProfile>,
}

fn load_store() -> Result<ProfileStore, String> {
    let mut store: ProfileStore = read_json_store(PROFILES_FILE)?;
    if migrate_plaintext_secrets(&mut store) {
        save_store(&store)?;
    }
    Ok(store)
}

/// v1.0.0 把密码明文写在 profiles.json 里；加载时把残留明文搬进钥匙串并从文件抹掉。
/// 单条迁移失败时保留该明文，宁可暂不迁移也不能让用户丢失已保存的密码。
/// 返回是否有字段被迁移（需要回写文件）。
fn migrate_plaintext_secrets(store: &mut ProfileStore) -> bool {
    let mut migrated = false;
    for profile in &mut store.profiles {
        for (kind, slot) in [
            (SecretKind::Password, &mut profile.password),
            (SecretKind::KeyPassphrase, &mut profile.key_passphrase),
        ] {
            let Some(value) = slot.as_deref().filter(|v| !v.is_empty()) else {
                continue;
            };
            match store_secret(&profile.id, kind, value) {
                Ok(()) => {
                    log::info!(
                        "migrated plaintext {kind:?} to keychain: profile={}",
                        profile.id
                    );
                    *slot = None;
                    migrated = true;
                }
                Err(err) => log::warn!(
                    "keep plaintext {kind:?} (keychain migration failed): profile={} err={err}",
                    profile.id
                ),
            }
        }
    }
    migrated
}

/// 只在用户真正选中某个服务器时读取它的密钥，而不是列出列表时读全部：
/// 每读一个钥匙串条目 macOS 都可能弹一次授权框，批量读取会连续弹出一串。
#[derive(Debug, Clone, Serialize)]
pub struct ProfileSecrets {
    pub password: Option<String>,
    pub key_passphrase: Option<String>,
}

pub fn profile_secrets(id: &str) -> Result<ProfileSecrets, String> {
    Ok(ProfileSecrets {
        password: crate::secrets::read_secret(id, SecretKind::Password)?,
        key_passphrase: crate::secrets::read_secret(id, SecretKind::KeyPassphrase)?,
    })
}

/// 把密钥写进钥匙串；值为空则删除旧条目，避免改用私钥后旧密码仍残留在钥匙串里。
fn persist_secret(profile_id: &str, kind: SecretKind, value: Option<&str>) -> Result<(), String> {
    match value {
        Some(v) => store_secret(profile_id, kind, v),
        None => {
            delete_secret(profile_id, kind);
            Ok(())
        }
    }
}

fn save_store(store: &ProfileStore) -> Result<(), String> {
    write_json_file(PROFILES_FILE, store)
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.is_empty())
}

pub fn list_profiles() -> Result<Vec<ConnectionProfile>, String> {
    let store = load_store()?;
    let mut profiles = store.profiles;
    profiles.sort_by_key(|profile| std::cmp::Reverse(profile.created_at));
    Ok(profiles)
}

#[derive(Debug, Deserialize)]
pub struct SaveProfileRequest {
    /// 正在编辑的服务器；新建时为空。按 id 而不是按名称定位：否则改名会变成「另存一份」，
    /// 收藏目录、常用命令都留在旧条目上；新建时起了已有的名字又会悄悄覆盖那一台。
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth_type: String,
    pub key_path: Option<String>,
    pub password: Option<String>,
    pub key_passphrase: Option<String>,
    #[serde(default = "default_true")]
    pub remember_secrets: bool,
    #[serde(default)]
    pub jump_profile_id: Option<String>,
}

/// 校验「经由」设置：跳板机必须是已保存的另一台服务器，链路不能成环、不能超过层数上限。
/// 成环时连接会无限递归，必须在保存时就拦下，而不是等到连接时才发现。
fn validate_jump(
    profiles: &[ConnectionProfile],
    profile_id: &str,
    jump_id: Option<&str>,
) -> Result<(), String> {
    let mut seen = vec![profile_id.to_string()];
    let mut next = jump_id;
    while let Some(id) = next {
        if seen.iter().any(|s| s == id) {
            return Err(crate::tr!(
                "跳板机设置形成了循环（经由的服务器最终又经由了自己），请换一台",
                "The jump host settings form a loop (a server ends up going through itself); choose another one"
            )
            .into());
        }
        let hop = profiles.iter().find(|p| p.id == id).ok_or_else(|| {
            crate::tr!(
                "所选的跳板机已不存在，请重新选择",
                "The selected jump host no longer exists; choose again"
            )
            .to_string()
        })?;
        seen.push(id.to_string());
        if seen.len() - 1 > crate::sftp::MAX_JUMP_HOPS {
            return Err(crate::tr!(
                format!("跳板机最多 {} 级", crate::sftp::MAX_JUMP_HOPS),
                format!(
                    "At most {} jump hosts are supported",
                    crate::sftp::MAX_JUMP_HOPS
                )
            ));
        }
        next = hop.jump_profile_id.as_deref();
    }
    Ok(())
}

pub fn save_profile(request: SaveProfileRequest) -> Result<ConnectionProfile, String> {
    let name = request.name.trim();
    let host = request.host.trim();
    let username = request.username.trim();

    if name.is_empty() {
        return Err(crate::tr!("请填写连接名称", "Please enter a connection name").into());
    }
    if host.is_empty() {
        return Err(crate::tr!("请填写主机", "Please enter a host").into());
    }
    if username.is_empty() {
        return Err(crate::tr!("请填写用户名", "Please enter a username").into());
    }

    let auth_kind = match request.auth_type.as_str() {
        "password" => AuthKind::Password,
        "key" => AuthKind::PrivateKey,
        _ => return Err(crate::tr!("未知认证方式", "Unknown authentication method").into()),
    };

    if matches!(auth_kind, AuthKind::PrivateKey) {
        let key_path = request
            .key_path
            .as_ref()
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .ok_or_else(|| {
                crate::tr!(
                    "私钥认证需要填写私钥路径",
                    "Private key auth requires a private key path"
                )
                .to_string()
            })?;
        if !std::path::Path::new(&crate::ssh_config::expand_home(key_path)).exists() {
            return Err(crate::tr!(
                format!("私钥文件不存在: {key_path}"),
                format!("Private key file does not exist: {key_path}")
            ));
        }
    }

    let request_id = request.id.as_deref().filter(|id| !id.is_empty());
    let jump_profile_id = request.jump_profile_id.clone().filter(|id| !id.is_empty());
    // 新建时的 id 在这里定下来，钥匙串条目和最后写入的配置用同一个。
    let fresh_id = new_id();

    // 分三步，钥匙串操作夹在中间且不持有存储锁：读写钥匙串可能弹出系统授权框并一直等到用户点击
    // （没有签名的应用每次更新后都会再问一遍），这期间若占着锁，写历史、保存批量进度，
    // 以及另一个进程里的命令行工具都会被卡住。
    // 第一步（持锁）：按当前内容核对，尽早报出重名、配置不存在等错误。
    let existing = {
        let _guard = lock_store()?;
        let store = load_store()?;
        check_against_store(
            &store,
            request_id,
            name,
            &fresh_id,
            jump_profile_id.as_deref(),
        )?
    };
    let profile_id = existing
        .as_ref()
        .map(|p| p.id.clone())
        .unwrap_or_else(|| fresh_id.clone());

    let remember = request.remember_secrets;
    // 表单留空表示「沿用已保存的值」，所以回退到该连接现有的钥匙串条目。
    // 不记住密码时不去读钥匙串：用户既然选择不保存，就不该再触发授权弹窗。
    let fallback = |kind: SecretKind| {
        existing
            .as_ref()
            .filter(|p| remember && p.remember_secrets)
            .and_then(|p| load_secret(&p.id, kind))
            .filter(|v| !v.is_empty())
    };
    // 只保留当前认证方式用得到的那一项：密码登录改成私钥登录后，旧密码不该再留在钥匙串里（反之亦然）。
    let uses_password = matches!(auth_kind, AuthKind::Password);
    let typed_password = non_empty(request.password).filter(|_| uses_password);
    let typed_passphrase = non_empty(request.key_passphrase).filter(|_| !uses_password);
    let password = typed_password.clone().or_else(|| {
        uses_password
            .then(|| fallback(SecretKind::Password))
            .flatten()
    });
    let key_passphrase = typed_passphrase.clone().or_else(|| {
        (!uses_password)
            .then(|| fallback(SecretKind::KeyPassphrase))
            .flatten()
    });

    // 只有要记住密码时才要求必须填写；不记住时允许先保存服务器，连接时再输入。
    if remember && matches!(auth_kind, AuthKind::Password) && password.is_none() {
        return Err(crate::tr!(
            "密码登录保存时请填写密码",
            "Please enter a password to save a password-login connection"
        )
        .into());
    }

    // 第二步（不持锁）：先写钥匙串再写 JSON，钥匙串失败时整个保存失败，绝不退回明文落盘。
    // 三种情况：用户新输入了值 → 写入；不记住或这种认证方式用不到 → 删除旧条目
    // （「取消勾选」或换认证方式后旧密码不能残留）；沿用钥匙串里原有的值 → 不动它，
    // 原样重写一遍没有意义，还可能多弹一次系统授权框。
    let sync_secret =
        |kind: SecretKind, typed: &Option<String>, effective: &Option<String>| match typed {
            Some(value) if remember => persist_secret(&profile_id, kind, Some(value)),
            _ if remember && effective.is_some() => Ok(()),
            _ => persist_secret(&profile_id, kind, None),
        };
    sync_secret(SecretKind::Password, &typed_password, &password)?;
    sync_secret(
        SecretKind::KeyPassphrase,
        &typed_passphrase,
        &key_passphrase,
    )?;

    // 第三步（持锁）：重新读取并再核对一遍再写入。中间那段没有锁，别的窗口或进程可能改过存储；
    // 收藏目录、常用命令这些不在表单里的内容也必须取这一刻的值，否则会把期间的修改盖掉。
    let written = (|| {
        let _guard = lock_store()?;
        let mut store = load_store()?;
        let current = check_against_store(
            &store,
            request_id,
            name,
            &profile_id,
            jump_profile_id.as_deref(),
        )?;
        let (bookmarks, post_commands) = current
            .as_ref()
            .map(|p| (p.bookmarks.clone(), p.post_commands.clone()))
            .unwrap_or_default();
        let created_at = current.map(|p| p.created_at).unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
        });
        let profile = ConnectionProfile {
            id: profile_id.clone(),
            name: name.to_string(),
            host: host.to_string(),
            port: request.port,
            username: username.to_string(),
            auth_kind,
            key_path: request.key_path.filter(|p| !p.trim().is_empty()),
            password: None,
            key_passphrase: None,
            created_at,
            bookmarks,
            post_commands,
            remember_secrets: remember,
            jump_profile_id,
        };
        store.profiles.retain(|p| p.id != profile.id);
        store.profiles.push(profile.clone());
        save_store(&store)?;
        Ok::<_, String>(profile)
    })();
    let profile = match written {
        Ok(profile) => profile,
        Err(error) => {
            // 新建没有成功：刚写进钥匙串的条目没有配置与之对应，不能留下。
            // 编辑已有配置时不动：那里可能是用户原来保存的密码。
            if existing.is_none() {
                log::warn!(
                    "profile_save_failed_after_keychain id={profile_id}: removing its secrets"
                );
                delete_secret(&profile_id, SecretKind::Password);
                delete_secret(&profile_id, SecretKind::KeyPassphrase);
            }
            return Err(error);
        }
    };
    Ok(ConnectionProfile {
        password,
        key_passphrase,
        ..profile
    })
}

/// 针对存储的某一刻内容核对一次保存：编辑的配置必须还在、名称不能与别的配置重复、跳板机链合法。
/// 返回正在编辑的那份配置（新建时为 None）。保存流程在钥匙串操作前后各核对一次。
fn check_against_store(
    store: &ProfileStore,
    request_id: Option<&str>,
    name: &str,
    profile_id: &str,
    jump_profile_id: Option<&str>,
) -> Result<Option<ConnectionProfile>, String> {
    let existing = match request_id {
        Some(id) => Some(
            store
                .profiles
                .iter()
                .find(|p| p.id == id)
                .cloned()
                .ok_or_else(|| {
                    crate::tr!("连接配置不存在", "Connection profile not found").to_string()
                })?,
        ),
        None => None,
    };
    let editing_id = existing.as_ref().map(|p| p.id.as_str());
    if store
        .profiles
        .iter()
        .any(|p| p.name == name && Some(p.id.as_str()) != editing_id)
    {
        return Err(crate::tr!(
            format!("已有名为「{name}」的服务器，请换一个名称"),
            format!("A server named \"{name}\" already exists; choose a different name")
        ));
    }
    validate_jump(
        &store.profiles,
        editing_id.unwrap_or(profile_id),
        jump_profile_id,
    )?;
    Ok(existing)
}

pub fn delete_profile(id: String) -> Result<(), String> {
    let guard = lock_store()?;
    let mut store = load_store()?;
    // 删掉仍被引用的跳板机，依赖它的服务器会在下次连接时莫名失败；让用户先改掉引用。
    let dependents: Vec<&str> = store
        .profiles
        .iter()
        .filter(|p| p.jump_profile_id.as_deref() == Some(id.as_str()))
        .map(|p| p.name.as_str())
        .collect();
    if !dependents.is_empty() {
        let names = dependents.join("、");
        return Err(crate::tr!(
            format!("这台服务器是「{names}」的跳板机，请先修改它们的「经由」设置再删除"),
            format!("This server is the jump host for \"{names}\"; change their \"via\" setting before deleting it")
        ));
    }
    let before = store.profiles.len();
    store.profiles.retain(|p| p.id != id);
    if store.profiles.len() == before {
        return Err(crate::tr!("连接配置不存在", "Connection profile not found").into());
    }
    save_store(&store)?;
    // 钥匙串可能弹授权框，放掉存储锁再删（原因见 save_profile）。
    drop(guard);
    delete_secret(&id, SecretKind::Password);
    delete_secret(&id, SecretKind::KeyPassphrase);
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct UpdateProfileExtrasRequest {
    pub id: String,
    pub bookmarks: Option<Vec<String>>,
    pub post_commands: Option<Vec<String>>,
}

/// 上限：列表是给人挑的，太长反而找不到；也避免前端异常时无限追加。
const MAX_PROFILE_LIST_ITEMS: usize = 20;

/// 清洗列表：去空白、去重并保留首次出现的顺序（越靠前越常用）。
fn normalize_list(items: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    items
        .into_iter()
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty() && seen.insert(item.clone()))
        .take(MAX_PROFILE_LIST_ITEMS)
        .collect()
}

/// 只更新收藏目录 / 常用命令，不触碰凭据：这些操作发生在传输页，不应要求重新输入密码。
pub fn update_profile_extras(
    request: UpdateProfileExtrasRequest,
) -> Result<ConnectionProfile, String> {
    let _guard = lock_store()?;
    let mut store = load_store()?;
    let profile = store
        .profiles
        .iter_mut()
        .find(|p| p.id == request.id)
        .ok_or_else(|| crate::tr!("连接配置不存在", "Connection profile not found").to_string())?;
    if let Some(bookmarks) = request.bookmarks {
        profile.bookmarks = normalize_list(bookmarks);
    }
    if let Some(commands) = request.post_commands {
        profile.post_commands = normalize_list(commands);
    }
    let updated = profile.clone();
    save_store(&store)?;
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_list_trims_dedups_and_keeps_order() {
        let input = vec![
            " /opt/app/ ".to_string(),
            "".to_string(),
            "/data/".to_string(),
            "/opt/app/".to_string(),
        ];
        assert_eq!(normalize_list(input), vec!["/opt/app/", "/data/"]);
    }

    #[test]
    fn old_profile_json_without_extras_still_loads() {
        let json = r#"{"id":"1","name":"a","host":"h","port":22,"username":"u",
            "auth_kind":"password","key_path":null,"created_at":0}"#;
        let profile: ConnectionProfile = serde_json::from_str(json).unwrap();
        assert!(profile.bookmarks.is_empty() && profile.post_commands.is_empty());
        // 旧配置里存过密码的用户不应在升级后突然失去「记住密码」。
        assert!(profile.remember_secrets);
        assert!(profile.jump_profile_id.is_none());
    }

    fn profile(id: &str, jump: Option<&str>) -> ConnectionProfile {
        ConnectionProfile {
            id: id.into(),
            name: id.into(),
            host: "h".into(),
            port: 22,
            username: "u".into(),
            auth_kind: AuthKind::Password,
            key_path: None,
            password: None,
            key_passphrase: None,
            created_at: 0,
            bookmarks: vec![],
            post_commands: vec![],
            remember_secrets: true,
            jump_profile_id: jump.map(Into::into),
        }
    }

    #[test]
    fn a_save_is_checked_against_the_store_as_it_is_now() {
        let store = ProfileStore {
            profiles: vec![profile("a", None), profile("b", None)],
        };
        let check = |id: Option<&str>, name: &str| {
            check_against_store(&store, id, name, "new-id", None).map(|p| p.map(|p| p.id))
        };
        // 新建：名称没人用就行。
        assert_eq!(check(None, "fresh"), Ok(None));
        // 编辑：保留自己的名称不算重名，改成别人的名称才算。
        let own = store.profiles[0].name.clone();
        let other = store.profiles[1].name.clone();
        assert_eq!(check(Some("a"), &own), Ok(Some("a".into())));
        assert!(check(Some("a"), &other).is_err());
        assert!(check(None, &own).is_err());
        // 等钥匙串授权的那段时间里配置被删掉了：第二次核对必须拦下，不能悄悄把它重新建出来。
        assert!(check(Some("gone"), "fresh").is_err());
    }

    #[test]
    fn jump_chain_validation() {
        let profiles = vec![
            profile("bastion", None),
            profile("mid", Some("bastion")),
            profile("app", Some("mid")),
        ];
        assert!(validate_jump(&profiles, "new", None).is_ok());
        assert!(validate_jump(&profiles, "new", Some("mid")).is_ok());
        // 自己经由自己、或经由一台最终又经由自己的服务器，都是循环。
        assert!(validate_jump(&profiles, "bastion", Some("bastion")).is_err());
        assert!(validate_jump(&profiles, "bastion", Some("app")).is_err());
        assert!(validate_jump(&profiles, "new", Some("missing")).is_err());
    }

    #[test]
    fn jump_chain_length_is_capped() {
        let profiles = vec![
            profile("a", None),
            profile("b", Some("a")),
            profile("c", Some("b")),
            profile("d", Some("c")),
        ];
        assert!(validate_jump(&profiles, "new", Some("c")).is_ok());
        assert!(validate_jump(&profiles, "new", Some("d")).is_err());
    }
}
