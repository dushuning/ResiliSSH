import { isDownloadMode, showTransferView, syncBusyLock } from "./transferView";
import { filterHistory } from "./listFilters";
import { hasServerDraft, rememberServerDraft, resolveServerDraft } from "./serverDraft";
// 传输历史与断点：列表渲染、一键复用、继续未完成的传输。
import { t } from "../i18n";
import { createEmptyState } from "../ui/emptyState";
import { icons } from "../ui/icons";
import { invoke } from "@tauri-apps/api/core";
import { connectionPayload, prepareConnection, updateAuthFields, updateConnectionSummary } from "./connection";
import { showConfirm } from "./dialogs";
import { authTypeSelect, historyList, historyStatus, hostInput, keyPathInput, localPathInput, navHistoryBadge, pendingList, pendingSection, portInput, profileSelect, remotePathInput, statusText, transferBtn, usernameInput } from "./dom";
import { describeError, fileNameOf, formatBytes, formatTime } from "./format";
import { showPage } from "./nav";
import { checkpointForForm, checkpointMatchesForm, selectLocalPathsExpanded, selectRemotePathsExpanded, updateDropZoneState, updateResolvedPathHint } from "./paths";
import { clearProbeResult, scheduleBackgroundProbe, updateTransferStatePanel } from "./probe";
import { setProgressState, setStatus } from "./progress";
import { applyProfile, findProfileFor, restoreCredentialsFromProfile, resetServerForm } from "./servers";
import { isBusy, occupy, state } from "./state";
import { getTransferredBytes, setTransferDirection } from "./transfer";
import { DownloadCheckpoint, TransferDirection, UploadCheckpoint, UploadHistoryEntry } from "./types";

export const HISTORY_STATUS_LABEL: Record<string, string> = {
  completed: t("完成"),
  failed: t("失败"),
  cancelled: t("已取消"),
  partial: t("部分成功"),
};


export function entryIcon(direction: TransferDirection): HTMLSpanElement {
  const el = document.createElement("span");
  el.className = `entry-icon${direction === "download" ? " is-download" : ""}`;
  el.innerHTML = direction === "download" ? icons.download : icons.upload;
  return el;
}


export function entryMain(title: string, meta: string): HTMLDivElement {
  const main = document.createElement("div");
  main.className = "entry-main";
  const t = document.createElement("div");
  t.className = "entry-title";
  t.textContent = title;
  t.title = title;
  const m = document.createElement("div");
  m.className = "entry-meta";
  m.textContent = meta;
  m.title = meta;
  main.append(t, m);
  return main;
}


export function makeButton(label: string, className: string, onClick: () => void): HTMLButtonElement {
  const btn = document.createElement("button");
  btn.type = "button";
  btn.className = className;
  btn.textContent = label;
  btn.addEventListener("click", onClick);
  return btn;
}


/**
 * 未完成的传输单独列在历史页顶部：断点以前只藏在传输页的提示条里，
 * 用户关掉应用再打开时很难发现「还能接着传」。
 */
export function renderPendingTransfers() {
  // 正在传的那个任务不算「未完成」：它的断点就是当前任务本身，列出来只会让人以为有遗留任务。
  // 传输期间表单是锁定的，内容就是这个任务，所以「与表单对应」即「正在传」。
  const running = state.isTransferring ? state.run.direction : null;
  const isRunningTask = (direction: TransferDirection, cp: UploadCheckpoint | DownloadCheckpoint) =>
    running === direction && checkpointMatchesForm(cp, direction === "download");
  const items: { direction: TransferDirection; cp: UploadCheckpoint | DownloadCheckpoint }[] = [
    ...state.saved.pendingUploads.map((cp) => ({ direction: "upload" as const, cp })),
    ...state.saved.pendingDownloads.map((cp) => ({ direction: "download" as const, cp })),
  ].filter(({ direction, cp }) => cp.status !== "completed" && !isRunningTask(direction, cp));

  navHistoryBadge.textContent = String(items.length);
  navHistoryBadge.classList.toggle("hidden", items.length === 0);
  pendingSection.classList.toggle("hidden", items.length === 0);

  pendingList.replaceChildren(
    ...items.map(({ direction, cp }) => {
      const row = document.createElement("div");
      row.className = "pending-item";
      const transferred = getTransferredBytes(cp);
      const name = fileNameOf(direction === "download" ? cp.remote_path : cp.local_path);
      const target = direction === "download" ? cp.local_path : `${cp.host}:${cp.remote_path}`;

      const progress = document.createElement("div");
      progress.className = "pending-progress";
      const track = document.createElement("div");
      track.className = "pending-track";
      const fill = document.createElement("div");
      fill.className = "pending-fill";
      fill.style.width = `${cp.file_size > 0 ? (transferred / cp.file_size) * 100 : 0}%`;
      track.append(fill);
      const label = document.createElement("span");
      label.textContent = `${formatBytes(transferred)} / ${formatBytes(cp.file_size)}`;
      progress.append(track, label);

      const actions = document.createElement("div");
      actions.className = "pending-actions";
      actions.append(
        makeButton(t("清除"), "btn btn-plain btn-small", () => void clearCheckpointFor(direction, cp)),
        makeButton(t("继续"), "btn btn-primary btn-small", () => void resumePendingTransfer(direction, cp)),
      );

      row.append(entryIcon(direction), entryMain(name, target), actions, progress);
      return row;
    }),
  );
}


export function renderHistory() {
  const query = document.querySelector<HTMLInputElement>("#historySearch")?.value ?? "";
  const filter = document.querySelector<HTMLSelectElement>("#historyFilter")?.value ?? "";
  const entries = filterHistory(state.saved.history, query, filter);
  if (entries.length === 0) {
    const filtered = state.saved.history.length > 0;
    const { empty, title, detail } = createEmptyState(icons.history);
    title.textContent = filtered ? t("没有匹配的传输记录") : t("还没有传输记录");
    detail.textContent = filtered ? t("试试其他关键词，或清除当前筛选。") : t("传输结束后，可在这里查看结果或复用路径。");
    const action = document.createElement("button");
    action.type = "button";
    action.className = "btn btn-secondary btn-small";
    action.textContent = filtered ? t("显示全部") : t("前往传输");
    action.addEventListener("click", () => {
      if (!filtered) return void showPage("transfer");
      const search = document.querySelector<HTMLInputElement>("#historySearch")!;
      search.value = "";
      document.querySelector<HTMLSelectElement>("#historyFilter")!.value = "";
      renderHistory();
      search.focus();
    });
    empty.append(action);
    historyList.replaceChildren(empty);
    return;
  }
  historyList.replaceChildren(
    ...entries.map((entry) => {
      const direction: TransferDirection = entry.direction === "download" ? "download" : "upload";
      const row = document.createElement("div");
      row.className = "history-row";
      const batch = entry.batch;
      const name = batch?.label ?? fileNameOf(direction === "download" ? entry.remote_path : entry.local_path);
      const retries = entry.retry_count > 0 ? t(" · 重连 {retry_count} 次", { retry_count: entry.retry_count }) : "";
      // 批量记录写出成功了几个：「完成」「失败」的状态标签本身说明不了部分成功的程度。
      const count = batch
        ? batch.done_count === batch.file_count
          ? t("{count} 个文件", { count: batch.file_count }) + " · "
          : t("{done} / {count} 个文件成功", { done: batch.done_count, count: batch.file_count }) + " · "
        : "";
      const meta = `${entry.username}@${entry.host} · ${count}${formatBytes(entry.file_size)} · ${formatTime(entry.finished_at)}${retries}`;
      const chip = document.createElement("span");
      const partial = Boolean(batch && entry.status === "failed" && batch.done_count > 0);
      const status = partial ? "partial" : entry.status;
      chip.className = `status-chip ${status}`;
      chip.textContent = HISTORY_STATUS_LABEL[status] ?? entry.status;
      if (entry.message) chip.title = entry.message;
      row.append(
        entryIcon(direction),
        entryMain(name, meta),
        chip,
        batch && batch.roots.length === 0
          ? reuseUnavailableNote()
          : makeButton(t("复用"), "btn btn-secondary btn-small", () => void reuseHistoryEntry(entry)),
      );
      return row;
    }),
  );
}


function reuseUnavailableNote(): HTMLSpanElement {
  const note = document.createElement("span");
  note.className = "entry-note";
  note.textContent = t("选择过多，无法复用");
  return note;
}


export async function reuseHistoryEntry(entry: UploadHistoryEntry) {
  reportHistoryFeedback("");
  // 复用会改写服务器和路径；批量的文件间隙、命令执行期间这些仍在被使用。
  if (isBusy()) {
    reportHistoryFeedback(t("传输进行中，完成后再操作"), "error");
    return;
  }
  setTransferDirection(entry.direction === "download" ? "download" : "upload");
  const profile = findProfileFor(entry.host, entry.port, entry.username);
  if (profile) {
    profileSelect.value = profile.id;
    await applyProfile(profile);
  } else {
    resetServerForm();
    hostInput.value = entry.host;
    portInput.value = String(entry.port);
    usernameInput.value = entry.username;
    rememberServerDraft();
    updateConnectionSummary();
  }
  showTransferView("compose");
  showPage("transfer");
  if (entry.batch) {
    await reuseBatch(entry);
    return;
  }
  setSingleFilePaths(entry.local_path, entry.remote_path);
  clearProbeResult();
  scheduleBackgroundProbe();
}

/** 即使首个路径相同，复用单文件时也不能沿用旧批次中其余文件。 */
function setSingleFilePaths(local: string, remote: string) {
  const selection = state.selection[state.transferDirection];
  selection.paths = [];
  localPathInput.value = local;
  remotePathInput.value = remote;
  updateDropZoneState();
  updateResolvedPathHint();
}


/** 按当初选择的路径重新展开：文件夹里新增或删掉的文件都会如实反映。 */
async function reuseBatch(entry: UploadHistoryEntry) {
  const roots = entry.batch?.roots ?? [];
  if (entry.direction === "download") {
    localPathInput.value = entry.local_path;
    await selectRemotePathsExpanded(roots, entry.batch?.excluded ?? []);
  } else {
    remotePathInput.value = entry.remote_path;
    await selectLocalPathsExpanded(roots, entry.batch?.excluded ?? []);
  }
  updateResolvedPathHint();
}


export async function resumePendingTransfer(direction: TransferDirection, cp: UploadCheckpoint | DownloadCheckpoint) {
  reportHistoryFeedback("");
  if (isBusy()) {
    reportHistoryFeedback(t("传输进行中，完成后再操作"), "error");
    return;
  }
  // 启动提示可能与服务器编辑重叠。取消草稿确认时绝不能启动旧表单上的任务。
  if (!(await resolveServerDraft()) || isBusy()) return false;
  await showPage("transfer");
  if (state.ui.page !== "transfer" || isBusy() || hasServerDraft()) return false;
  setTransferDirection(direction);
  showTransferView("compose");
  applyCheckpointToForm(cp);
  updateTransferStatePanel();
  transferBtn.focus();
  return true;
}


type FeedbackKind = "normal" | "error" | "retry";


/**
 * 历史与断点操作的反馈显示在用户所在的页面：从历史页触发时写到历史页标题栏，
 * 否则写到传输页页脚。原先一律写页脚，在历史页点「清除」后看不到任何结果。
 */
function reportHistoryFeedback(message: string, kind: FeedbackKind = "normal") {
  if (state.ui.page !== "history") {
    setStatus(message, kind);
    return;
  }
  historyStatus.textContent = message;
  historyStatus.classList.toggle("error", kind === "error");
  historyStatus.classList.toggle("retry", kind === "retry");
}


export async function clearCheckpointFor(direction: TransferDirection, cp: UploadCheckpoint | DownloadCheckpoint) {
  const download = direction === "download";
  reportHistoryFeedback("");
  // 忙碌时断点属于正在进行（或即将继续）的任务，清掉它会让续传从头开始；后端同样会拒绝。
  if (isBusy()) {
    reportHistoryFeedback(t("传输进行中，完成后再操作"), "error");
    return;
  }
  const confirmed = await showConfirm(
    t("清除断点"),
    download
      ? t("确定清除下载断点？\n\n下次下载将从头开始，已下载的部分（临时文件）会一并删除；本地原有的同名文件不受影响。")
      : t("确定清除上传断点？\n\n下次上传将从头开始，服务器上已传的部分（临时文件）会一并删除；远端原有的同名文件不受影响。"),
    { ok: t("清除断点"), tone: "danger" },
  );
  if (!confirmed) return;
  // 确认框开着的时候用户够不到别的控件，但快捷键仍可能已经启动了任务，所以确认后再查一次。
  if (isBusy()) {
    reportHistoryFeedback(t("传输进行中，完成后再操作"), "error");
    return;
  }

  occupy({ type: "lock", name: "clearingCheckpoint" });
  syncBusyLock();
  try {
    if (download) {
      await invoke("clear_saved_download_checkpoint", { id: cp.id });
      state.saved.pendingDownloads = state.saved.pendingDownloads.filter((item) => item.id !== cp.id);
      updateTransferStatePanel();
      reportHistoryFeedback(t("断点记录已清除"));
      return;
    }
    // 删除服务器上的临时文件需要连接；连接不成（如没有密码）也照常清除断点，只是提示残留位置。
    let connection = null;
    try {
      await prepareConnection();
      connection = connectionPayload();
    } catch (error) {
      console.warn("clear checkpoint without connection", error);
    }
    const outcome = await invoke<{ leftover: string | null }>("clear_saved_checkpoint", { request: connection, id: cp.id });
    state.saved.pendingUploads = state.saved.pendingUploads.filter((item) => item.id !== cp.id);
    updateTransferStatePanel();
    reportHistoryFeedback(
      outcome.leftover
        ? t("断点记录已清除，但服务器上的临时文件 {path} 未能删除，可手动删除", { path: outcome.leftover })
        : t("断点记录已清除"),
      outcome.leftover ? "retry" : "normal",
    );
  } catch (error) {
    // 后端拒绝（如该方向正有传输在跑）或写盘失败：断点仍在，界面状态不动，只把原因告诉用户。
    console.warn("clear checkpoint failed", { direction, error });
    reportHistoryFeedback(describeError(error), "error");
  } finally {
    occupy({ type: "unlock", name: "clearingCheckpoint" });
    syncBusyLock();
  }
}


export async function loadHistory() {
  state.saved.history = await invoke<UploadHistoryEntry[]>("list_upload_history");
  renderHistory();
}


/** 从磁盘重新读取所有未完成的传输。 */
async function loadPendingCheckpoints() {
  const saved = await invoke<{ uploads: UploadCheckpoint[]; downloads: DownloadCheckpoint[]; newest: TransferDirection | null }>("list_saved_checkpoints");
  state.saved.newestDirection = saved.newest;
  state.saved.pendingUploads = saved.uploads;
  state.saved.pendingDownloads = saved.downloads;
}


export async function refreshCheckpointFromDisk() {
  await loadPendingCheckpoints();
  updateTransferStatePanel();
}


/** 把一份断点的服务器和两端路径回填到表单。上传、下载的字段相同，只是含义对调，不需要两份代码。 */
function applyCheckpointToForm(checkpoint: UploadCheckpoint | DownloadCheckpoint) {
  resetServerForm();
  setSingleFilePaths(checkpoint.local_path, checkpoint.remote_path);
  hostInput.value = checkpoint.host;
  portInput.value = String(checkpoint.port);
  usernameInput.value = checkpoint.username;
  authTypeSelect.value = checkpoint.auth_kind === "private_key" ? "key" : "password";
  if (checkpoint.key_path) keyPathInput.value = checkpoint.key_path;
  updateAuthFields();
  restoreCredentialsFromProfile(checkpoint.host, checkpoint.port, checkpoint.username);
  // 自动回填属于恢复基线，不能被导航守卫误判成用户尚未保存的编辑。
  rememberServerDraft();
  updateConnectionSummary();

  setProgressState("idle");

  // 断点状态由传输页顶部的状态面板统一呈现，页脚不再重复一遍。
  statusText.textContent = "";
}


/**
 * 传输被取消后调用：重新读取断点，并把「当前表单这个任务」的断点回填到表单
 * （断点里的路径是连接后解析出的完整路径，比用户填的目录更准确）。
 * 只认与表单对应的那一份：这个任务若没留下断点（一个字节都没传成），不能拿别的任务来改写表单。
 */
export async function restoreCheckpointForForm() {
  await loadPendingCheckpoints();
  const checkpoint = checkpointForForm(isDownloadMode());
  // 取消后只更新路径，保留当前会话凭据和所选的同地址配置。
  if (checkpoint && !hasServerDraft() && !state.activeQueue) {
    setSingleFilePaths(checkpoint.local_path, checkpoint.remote_path);
  }
  updateTransferStatePanel();
}


/**
 * 重新读取未完成的传输，并把当前方向上最近的那一个回填到表单（仅启动时）。
 * 表单里有未保存的服务器编辑时只刷新列表，不覆盖用户正在改的内容。
 */
export async function restoreActiveCheckpoint() {
  await loadPendingCheckpoints();
  const latest = isDownloadMode() ? state.saved.pendingDownloads[0] : state.saved.pendingUploads[0];
  if (latest && !hasServerDraft()) applyCheckpointToForm(latest);
  updateTransferStatePanel();
}

