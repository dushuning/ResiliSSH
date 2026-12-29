import { syncServerActions, updateSaveCommandButton } from "./transferView";
import { invalidateSelectionRequest } from "./selectionRequest";
import { matchesSearch } from "./selectionReview";
import { hasServerDraft, rememberServerDraft, resolveServerDraft, updateDraftIndicator } from "./serverDraft";
// 服务器配置：已保存服务器、~/.ssh/config 导入、表单与配置之间的同步。
import { t } from "../i18n";
import { invoke } from "@tauri-apps/api/core";
import { restorePostCommand } from "./command";
import { DEFAULT_SSH_PORT } from "./constants";
import { loadProfileSecrets, sessionSecrets, setConnectionStatus, updateAuthFields, updateAuthHintVisibility, updateConnectionSummary } from "./connection";
import { authTypeSelect, hostInput, hostSelect, jumpProfileSelect, keyPassphraseInput, keyPathInput, navServerCount, onboardingActions, onboardingDetail, passwordInput, portInput, postCommandInput, profileNameInput, profileSelect, rememberSecretsInput, saveProfileBtn, serverList, usernameInput } from "./dom";
import { showPage } from "./nav";
import { clearLastProbe } from "./probe";
import { isBusy, state } from "./state";
import { ConnectionProfile, SshHostEntry } from "./types";

/** 最近使用的目录最多列几个：太多会把收藏挤出视野。 */
export const RECENT_DIR_LIMIT = 6;


export async function saveProfileExtras(
  profile: ConnectionProfile,
  changes: { bookmarks?: string[]; post_commands?: string[] },
) {
  const updated = await invoke<ConnectionProfile>("update_connection_profile_extras", {
    request: { id: profile.id, ...changes },
  });
  const index = state.saved.profiles.findIndex((p) => p.id === updated.id);
  if (index >= 0) state.saved.profiles[index] = updated;
  return updated;
}


export function restoreCredentialsFromProfile(host: string, port: number, username: string) {
  const profile = state.saved.profiles.find(
    (p) => p.host === host && p.port === port && p.username === username,
  );
  if (!profile) return;

  profileSelect.value = profile.id;
  profileNameInput.value = profile.name;
  setJumpSelection(profile.jump_profile_id);

  // 这里由启动时自动恢复断点触发，不主动读钥匙串（会弹授权框）；
  // 真正连接前由 ensureCredentialsLoaded 按需补齐密码。

  restorePostCommand();
  setConnectionStatus(t("已匹配服务器「{name}」", { name: profile.name }), "ok");
  updateConnectionSummary();
}


/** 按 host/port/user 找到已保存的服务器，用于带出凭据；找不到时只回填地址。 */
export function findProfileFor(host: string, port: number, username: string): ConnectionProfile | undefined {
  return state.saved.profiles.find((p) => p.host === host && p.port === port && p.username === username);
}


export function defaultProfileName(): string {
  const alias = hostSelect.value.trim();
  if (alias) return alias;
  const user = usernameInput.value.trim();
  const host = hostInput.value.trim();
  if (user && host) return `${user}@${host}`;
  return host || user;
}


/** 记住上次用的服务器，下次启动直接选中它。 */
const LAST_SERVER_STORAGE_KEY = "resiliss-last-server";

/**
 * 启动时选中上次用的服务器（只有一台时就选它）。大多数人反复往同一台服务器传，
 * 每次打开都要先在下拉里选一遍是多余的一步；而且此时卡片上显示的「未保存的服务器」
 * 会让人以为之前保存的配置丢了。已经由断点恢复选中了服务器时不覆盖。
 */
export async function restoreLastServer() {
  // 断点属于未保存的服务器时，下拉框是空的、回填的地址又被记成了草稿基线（不算未保存的编辑），
  // 前两个条件都拦不住；再套用上次的服务器，表单就成了「断点的文件路径 + 另一台服务器的地址」。
  // 所以地址栏已有内容就不再覆盖。
  if (hasServerDraft() || profileSelect.value || hostInput.value.trim() || state.saved.profiles.length === 0) return;
  const lastId = localStorage.getItem(LAST_SERVER_STORAGE_KEY);
  const profile =
    state.saved.profiles.find((p) => p.id === lastId) ??
    (state.saved.profiles.length === 1 ? state.saved.profiles[0] : undefined);
  if (!profile) return;
  profileSelect.value = profile.id;
  await applyProfile(profile);
}


export async function applyProfile(profile: ConnectionProfile) {
  invalidateSelectionRequest();
  hostSelect.value = "";
  localStorage.setItem(LAST_SERVER_STORAGE_KEY, profile.id);
  hostInput.value = profile.host;
  portInput.value = String(profile.port);
  usernameInput.value = profile.username;
  authTypeSelect.value = profile.auth_kind === "private_key" ? "key" : "password";
  // 没有私钥路径的服务器（密码登录）也要清空：否则上一台的路径留在隐藏字段里，
  // 之后把这台改成私钥登录并保存时会被一并带过去。
  keyPathInput.value = profile.key_path ?? "";

  passwordInput.value = "";
  keyPassphraseInput.value = "";
  profileNameInput.value = profile.name;
  setJumpSelection(profile.jump_profile_id);
  // 预检结论（「远端已是最新」等）是针对上一台服务器的，换了服务器就不再成立。
  clearLastProbe();
  updateAuthFields();
  updateConnectionSummary();

  restorePostCommand();
  rememberSecretsInput.checked = profile.remember_secrets;
  updateAuthHintVisibility();
  if (!profile.remember_secrets) {
    const cached = sessionSecrets.get(profile.id);
    if (cached) {
      passwordInput.value = cached.password;
      keyPassphraseInput.value = cached.passphrase;
      updateConnectionSummary();
      setConnectionStatus("", "ok");
      rememberServerDraft();
      return;
    }
    // 「不保存密码、需要输入」已由密码框下方的说明讲清楚，这里不再重复一遍。
    setConnectionStatus("", "normal");
    rememberServerDraft();
    return;
  }
  rememberServerDraft();
  // 用户主动选择服务器时才读钥匙串：此时弹出系统授权框是可预期的。
  const secrets = await loadProfileSecrets(profile.id).catch((error) => {
    if (profileSelect.value === profile.id) {
      setConnectionStatus(String(error), "error");
    }
    console.warn("profile_credentials_failed", { id: profile.id, error });
    return null;
  });
  if (!secrets) return;
  if (profileSelect.value !== profile.id || hasServerDraft()) return; // 读取期间切换或编辑，不覆盖新输入
  passwordInput.value = secrets.password ?? "";
  keyPassphraseInput.value = secrets.key_passphrase ?? "";
  updateConnectionSummary();
  updateAuthHintVisibility();

  if (profile.auth_kind === "password") {
    setConnectionStatus(
      secrets.password
        ? ""
        : t("已加载「{name}」，请填写密码后点保存", { name: profile.name }),
      secrets.password ? "ok" : "normal",
    );
  } else {
    setConnectionStatus("", "ok");
  }
  rememberServerDraft();
}


export async function loadProfiles() {
  state.saved.profiles = await invoke<ConnectionProfile[]>("list_saved_profiles");
  profileSelect.replaceChildren();
  const defaultOption = document.createElement("option");
  defaultOption.value = "";
  defaultOption.textContent = t("未保存的服务器");
  profileSelect.appendChild(defaultOption);

  for (const profile of state.saved.profiles) {
    const option = document.createElement("option");
    option.value = profile.id;
    option.textContent = profile.name;
    profileSelect.appendChild(option);
  }
  renderJumpOptions();
  renderServerList();
  renderOnboarding();
}


export function profileById(id: string | null | undefined): ConnectionProfile | undefined {
  return id ? state.saved.profiles.find((p) => p.id === id) : undefined;
}


/**
 * 「经由」下拉框：列出可作为跳板机的其他已保存服务器。不能选自己，
 * 也不列出最终又经由当前服务器的那些（会成环）；后端保存时还会再校验一次。
 */
export function renderJumpOptions() {
  const selfId = profileSelect.value;
  const keep = jumpProfileSelect.value;
  const direct = document.createElement("option");
  direct.value = "";
  direct.textContent = t("直接连接");
  const candidates = state.saved.profiles.filter((p) => p.id !== selfId && !jumpChainIncludes(p, selfId));
  jumpProfileSelect.replaceChildren(
    direct,
    ...candidates.map((p) => {
      const option = document.createElement("option");
      option.value = p.id;
      option.textContent = `${p.name} (${p.username}@${p.host}${p.port === DEFAULT_SSH_PORT ? "" : `:${p.port}`})`;
      return option;
    }),
  );
  jumpProfileSelect.value = candidates.some((p) => p.id === keep) ? keep : "";
}


function jumpChainIncludes(profile: ConnectionProfile, id: string): boolean {
  if (!id) return false;
  const seen = new Set<string>();
  let hop = profileById(profile.jump_profile_id);
  while (hop && !seen.has(hop.id)) {
    if (hop.id === id) return true;
    seen.add(hop.id);
    hop = profileById(hop.jump_profile_id);
  }
  return false;
}


export function setJumpSelection(jumpId: string | null | undefined) {
  renderJumpOptions();
  jumpProfileSelect.value = profileById(jumpId) ? (jumpId as string) : "";
}


/**
 * ssh config 里的 ProxyJump 写的是别名或 user@host:port，这里找出对应的已保存服务器：
 * 先按名称（导入时名称默认就是别名），再按地址。找不到返回 undefined，由调用方提示先保存跳板机。
 */
export function findProfileForJumpSpec(spec: string): ConnectionProfile | undefined {
  const byName = state.saved.profiles.find((p) => p.name === spec);
  if (byName) return byName;
  const match = /^(?:([^@]+)@)?(\[[^\]]+\]|[^:]+)(?::(\d+))?$/.exec(spec);
  if (!match) return undefined;
  const [, user, rawHost, rawPort] = match;
  const host = rawHost.replace(/^\[|\]$/g, "");
  const port = rawPort ? Number(rawPort) : DEFAULT_SSH_PORT;
  return state.saved.profiles.find(
    (p) => p.host === host && p.port === port && (!user || p.username === user),
  );
}


/** 服务器页左侧列表；选中项即「当前使用的服务器」，与传输页顶部的选择器保持一致。 */
export function renderServerList() {
  navServerCount.textContent = String(state.saved.profiles.length);
  navServerCount.classList.toggle("hidden", state.saved.profiles.length === 0);
  if (state.saved.profiles.length === 0) {
    const empty = document.createElement("div");
    empty.className = "list-empty";
    empty.textContent = t("还没有保存的服务器\n在右侧填写后点「保存」");
    serverList.replaceChildren(empty);
    return;
  }
  const query = document.querySelector<HTMLInputElement>("#serverSearch")!.value;
  const filtered = state.saved.profiles.filter((profile) => matchesSearch(query, [profile.name, profile.host, profile.username, String(profile.port)]));
  if (filtered.length === 0) {
    const empty = document.createElement("div");
    empty.className = "list-empty";
    empty.textContent = t("没有匹配的服务器");
    serverList.replaceChildren(empty);
    return;
  }
  serverList.replaceChildren(
    ...filtered.map((profile) => {
      const item = document.createElement("button");
      item.type = "button";
      item.className = "server-item";
      item.dataset.id = profile.id;
      item.setAttribute("role", "option");
      const name = document.createElement("span");
      name.className = "server-item-name";
      name.textContent = profile.name;
      const meta = document.createElement("span");
      meta.className = "server-item-meta";
      const jump = profileById(profile.jump_profile_id);
      meta.textContent =
        `${profile.username}@${profile.host}${profile.port === DEFAULT_SSH_PORT ? "" : `:${profile.port}`}` +
        (jump ? t(" · 经 {name}", { name: jump.name }) : "");
      item.append(name, meta);
      item.disabled = isBusy();
      item.addEventListener("click", async () => {
        if (!(await resolveServerDraft())) return;
        profileSelect.value = profile.id;
        void applyProfile(profile);
      });
      return item;
    }),
  );
  highlightSelectedServer();
}


export function highlightSelectedServer() {
  serverList.querySelectorAll<HTMLButtonElement>(".server-item").forEach((item) => {
    const selected = item.dataset.id === profileSelect.value;
    item.classList.toggle("selected", selected);
    item.setAttribute("aria-selected", String(selected));
  });
}


/** 新建：清空编辑表单并取消选中，避免用户在已有服务器上改着改着覆盖了它。 */
export async function startNewServer() {
  if (!(await resolveServerDraft())) return;
  resetServerForm();
  rememberServerDraft();
  profileNameInput.focus();
}


/**
 * 清空编辑表单的所有连接字段。任何一项漏清都会被带进新服务器：
 * 曾出现过上一台的私钥路径残留，保存后新服务器拿着别人的私钥去认证。
 */
export function resetServerForm() {
  hostSelect.value = "";
  invalidateSelectionRequest();
  profileSelect.value = "";
  profileNameInput.value = "";
  postCommandInput.value = "";
  updateSaveCommandButton();
  hostInput.value = "";
  portInput.value = String(DEFAULT_SSH_PORT);
  usernameInput.value = "";
  authTypeSelect.value = "key";
  keyPathInput.value = "";
  passwordInput.value = "";
  keyPassphraseInput.value = "";
  rememberSecretsInput.checked = true;
  setJumpSelection(null);
  setConnectionStatus("");
  clearLastProbe();
  updateAuthFields();
  updateConnectionSummary();
}


/** ~/.ssh/config 里的主机别名，首次使用引导据此给出「一键导入」。 */
let sshConfigAliases: string[] = [];
/** 引导里最多列几个主机：多了会把传输页撑满，其余到「服务器」页的导入下拉框里选。 */
const ONBOARDING_HOST_LIMIT = 6;


export async function loadHosts() {
  const hosts = await invoke<SshHostEntry[]>("list_hosts");
  sshConfigAliases = hosts.map((host) => host.alias);
  for (const host of hosts) {
    const option = document.createElement("option");
    option.value = host.alias;
    option.textContent = host.alias;
    hostSelect.appendChild(option);
  }
  renderOnboarding();
}


/**
 * 首次使用（还没有保存任何服务器）时在传输页给出下一步：原来只有一句「点编辑添加」，
 * 而大多数人的 ~/.ssh/config 里已经有现成的主机，点一下就能导入。
 */
export function renderOnboarding() {
  syncServerActions();
  if (state.saved.profiles.length) return;
  const aliases = sshConfigAliases.slice(0, ONBOARDING_HOST_LIMIT);
  onboardingDetail.textContent = aliases.length > 0
    ? t("在 ~/.ssh/config 里找到了这些主机，点一个即可导入：")
    : t("填写主机、用户名和认证方式后保存，之后每次直接选择即可。");
  const hostButtons = aliases.map((alias) => {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "btn btn-secondary btn-small";
    btn.textContent = alias;
    btn.title = alias;
    btn.disabled = isBusy();
    btn.addEventListener("click", () => void importFromOnboarding(alias));
    return btn;
  });
  const addBtn = document.createElement("button");
  addBtn.type = "button";
  addBtn.disabled = isBusy();
  addBtn.className = aliases.length > 0 ? "btn btn-plain btn-small" : "btn btn-primary btn-small";
  addBtn.textContent = aliases.length > 0 ? t("手动添加…") : t("添加服务器");
  addBtn.addEventListener("click", () => {
    showPage("servers");
    startNewServer();
  });
  onboardingActions.replaceChildren(...hostButtons, addBtn);
}


/** 导入后停在「服务器」页让用户确认再保存：ssh config 里没有密码等信息，可能还要补填。 */
async function importFromOnboarding(alias: string) {
  showPage("servers");
  if (!(await resolveServerDraft())) return;
  hostSelect.value = alias;
  if (!(await applyHostSelection(alias))) return;
  setConnectionStatus(t("已从 ~/.ssh/config 填入「{alias}」，确认无误后点「保存」", { alias }), "ok");
  saveProfileBtn.focus();
}


export async function applyHostSelection(alias: string) {
  if (!alias) return;
  const selected = profileSelect.value;
  const stillCurrent = () => hostSelect.value === alias && profileSelect.value === selected
    && state.ui.page === "servers" && !hasServerDraft() && !isBusy();
  let entry: SshHostEntry | null;
  try {
    entry = await invoke<SshHostEntry | null>("get_host", { alias });
  } catch {
    entry = null;
  }
  if (!stillCurrent()) return false;
  if (!entry) {
    hostSelect.value = "";
    setConnectionStatus(t("无法读取主机配置，请检查 ~/.ssh/config 后重试。"), "error");
    return false;
  }
  // 导入即新建一台服务器：从空白表单开始，ssh config 没写的字段不能沿用之前选中的服务器。
  resetServerForm();
  hostSelect.value = alias;
  rememberServerDraft();

  if (entry.hostname) hostInput.value = entry.hostname;
  if (entry.user) usernameInput.value = entry.user;
  if (entry.port) portInput.value = String(entry.port);
  if (entry.identity_file) {
    authTypeSelect.value = "key";
    keyPathInput.value = entry.identity_file;
    updateAuthFields();
  }
  profileNameInput.value = alias;
  const jumpResolved = applyProxyJump(entry.proxy_jump);
  updateConnectionSummary();
  updateDraftIndicator();
  return jumpResolved;
}


function applyProxyJump(spec: string | null) {
  if (!spec) {
    setJumpSelection(null);
    return true;
  }
  const jump = findProfileForJumpSpec(spec);
  setJumpSelection(jump?.id);
  if (!jump) {
    setConnectionStatus(
      t("ssh 配置中该主机经由 {spec} 连接，请先导入并保存 {spec}，再在「经由」中选择它", { spec }),
      "error",
    );
  }
  return Boolean(jump);
}

