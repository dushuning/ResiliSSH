import { syncServerActions, currentProfile, updateBookmarkButton } from "./transferView";
import { requestTemporaryPassword } from "../ui/temporarySecret";
import { state } from "./state";
// 当前连接参数的读取与校验：表单 → 后端连接参数、钥匙串密码的会话缓存、连接状态展示。
import { t } from "../i18n";
import { invoke } from "@tauri-apps/api/core";
import { DEFAULT_SSH_PORT } from "./constants";
import { showConfirm } from "./dialogs";
import { authHint, authTypeSelect, connectionStatus, connectionSummary, hostInput, jumpProfileSelect, keyFields, keyPassphraseInput, keyPathInput, passwordFields, passwordInput, portInput, profileSelect, rememberRow, rememberSecretsInput, usernameInput } from "./dom";
import { updateTransferStatePanel } from "./probe";
import { highlightSelectedServer, profileById } from "./servers";
import { ConnectionProfile, ConnectionReadiness, HostKeyInfo, ProfileSecrets } from "./types";

export function getConnectionReadiness(): ConnectionReadiness {
  const host = hostInput.value.trim();
  const user = usernameInput.value.trim();
  const port = Number(portInput.value) || DEFAULT_SSH_PORT;
  const profileSelected = profileSelect.value !== "";
  const profileLabel = profileSelected
    ? (profileSelect.options[profileSelect.selectedIndex]?.textContent ?? "").trim()
    : "";

  if (!host && !user) {
    return { ready: false, summary: t("未配置连接") };
  }

  const endpoint = user && host ? `${user}@${host}:${port}` : host || user;
  const issues: string[] = [];

  if (!host) issues.push(t("缺主机"));
  if (!user) issues.push(t("缺用户名"));

  const needsPassword = authTypeSelect.value === "password";
  const missingPassword = needsPassword && !passwordInput.value;
  const missingKey = !needsPassword && !keyPathInput.value.trim();

  // 已保存的服务器密码在钥匙串里、连接时才读取，此时输入框为空不代表缺密码。
  if (missingPassword && !profileRemembersSecrets()) issues.push(t("缺密码"));
  if (missingKey) issues.push(t("缺私钥"));
  if (!profileSelected && (missingPassword || missingKey)) {
    issues.unshift(t("未选连接"));
  }

  if (issues.length === 0) {
    // 选择器本身已显示服务器名称，摘要只补充地址；未保存的连接才需要在摘要里说明。
    const base = profileLabel ? endpoint : t("{endpoint} · 未保存", { endpoint });
    const jump = profileById(jumpProfileSelect.value);
    const summary = jump ? t("{base} · 经 {name}", { base, name: jump.name }) : base;
    return { ready: true, summary };
  }

  return {
    ready: false,
    summary: endpoint,
    detail: issues.join(" · "),
  };
}


export function updateConnectionSummary() {
  syncServerActions();
  const readiness = getConnectionReadiness();
  let summaryText: string;
  if (!hostInput.value.trim() && !usernameInput.value.trim()) {
    summaryText = t("请选择服务器，或点「编辑」添加连接");
  } else if (readiness.detail) {
    summaryText = `${readiness.summary} · ${readiness.detail}`;
  } else {
    summaryText = readiness.summary;
  }
  connectionSummary.textContent = summaryText;
  connectionSummary.title = readiness.ready ? t("连接配置已填写，实际连接状态以测试或传输结果为准") : summaryText;
  // 配置齐全不等于在线；连接测试结果在服务器页单独展示。
  connectionSummary.classList.remove("ok");
  connectionSummary.classList.toggle("warn", !readiness.ready);
  updateAuthHintVisibility();
  highlightSelectedServer();
  updateBookmarkButton();
}


/** 「记住密码」只在需要输入秘密（密码登录或填了私钥口令）时显示，私钥免口令时不打扰用户。 */
export function updateAuthHintVisibility() {
  const needsSecret = authTypeSelect.value === "password" || Boolean(keyPassphraseInput.value);
  rememberRow.classList.toggle("hidden", !needsSecret);
  authHint.classList.toggle("hidden", !needsSecret);
  authHint.textContent = rememberSecretsInput.checked
    ? t("密码与私钥口令保存在 macOS 钥匙串中，不会写入配置文件")
    : t("不保存密码：只在本次运行中使用，下次选择该服务器时需要重新输入");
}


/**
 * 不记住密码的服务器，本次运行中输入过的密码/口令暂存在内存里：切到别的服务器再切回来不必重输，
 * 退出应用即丢失，正是「仅本次使用」的含义。
 */
export const sessionSecrets = new Map<string, { password: string; passphrase: string }>();


export function rememberForSession() {
  const id = profileSelect.value;
  if (!id || profileRemembersSecrets()) return;
  sessionSecrets.set(id, { password: passwordInput.value, passphrase: keyPassphraseInput.value });
}


/** 选中的已保存服务器是否把密码存在钥匙串里；未保存的连接视为否。 */
export function profileRemembersSecrets(): boolean {
  return currentProfile()?.remember_secrets ?? false;
}


export function validateConnectionBeforeTransfer(): void {
  const readiness = getConnectionReadiness();
  if (readiness.ready) return;

  const host = hostInput.value.trim();
  const user = usernameInput.value.trim();
  const profileSelected = profileSelect.value !== "";

  if (!host || !user) {
    throw new Error(
      t("还没有选择服务器。请在上方选择已保存的服务器，或到「服务器」页添加"),
    );
  }

  if (authTypeSelect.value === "password" && !passwordInput.value) {
    throw new Error(
      profileSelected
        ? t("所选服务器没有保存密码。请到「服务器」页填写密码并保存")
        : t("密码为空。请到「服务器」页填写密码"),
    );
  }

  if (authTypeSelect.value === "key" && !keyPathInput.value.trim()) {
    throw new Error(t("请到「服务器」页选择私钥文件"));
  }

  throw new Error(
    readiness.detail
      ? t("连接未就绪（{detail}）。请到「服务器」页检查", { detail: readiness.detail })
      : t("连接未就绪，请到「服务器」页检查"),
  );
}


export function updateAuthFields() {
  const isKey = authTypeSelect.value === "key";
  keyFields.classList.toggle("hidden", !isKey);
  passwordFields.classList.toggle("hidden", isKey);
  updateConnectionSummary();
  updateTransferStatePanel();
  updateAuthHintVisibility();
}


/** 本次运行中已确认可信的 host:port，避免每次浏览目录/预检都多一次握手（弱网下很贵）。 */
export const trustedHostsThisSession = new Set<string>();


/**
 * 任何会发送凭据的连接前调用：未知主机先展示指纹让用户确认，再写入应用 known_hosts。
 * 后端 connect_session 仍会强制校验，这里只是把「拒绝连接」变成可操作的确认流程。
 * 经跳板机时从最外层的跳板机开始逐跳确认：要先信任并连上跳板机，才拿得到它后面那台的指纹。
 */
export async function ensureHostTrusted(): Promise<void> {
  const hops: ConnectionPayload[] = [];
  for (let hop: ConnectionPayload | null = connectionPayload(); hop; hop = hop.jump) hops.unshift(hop);
  for (const [index, hop] of hops.entries()) {
    await ensureHopTrusted(hop, index < hops.length - 1);
  }
}


async function ensureHopTrusted(hop: ConnectionPayload, isJumpHost: boolean): Promise<void> {
  const { host, port, jump } = hop;
  const hostId = `${host}:${port}`;
  if (trustedHostsThisSession.has(hostId)) return;

  const info = await invoke<HostKeyInfo>("check_host_key", { request: { host, port, jump } });
  if (info.status === "changed") {
    throw new Error(
      t("服务器 {hostId} 的指纹与已记录的不一致（当前 {fingerprint}），可能遭遇中间人攻击，已拒绝连接。\n", { hostId, fingerprint: info.fingerprint }) +
        t("如确认服务器重装过系统，请从 ~/.ssh/known_hosts 或 ~/Library/Application Support/ResiliSSH/known_hosts 中删除旧记录后重试。"),
    );
  }
  if (info.status === "unknown") {
    const trusted = await showConfirm(
      isJumpHost ? t("首次连接该跳板机") : t("首次连接该服务器"),
      `${hostId}\n${info.key_type}\n${info.fingerprint}\n\n` +
        t("请与服务器管理员核对上面的指纹（服务器上可运行 ssh-keygen -lf /etc/ssh/ssh_host_*_key.pub）。确认信任后将记住该服务器。"),
      { ok: t("信任并连接"), tone: "warn" },
    );
    if (!trusted) throw new Error(t("未信任该服务器，已取消连接"));
    await invoke("trust_host_key", {
      request: { host, port, fingerprint: info.fingerprint, jump },
    });
  }
  trustedHostsThisSession.add(hostId);
}


/** 与后端 ConnectionRequest 对应；jump 递归描述跳板机链。 */
export interface ConnectionPayload {
  host: string;
  port: number;
  username: string;
  auth_type: string;
  password: string;
  key_path: string;
  key_passphrase: string;
  jump: ConnectionPayload | null;
  /** 仅跳板机带：这组参数来自哪个已保存的服务器，后端据此从钥匙串取凭据。 */
  profile_id?: string;
}


/** 与后端 MAX_JUMP_HOPS 一致：防御异常数据形成的超长或成环链，后端也会再校验。 */
const MAX_JUMP_HOPS = 3;


export function connectionPayload(): ConnectionPayload {
  if (state.run.connection) return state.run.connection;
  return {
    host: hostInput.value.trim(),
    port: Number(portInput.value) || DEFAULT_SSH_PORT,
    username: usernameInput.value.trim(),
    auth_type: authTypeSelect.value,
    password: passwordInput.value,
    key_path: keyPathInput.value.trim(),
    key_passphrase: keyPassphraseInput.value,
    jump: jumpPayload(profileById(jumpProfileSelect.value), 1),
  };
}


/**
 * 用户为跳板机临时输入的密码（没有保存密码、或钥匙串里取不到时才会问）。
 * 保存在钥匙串里的跳板机凭据不经过这里：请求里带上 profile_id，由后端连接时自己去取。
 * 以前是先把它们读到界面、暂存在这个表里、再原样随每次请求传回后端——跳板机的密码从不在界面上显示，
 * 这一来一回毫无必要。不记住密码的跳板机则取本次运行中用户输入过的值（sessionSecrets）。
 */
const jumpSecrets = new Map<string, { password: string; passphrase: string }>();


function jumpPayload(profile: ConnectionProfile | undefined, depth: number): ConnectionPayload | null {
  if (!profile || depth > MAX_JUMP_HOPS) return null;
  const secrets = jumpSecrets.get(profile.id) ?? sessionSecrets.get(profile.id);
  return {
    host: profile.host,
    port: profile.port,
    username: profile.username,
    auth_type: profile.auth_kind === "private_key" ? "key" : "password",
    password: secrets?.password ?? "",
    key_path: profile.key_path ?? "",
    key_passphrase: secrets?.passphrase ?? "",
    jump: jumpPayload(profileById(profile.jump_profile_id), depth + 1),
    // 地址和用户名取自这份已保存的配置本身，所以可以让后端按它去钥匙串取凭据
    // （后端会核对两者一致）。表单里的目标服务器不带：用户可能正在改它的地址。
    profile_id: profile.id,
  };
}


/**
 * 连接前确认跳板机链上每一跳都有密码可用：钥匙串里有的由后端自己取，这里只问「有没有」；
 * 没有时向用户临时询问，并指明是哪台跳板机，否则用户只会看到一句「请填写密码」。
 */
async function ensureJumpCredentialsLoaded() {
  let hop = profileById(jumpProfileSelect.value);
  for (let depth = 1; hop && depth <= MAX_JUMP_HOPS; depth++) {
    const provided = jumpSecrets.get(hop.id) ?? sessionSecrets.get(hop.id);
    if (hop.auth_kind === "password" && !provided?.password) {
      const saved = hop.remember_secrets
        ? await invoke<{ has_password: boolean }>("get_profile_secret_status", { id: hop.id })
        : { has_password: false };
      if (!saved.has_password) {
        const password = await requestTemporaryPassword(`${hop.username}@${hop.host}:${hop.port}`);
        if (!password) throw new Error(t("已取消连接"));
        jumpSecrets.set(hop.id, { password, passphrase: provided?.passphrase ?? "" });
      }
    }
    hop = profileById(hop.jump_profile_id);
  }
}


/** 跳板机在「服务器」页改过后，丢掉为它临时输入过的密码，下次连接重新判断。 */
export function forgetJumpSecrets(id?: string) {
  if (id) jumpSecrets.delete(id);
  else jumpSecrets.clear();
}


export function setConnectionStatus(message: string, kind: "normal" | "error" | "ok" = "normal") {
  connectionStatus.textContent = message;
  connectionStatus.classList.remove("error", "ok");
  if (kind === "error") connectionStatus.classList.add("error");
  if (kind === "ok") connectionStatus.classList.add("ok");
}


export async function loadProfileSecrets(id: string): Promise<ProfileSecrets> {
  return invoke<ProfileSecrets>("get_profile_secrets", { id });
}


/**
 * 连接前按需补齐所选服务器的密码/口令：启动时恢复断点不读钥匙串，
 * 拖到用户真正发起连接时才读，避免一打开应用就弹系统授权框。
 */
export async function ensureCredentialsLoaded() {
  const id = profileSelect.value;
  // 设置为不记住密码的服务器，钥匙串里本来就没有，读取只会白白触发授权弹窗。
  if (!id || !profileRemembersSecrets()) return;
  const needsPassword = authTypeSelect.value === "password" && !passwordInput.value;
  const needsPassphrase = authTypeSelect.value === "key" && !keyPassphraseInput.value;
  if (!needsPassword && !needsPassphrase) return;
  const fields = [hostInput, portInput, usernameInput, authTypeSelect, keyPathInput];
  const endpoint = fields.map((field) => field.value);
  const secrets = await loadProfileSecrets(id);
  if (id !== profileSelect.value || fields.some((field, i) => field.value !== endpoint[i])) {
    throw new Error(t("已取消连接"));
  }
  if (needsPassword && !passwordInput.value && secrets.password) passwordInput.value = secrets.password;
  if (needsPassphrase && !keyPassphraseInput.value && secrets.key_passphrase) keyPassphraseInput.value = secrets.key_passphrase;
  updateConnectionSummary();
}


/** 所有会发起 SSH 连接的入口统一走这里：补凭据 → 校验表单 → 确认主机指纹。 */
export async function prepareConnection() {
  await ensureCredentialsLoaded();
  if (authTypeSelect.value === "password" && !passwordInput.value && hostInput.value.trim() && usernameInput.value.trim()) {
    const password = await requestTemporaryPassword(`${usernameInput.value.trim()}@${hostInput.value.trim()}:${portInput.value}`);
    if (!password || state.appClosing) throw new Error(t("已取消连接"));
    passwordInput.value = password;
    rememberForSession();
  }
  validateConnectionBeforeTransfer();
  await ensureJumpCredentialsLoaded();
  await ensureHostTrusted();
  if (state.startInFlight && !state.appClosing) state.run.connection = connectionPayload();
}

