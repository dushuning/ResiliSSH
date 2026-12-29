import { isDownloadMode } from "./transferView";
import { remoteBreadcrumbs } from "./listFilters";
import { activateModal, deactivateModal } from "../ui/modalFocus";
// 远端目录浏览对话框：选目录（上传）或多选文件（下载）。
import { showConfirm } from "./dialogs";
import { t } from "../i18n";
import { icons } from "../ui/icons";
import { invoke } from "@tauri-apps/api/core";
import { connectionPayload, prepareConnection } from "./connection";
import { CONFIRM_ANIM_MS } from "./constants";
import { browseRemoteBtn, remoteBrowseRefreshBtn, remoteBrowseNewDirBtn, remoteBrowseCreateDirBtn, remoteBrowseGoBtn, remoteBrowseHint, remoteBrowseList, remoteBrowseNewDirName, remoteBrowseNewDirRow, remoteBrowseOverlay, remoteBrowsePath, remoteBrowseSelectDirBtn, remoteBrowseShowHidden, remoteBrowseStatus, remoteBrowseTitle, remoteBrowseUpBtn, remotePathInput } from "./dom";
import { describeError, formatBytes } from "./format";
import { expandRemotePaths, reportExpansionWarnings, setSelectedDownloads, updateResolvedPathHint } from "./paths";
import { clearProbeResult, scheduleBackgroundProbe } from "./probe";
import { setStatus } from "./progress";
import { isBusy, state } from "./state";
import { RemoteDirEntry, RemoteDirListing } from "./types";

export function updateRemoteBrowseModeUi() {
  const download = isDownloadMode();
  remoteBrowseTitle.textContent = download ? t("浏览远端文件") : t("浏览远端目录");
  remoteBrowseSelectDirBtn.classList.toggle("hidden", download);
  remoteBrowseSelectDirBtn.textContent = t("选择此目录");
  remoteBrowseHint.textContent = download
    ? t("勾选文件或文件夹以下载；点击文件夹名称进入目录")
    : t("点击文件夹名称进入；点击文件名称选中");
}


export function openRemoteBrowseOverlay() {
  remoteBrowseOverlay.classList.remove("hidden", "is-visible");
  activateModal(remoteBrowseOverlay, remoteBrowsePath);
  requestAnimationFrame(() => {
    requestAnimationFrame(() => {
      remoteBrowseOverlay.classList.add("is-visible");
    });
  });
}


export function closeRemoteBrowseOverlay() {
  remoteBrowseOverlay.classList.remove("is-visible");
  // 作废在途的列目录请求：对话框关了之后才返回的结果不能再写进列表。
  // 被作废的请求不会自己恢复按钮（见 loadRemoteBrowseDir），所以在这里恢复。
  const generation = ++state.ui.remoteBrowseGeneration;
  endRemoteBrowseLoading();
  window.setTimeout(() => {
    // 关闭动画期间又被打开（代次已变）：不能把新打开的对话框藏掉、清空。
    if (generation !== state.ui.remoteBrowseGeneration) return;
    remoteBrowseOverlay.classList.add("hidden");
    deactivateModal(remoteBrowseOverlay);
    remoteBrowseList.replaceChildren();
    remoteBrowseStatus.textContent = "";
    state.ui.remoteBrowse = null;
    hideRemoteBrowseNewDirForm();
  }, CONFIRM_ANIM_MS);
}


export function showRemoteBrowseNewDirForm() {
  remoteBrowseNewDirRow.classList.remove("hidden");
  remoteBrowseNewDirName.value = "";
  remoteBrowseNewDirName.focus();
}


export function hideRemoteBrowseNewDirForm() {
  remoteBrowseNewDirRow.classList.add("hidden");
  remoteBrowseNewDirName.value = "";
}


export function setRemoteBrowseStatus(message: string, kind: "normal" | "error" = "normal") {
  remoteBrowseStatus.textContent = message;
  remoteBrowseStatus.classList.toggle("error", kind === "error");
}


/**
 * 下载模式下在当前目录勾选的远端条目（路径 → 是否文件夹）；切换目录时清空，
 * 避免把不同目录的同名文件下到同一处互相覆盖。
 */
export const remoteBrowsePicked = new Map<string, boolean>();


export function updateRemoteBrowsePickButton() {
  if (!isDownloadMode()) return;
  const count = remoteBrowsePicked.size;
  const hasDir = [...remoteBrowsePicked.values()].some(Boolean);
  remoteBrowseSelectDirBtn.classList.toggle("hidden", count === 0);
  remoteBrowseSelectDirBtn.textContent = hasDir
    ? t("选择 {count} 项", { count })
    : t("选择 {count} 个文件", { count });
}


/**
 * 确认下载选择。含文件夹时先让后端在服务器上递归展开：文件夹本身不能直接下载，
 * 队列需要的是逐个文件及其相对目录，才能在本地还原同样的结构。
 */
export async function applyRemoteDownloadPicks(picked: string[]) {
  if (picked.length === 0 || remoteBrowseLoading) return;
  if (!picked.some((path) => remoteBrowsePicked.get(path))) {
    // 带上列表里已知的大小，批量下载才能显示总进度。
    const sizes = new Map(state.ui.remoteBrowse?.entries.map((e) => [e.path, e.size]) ?? []);
    setSelectedDownloads(
      picked,
      picked.map((path) => ({ path, rel_dir: "", size: sizes.get(path) ?? 0 })),
    );
    state.selection.download.roots = [...picked];
    closeRemoteBrowseOverlay();
    return;
  }
  const generation = ++state.ui.remoteBrowseGeneration;
  beginRemoteBrowseLoading();
  setRemoteBrowseStatus(t("正在列出文件夹内容…"));
  try {
    const expanded = await expandRemotePaths(picked);
    if (generation !== state.ui.remoteBrowseGeneration || !isDownloadMode()) return;
    if (expanded.entries.length === 0) {
      setRemoteBrowseStatus(t("所选文件夹里没有可下载的文件"), "error");
      return;
    }
    setSelectedDownloads(
      expanded.entries.map((e) => e.path),
      expanded.entries,
    );
    state.selection.download.roots = [...picked];
    closeRemoteBrowseOverlay();
    reportExpansionWarnings(expanded);
  } catch (error) {
    if (generation !== state.ui.remoteBrowseGeneration) return;
    console.warn("remote_browse_expand_failed", { error });
    setRemoteBrowseStatus(describeError(error), "error");
  } finally {
    if (generation === state.ui.remoteBrowseGeneration) endRemoteBrowseLoading();
  }
}


/** 「显示隐藏文件」的偏好跨次保留：需要它的人（如要下载 .env）每次都要找，很烦。 */
const SHOW_HIDDEN_STORAGE_KEY = "resiliss-remote-show-hidden";
remoteBrowseShowHidden.checked = localStorage.getItem(SHOW_HIDDEN_STORAGE_KEY) === "1";
remoteBrowseShowHidden.addEventListener("change", () => {
  localStorage.setItem(SHOW_HIDDEN_STORAGE_KEY, remoteBrowseShowHidden.checked ? "1" : "0");
  if (state.ui.remoteBrowse) {
    renderRemoteBrowseListing(state.ui.remoteBrowse);
    updateRemoteBrowseCount(state.ui.remoteBrowse);
  }
});


/** 以点开头的文件（.bashrc、.cache 等）默认不显示：挑要传的文件时它们只是干扰。 */
function visibleEntries(listing: RemoteDirListing): RemoteDirEntry[] {
  return remoteBrowseShowHidden.checked
    ? listing.entries
    : listing.entries.filter((entry) => !entry.name.startsWith("."));
}


/** 状态行写明隐藏了多少项，免得用户以为文件不见了。 */
export function updateRemoteBrowseCount(listing: RemoteDirListing) {
  const shown = visibleEntries(listing).length;
  const hidden = listing.entries.length - shown;
  setRemoteBrowseStatus(
    hidden > 0
      ? t("{length} 项，另有 {hidden} 个隐藏项", { length: shown, hidden })
      : t("{length} 项", { length: shown }),
  );
}


export function renderRemoteBrowseListing(listing: RemoteDirListing) {
  // 同目录刷新保留选择；删除或改变类型的条目不能继续使用旧选择。
  if (state.ui.remoteBrowse?.path !== listing.path) remoteBrowsePicked.clear();
  const available = new Map(listing.entries.map((entry) => [entry.path, entry.is_dir]));
  for (const [path, isDir] of remoteBrowsePicked) {
    if (available.get(path) !== isDir) remoteBrowsePicked.delete(path);
  }
  updateRemoteBrowsePickButton();
  state.ui.remoteBrowse = listing;
  remoteBrowsePath.value = listing.path;
  const breadcrumbs = document.querySelector<HTMLElement>("#remoteBrowseBreadcrumbs");
  breadcrumbs?.replaceChildren(...remoteBreadcrumbs(listing.path).map((part) => {
    const button = document.createElement("button");
    button.type = "button";
    button.className = "btn btn-plain btn-small";
    button.textContent = part.label;
    button.title = part.path;
    button.disabled = part.path === listing.path;
    button.addEventListener("click", () => void loadRemoteBrowseDir(part.path));
    return button;
  }));
  remoteBrowseUpBtn.disabled = !listing.parent;

  remoteBrowseList.replaceChildren();
  const entries = visibleEntries(listing);
  if (entries.length === 0) {
    const empty = document.createElement("div");
    empty.className = "remote-browse-empty";
    empty.textContent = t("此目录为空");
    remoteBrowseList.appendChild(empty);
    return;
  }

  for (const entry of entries) {
    const row = document.createElement("div");
    row.className = `remote-browse-item${entry.is_dir ? " is-dir" : " is-file"}`;
    row.dataset.path = entry.path;
    row.dataset.isDir = entry.is_dir ? "1" : "0";

    const icon = document.createElement("span");
    icon.className = "remote-browse-icon";
    // 图标是本地静态 SVG 常量，不含远端数据，可安全用 innerHTML。
    icon.innerHTML = entry.is_dir ? icons.folder : icons.file;

    const name = document.createElement("button");
    name.type = "button";
    name.className = "remote-browse-name";
    name.textContent = entry.name;

    const meta = document.createElement("span");
    meta.className = "remote-browse-meta";
    meta.textContent = entry.is_dir ? t("目录") : formatBytes(entry.size);

    if (isDownloadMode()) {
      const checkbox = document.createElement("input");
      checkbox.type = "checkbox";
      checkbox.checked = remoteBrowsePicked.has(entry.path);
      checkbox.setAttribute("aria-label", t("选择 {name}", { name: entry.name }));
      row.classList.toggle("selected", checkbox.checked);
      checkbox.addEventListener("change", () => {
        if (checkbox.checked) remoteBrowsePicked.set(entry.path, entry.is_dir);
        else remoteBrowsePicked.delete(entry.path);
        row.classList.toggle("selected", checkbox.checked);
        updateRemoteBrowsePickButton();
      });
      row.appendChild(checkbox);
      // 文件名称同样可勾选；目录名称单独负责导航，避免双击造成选择抖动。
      name.addEventListener("click", () => {
        if (entry.is_dir) void handleRemoteBrowseEntryActivate(entry);
        else checkbox.click();
      });
    } else {
      name.addEventListener("click", () => void handleRemoteBrowseEntryActivate(entry));
    }
    row.append(icon, name, meta);
    remoteBrowseList.appendChild(row);
  }
}


export async function handleRemoteBrowseEntryActivate(entry: RemoteDirEntry) {
  if (entry.is_dir) {
    await loadRemoteBrowseDir(entry.path);
    return;
  }

  if (isDownloadMode()) {
    applyRemoteBrowseSelection(entry.path, false);
    return;
  }

  remotePathInput.value = entry.path;
  updateResolvedPathHint();
  clearProbeResult();
  scheduleBackgroundProbe();
  closeRemoteBrowseOverlay();
}


export async function createRemoteBrowseDir() {
  if (remoteBrowseLoading) return;
  const dirName = remoteBrowseNewDirName.value.trim();
  if (!dirName) {
    setRemoteBrowseStatus(t("请输入目录名称"), "error");
    return;
  }

  const parentPath = state.ui.remoteBrowse?.path ?? remoteBrowsePath.value.trim();
  if (!parentPath) {
    setRemoteBrowseStatus(t("请先进入父目录"), "error");
    return;
  }

  beginRemoteBrowseLoading();
  remoteBrowseCreateDirBtn.disabled = true;
  setRemoteBrowseStatus(t("正在创建…"));
  // 创建也占一个代次，关闭后返回的结果不能改写下一次浏览。
  const generation = ++state.ui.remoteBrowseGeneration;

  try {
    await prepareConnection();
    if (generation !== state.ui.remoteBrowseGeneration) return;
    const listing = await invoke<RemoteDirListing>("create_remote_dir", {
      request: {
        ...connectionPayload(),
        parent_path: parentPath,
        dir_name: dirName,
      },
    });
    if (generation !== state.ui.remoteBrowseGeneration) return;
    hideRemoteBrowseNewDirForm();
    renderRemoteBrowseListing(listing);
    setRemoteBrowseStatus(t("已创建「{dirName}」", { dirName }));
  } catch (error) {
    if (generation !== state.ui.remoteBrowseGeneration) return;
    setRemoteBrowseStatus(describeError(error), "error");
  } finally {
    if (generation === state.ui.remoteBrowseGeneration) endRemoteBrowseLoading();
  }
}


let remoteBrowseLoading = false;

/** 请求期间冻结旧列表，避免操作尚未更新的目录或重复展开。关闭仍可用。 */
function beginRemoteBrowseLoading() {
  remoteBrowseLoading = true;
  browseRemoteBtn.disabled = true;
  remoteBrowseGoBtn.disabled = true;
  remoteBrowseUpBtn.disabled = true;
  remoteBrowseRefreshBtn.disabled = true;
  remoteBrowseSelectDirBtn.disabled = true;
  remoteBrowseNewDirBtn.disabled = true;
  remoteBrowseShowHidden.disabled = true;
  remoteBrowsePath.disabled = true;
  remoteBrowseList.inert = true;
  remoteBrowseList.setAttribute("aria-busy", "true");
}

/** 仅由当前请求恢复控件，旧请求不能解锁新请求的界面。 */
function endRemoteBrowseLoading() {
  remoteBrowseLoading = false;
  remoteBrowseCreateDirBtn.disabled = false;
  browseRemoteBtn.disabled = isBusy();
  remoteBrowseGoBtn.disabled = false;
  remoteBrowseUpBtn.disabled = !state.ui.remoteBrowse?.parent;
  remoteBrowseRefreshBtn.disabled = false;
  remoteBrowseSelectDirBtn.disabled = false;
  remoteBrowseNewDirBtn.disabled = false;
  remoteBrowseShowHidden.disabled = false;
  remoteBrowsePath.disabled = false;
  remoteBrowseList.inert = false;
  remoteBrowseList.setAttribute("aria-busy", "false");
}


/**
 * 列出远端目录。每次请求占一个代次，只有最新的请求可以写回界面：
 * 弱网下一次列目录要几秒，期间用户可能已关掉对话框或点进了别的目录，
 * 迟到的旧结果如果照常渲染，列表就会跳回用户已经离开的目录。
 */
export async function loadRemoteBrowseDir(path?: string) {
  if (remoteBrowseLoading) return;
  const target = path?.trim() || remoteBrowsePath.value.trim();
  const beforeConfirm = state.ui.remoteBrowseGeneration;
  if (remoteBrowsePicked.size && target !== state.ui.remoteBrowse?.path) {
    const confirmed = await showConfirm(t("切换目录"), t("切换目录将清除当前勾选，是否继续？"));
    if (!confirmed || beforeConfirm !== state.ui.remoteBrowseGeneration) return;
  }
  const generation = ++state.ui.remoteBrowseGeneration;
  const isCurrent = () => generation === state.ui.remoteBrowseGeneration;
  beginRemoteBrowseLoading();
  setRemoteBrowseStatus(t("正在加载…"));

  try {
    await prepareConnection();
    if (generation !== state.ui.remoteBrowseGeneration) return;
    const listing = await invoke<RemoteDirListing>("list_remote_dir", {
      request: {
        ...connectionPayload(),
        path: target || null,
      },
    });
    if (!isCurrent()) return;
    renderRemoteBrowseListing(listing);
    updateRemoteBrowseCount(listing);
  } catch (error) {
    if (isCurrent()) setRemoteBrowseStatus(describeError(error), "error");
  } finally {
    // 已被更新的请求或关闭动作取代时，按钮状态归对方管。
    if (isCurrent()) endRemoteBrowseLoading();
  }
}


export function applyRemoteBrowseSelection(path: string, isDir: boolean) {
  if (isDownloadMode()) {
    if (isDir) return;
    remotePathInput.value = path;
  } else {
    remotePathInput.value = path.endsWith("/") ? path : `${path}/`;
  }
  updateResolvedPathHint();
  clearProbeResult();
  scheduleBackgroundProbe();
  closeRemoteBrowseOverlay();
}


/** 打开流程在途：准备连接要读钥匙串、核对主机指纹，弱网下是几秒，期间按钮仍可点。 */
let remoteBrowseOpening = false;

export async function openRemoteBrowseDialog() {
  if (isBusy() || remoteBrowseOpening) return;

  remoteBrowseOpening = true;
  try {
    await prepareConnection();
  } catch (error) {
    setStatus(describeError(error), "error");
    return;
  } finally {
    remoteBrowseOpening = false;
  }
  // 等待期间用户可能已经开始了传输（⌘↩）：此时再打开，对话框会盖在进行中视图上，
  // 在里面选文件还会改写任务正在使用的远端路径和下载选择。
  if (isBusy()) return;

  remoteBrowsePicked.clear();
  updateRemoteBrowseModeUi();
  hideRemoteBrowseNewDirForm();
  openRemoteBrowseOverlay();
  const initialPath = remotePathInput.value.trim() || undefined;
  remoteBrowsePath.value = initialPath ?? "";
  await loadRemoteBrowseDir(initialPath);
}

