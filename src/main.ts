import { clearStartPhase, isDownloadMode, isQueueSelection, showTransferView, syncBusyLock, updateSaveCommandButton, updateTransferButtonLabel } from "./app/transferView";
import { retryPostCommand } from "./app/result";
import { commandFailureOf } from "./app/ipcErrors";
import { transferEventRouter, commandEvents, type TaskEventIdentity } from "./app/taskEvents";
import { invalidateSelectionRequest } from "./app/selectionRequest";
import { SelectionConflictError } from "./app/selectionModel";
import { revealSelectionConflicts, setupSelectionReview } from "./app/selectionReview";
import { configureServerDraftSave, rememberServerDraft, resolveServerDraft, serverDraftProfileId, updateDraftIndicator } from "./app/serverDraft";
import "./theme.css";
import "./style.css";
import { language, setLanguagePreference, t, type LanguagePreference } from "./i18n";
import { copyText, type ActivityEntry, type LogFilter } from "./ui/activityLog";
import { getVersion } from "@tauri-apps/api/app";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import { clarifyTransferError } from "./app/backendText";
import { requestCancel } from "./app/cancelFlow";
import { handleCloseRequest } from "./app/closeFlow";
import { appendConsoleLine, commandStorageKey, openCommandMenu, toggleSavedCommand } from "./app/command";
import { connectionPayload, forgetJumpSecrets, prepareConnection, rememberForSession, sessionSecrets, setConnectionStatus, updateAuthFields, updateAuthHintVisibility, updateConnectionSummary } from "./app/connection";
import { COPY_FEEDBACK_MS, DEFAULT_SSH_PORT, PAGE_ORDER } from "./app/constants";
import { closeConfirm, showConfirm } from "./app/dialogs";
import { activityLog, appVersion, useServerBtn, authTypeSelect, bookmarkBtn, browseRemoteBtn, cancelBtn, changeFileBtn, clearCheckpointBtn, commandMenu, commandMenuBtn, confirmCancel, confirmOk, confirmOverlay, copyLogBtn, copyReceiptBtn, deleteProfileBtn, editServerBtn, forceOverwriteInput, hostInput, hostSelect, jumpProfileSelect, keyPassphraseInput, keyPathInput, languageHint, localPathInput, miniTransfer, newServerBtn, passwordInput, pathMenu, pathMenuBtn, pickFolderBtn, portInput, postCommandInput, profileNameInput, profileSelect, rememberSecretsInput, remoteBrowseCancelNewDirBtn, remoteBrowseCloseBtn, remoteBrowseCreateDirBtn, remoteBrowseCopyPathBtn, remoteBrowseGoBtn, remoteBrowseRefreshBtn, remoteBrowseNewDirBtn, remoteBrowseNewDirName, remoteBrowseOverlay, remoteBrowsePath, remoteBrowseSelectDirBtn, remoteBrowseUpBtn, remotePathInput, resultBackBtn, resultCard, saveCommandBtn, saveProfileBtn, saveReceiptBtn, statusText, testConnBtn, transferBtn, usernameInput, viewLogBtn } from "./app/dom";
import { describeError } from "./app/format";
import { clearCheckpointFor, renderHistory, loadHistory, refreshCheckpointFromDisk } from "./app/history";
import { showPage } from "./app/nav";
import { openPathMenu, pickLocalFolders, pickLocalPaths, removeSelectedPath, setupDragDrop, toggleBookmark, updateDropZoneState, updateResolvedPathHint } from "./app/paths";
import { clearLastProbe, clearProbeResult, invalidateProbeOnEdit, runBackgroundProbe, updateTransferStatePanel } from "./app/probe";
import { setStatus } from "./app/progress";
import { startQueueFlow } from "./app/queue";
import { clearSavedBatch } from "./app/savedBatch";
import { applyRemoteBrowseSelection, applyRemoteDownloadPicks, closeRemoteBrowseOverlay, createRemoteBrowseDir, hideRemoteBrowseNewDirForm, loadRemoteBrowseDir, openRemoteBrowseDialog, remoteBrowsePicked, setRemoteBrowseStatus, showRemoteBrowseNewDirForm, updateRemoteBrowseModeUi } from "./app/remoteBrowse";
import { startupSequence } from "./app/startup";
import { applyHostSelection, applyProfile, defaultProfileName, loadHosts, loadProfiles, resetServerForm, renderServerList, setJumpSelection, startNewServer } from "./app/servers";
import { applyParallelConnections, applyThemePreference, initLanguagePreference, initParallelConnections, initThemePreference } from "./app/settings";
import { copyReceipt, saveReceipt } from "./app/receipt";
import { isBusy, occupy, state } from "./app/state";
import { getActiveCheckpoint, handleProgressUpdate, handleRetryEvent, setTransferDirection, setTransferring, showStartPhase, startDownloadFlow, startUploadFlow, updateModeHint, updateTransferDirectionUI } from "./app/transfer";
import { ConnectionProfile, DownloadProgressEvent, DownloadRetryEvent, PageId, ThemePreference, TransferDirection, UploadProgressEvent, UploadRetryEvent } from "./app/types";

// 先告诉后端界面语言：之后后端生成的错误信息、活动日志都按这个语言输出。
void invoke("set_language", { language: language() }).catch(() => {
  // 浏览器预览模式下没有后端。
});


authTypeSelect.addEventListener("change", updateAuthFields);

rememberSecretsInput.addEventListener("change", updateAuthHintVisibility);


jumpProfileSelect.addEventListener("change", () => updateConnectionSummary());
copyReceiptBtn.addEventListener("click", () => void copyReceipt());
// 设置页的路径行：点击（或回车/空格）在访达中显示，方便反馈问题时找到日志。
document.querySelectorAll<HTMLElement>("[data-reveal]").forEach((row) => {
  const reveal = () =>
    invoke("reveal_app_location", { location: row.dataset.reveal }).catch((error) =>
      console.warn("reveal failed", error),
    );
  row.addEventListener("click", reveal);
  row.addEventListener("keydown", (event) => {
    if (event.key === "Enter" || event.key === " ") {
      event.preventDefault();
      void reveal();
    }
  });
});
saveReceiptBtn.addEventListener("click", () => void saveReceipt());


profileSelect.addEventListener("change", async () => {
  const id = profileSelect.value;
  profileSelect.value = serverDraftProfileId();
  if (!(await resolveServerDraft())) return;
  profileSelect.value = id;
  if (!id) {
    resetServerForm();
    rememberServerDraft();
    return;
  }
  const profile = state.saved.profiles.find((p) => p.id === id);
  if (profile) await applyProfile(profile);
});


/** 保存供按钮与离开草稿确认复用，失败时留在原页保留输入。 */
async function saveServerDraft(): Promise<boolean> {
  if (state.serverSaving || state.appClosing) return false;
  const name = profileNameInput.value.trim() || defaultProfileName();
  if (!name) {
    setConnectionStatus(t("请先填写连接名称，或选择 SSH Config Host"), "error");
    profileNameInput.focus();
    return false;
  }

  occupy({ type: "lock", name: "savingServer" });
  syncBusyLock();
  try {
    const saved = await invoke<ConnectionProfile>("save_connection_profile", {
      request: {
        // 带上正在编辑的服务器 id：后端据此更新这一台（改名也保留收藏和常用命令）；
        // 为 null 表示新建，重名时后端会报错而不是悄悄覆盖同名的另一台。
        id: profileSelect.value || null,
        name,
        host: hostInput.value.trim(),
        port: Number(portInput.value) || DEFAULT_SSH_PORT,
        username: usernameInput.value.trim(),
        auth_type: authTypeSelect.value,
        key_path: keyPathInput.value.trim() || null,
        password: passwordInput.value || null,
        key_passphrase: keyPassphraseInput.value || null,
        remember_secrets: rememberSecretsInput.checked,
        jump_profile_id: jumpProfileSelect.value || null,
      },
    });
    await loadProfiles();
    profileSelect.value = saved.id;
    profileNameInput.value = saved.name;
    setJumpSelection(saved.jump_profile_id);
    // 这台服务器可能是别的服务器的跳板机，密码改过后要重新读取。
    forgetJumpSecrets(saved.id);
    sessionSecrets.delete(saved.id);
    updateConnectionSummary();
    rememberForSession();
    const stored = !rememberSecretsInput.checked
      ? t("，密码不保存（仅本次使用）")
      : authTypeSelect.value === "password" && passwordInput.value
        ? t("，密码已保存")
        : keyPassphraseInput.value
          ? t("，私钥口令已保存")
          : "";
    rememberServerDraft();
    setConnectionStatus(t("已保存为「{name}」{stored}", { name: saved.name, stored }), "ok");
    return true;
  } catch (error) {
    setConnectionStatus(describeError(error), "error");
    return false;
  } finally {
    occupy({ type: "unlock", name: "savingServer" });
    syncBusyLock();
  }
}
configureServerDraftSave(saveServerDraft);
saveProfileBtn.addEventListener("click", () => void saveServerDraft());


deleteProfileBtn.addEventListener("click", async () => {
  const id = profileSelect.value;
  if (!id) {
    setConnectionStatus(t("请先选择要删除的连接"), "error");
    return;
  }
  const confirmed = await showConfirm(
    t("删除服务器"),
    t("确定删除「{name}」？它的收藏目录和常用命令会一并删除，钥匙串里保存的密码也会清除。", {
      name: profileNameInput.value.trim(),
    }),
    { ok: t("删除"), tone: "danger" },
  );
  if (!confirmed) return;

  occupy({ type: "lock", name: "savingServer" });
  syncBusyLock();
  try {
    await invoke("delete_connection_profile", { id });
    sessionSecrets.delete(id);
    forgetJumpSecrets(id);
    localStorage.removeItem(commandStorageKey());
    resetServerForm();
    rememberServerDraft();
    await loadProfiles();
    setConnectionStatus(t("连接配置已删除"), "ok");
  } catch (error) {
    setConnectionStatus(describeError(error), "error");
  } finally {
    occupy({ type: "unlock", name: "savingServer" });
    syncBusyLock();
  }
});


hostSelect.addEventListener("change", async () => {
  const alias = hostSelect.value;
  if (await resolveServerDraft()) await applyHostSelection(alias);
});


[hostInput, usernameInput, portInput].forEach((input) => {
  input.addEventListener("input", () => {
    updateConnectionSummary();
    // 预检结论和断点是否匹配都取决于服务器地址，改了就要重新判断。
    clearLastProbe();
    if (!profileNameInput.value.trim()) {
      profileNameInput.placeholder = defaultProfileName() || t("保存名称，如 myserver 或 user@host");
    }
  });
});


[passwordInput, keyPathInput, keyPassphraseInput].forEach((input) => {
  input.addEventListener("input", () => {
    updateConnectionSummary();
    updateAuthHintVisibility();
  });
});


document.querySelectorAll('input[name="transferDirection"]').forEach((input) => {
  input.addEventListener("change", () => {
    const selected = document.querySelector<HTMLInputElement>(
      'input[name="transferDirection"]:checked',
    );
    setTransferDirection((selected?.value as TransferDirection) ?? "upload");
    clearProbeResult();
    // 只刷新断点状态，不回填表单：切方向时用断点里的服务器和路径覆盖用户正在填的内容，
    // 是把「看一眼另一个方向」变成了「丢掉当前输入」。回填只在启动时和点「继续」时做。
    void refreshCheckpointFromDisk().catch((error) => console.warn("failed to refresh checkpoint", error));
  });
});


document.querySelectorAll('input[name="transferMode"]').forEach((input) => {
  input.addEventListener("change", updateModeHint);
});


confirmCancel.addEventListener("click", () => closeConfirm("cancel"));

confirmOk.addEventListener("click", () => closeConfirm("ok"));

confirmOverlay.addEventListener("click", (event) => {
  if (event.target === confirmOverlay) closeConfirm("dismissed");
});

document.addEventListener("keydown", (event) => {
  if (
    event.key === "Escape" &&
    confirmOverlay.classList.contains("is-visible") &&
    !state.ui.confirmClosing
  ) {
    closeConfirm("dismissed");
    return;
  }
  if (
    event.key === "Escape" &&
    remoteBrowseOverlay.classList.contains("is-visible")
  ) {
    closeRemoteBrowseOverlay();
  }
});


browseRemoteBtn.addEventListener("click", () => {
  void openRemoteBrowseDialog();
});


// 页脚的「取消」与右上角的关闭按钮是同一个动作。
document.querySelector("#remoteBrowseCancelBtn")!.addEventListener("click", () => remoteBrowseCloseBtn.click());

remoteBrowseCloseBtn.addEventListener("click", () => {
  closeRemoteBrowseOverlay();
});


remoteBrowseOverlay.addEventListener("click", (event) => {
  if (event.target === remoteBrowseOverlay) {
    closeRemoteBrowseOverlay();
  }
});


remoteBrowseRefreshBtn.addEventListener("click", () => {
  if (state.ui.remoteBrowse) void loadRemoteBrowseDir(state.ui.remoteBrowse.path);
});

remoteBrowseCopyPathBtn.addEventListener("click", async () => {
  const path = state.ui.remoteBrowse?.path;
  if (!path) return;
  try {
    await copyText(path);
    setRemoteBrowseStatus(t("路径已复制"));
  } catch (error) {
    console.warn("remote_browse_copy_failed", { error });
    setRemoteBrowseStatus(describeError(error), "error");
  }
});


remoteBrowseGoBtn.addEventListener("click", () => {
  void loadRemoteBrowseDir(remoteBrowsePath.value);
});


remoteBrowsePath.addEventListener("keydown", (event) => {
  if (event.key === "Enter") {
    event.preventDefault();
    void loadRemoteBrowseDir(remoteBrowsePath.value);
  }
});


remoteBrowseUpBtn.addEventListener("click", () => {
  if (state.ui.remoteBrowse?.parent) {
    void loadRemoteBrowseDir(state.ui.remoteBrowse.parent);
  }
});


remoteBrowseSelectDirBtn.addEventListener("click", () => {
  if (isDownloadMode()) {
    // 保持列表中的显示顺序，下载顺序与用户看到的一致。
    const picked = (state.ui.remoteBrowse?.entries ?? [])
      .map((entry) => entry.path)
      .filter((path) => remoteBrowsePicked.has(path));
    void applyRemoteDownloadPicks(picked);
    return;
  }
  const path = state.ui.remoteBrowse?.path ?? remoteBrowsePath.value.trim();
  if (!path) return;
  applyRemoteBrowseSelection(path, true);
});


remoteBrowseNewDirBtn.addEventListener("click", () => {
  showRemoteBrowseNewDirForm();
});


remoteBrowseCreateDirBtn.addEventListener("click", () => {
  void createRemoteBrowseDir();
});


remoteBrowseCancelNewDirBtn.addEventListener("click", () => {
  hideRemoteBrowseNewDirForm();
});


remoteBrowseNewDirName.addEventListener("keydown", (event) => {
  if (event.key === "Enter") {
    event.preventDefault();
    void createRemoteBrowseDir();
  }
});


// 服务器配好（或测试通过）之后的下一步就是去传文件：给一个直达的入口，不必再去侧边栏切页。
useServerBtn.addEventListener("click", () => showPage("transfer"));


testConnBtn.addEventListener("click", async () => {
  try {
    testConnBtn.disabled = true;
    setConnectionStatus(t("正在测试连接…"));
    await prepareConnection();
    const message = await invoke<string>("test_connection", {
      request: connectionPayload(),
    });
    setConnectionStatus(message, "ok");
  } catch (error) {
    setConnectionStatus(clarifyTransferError(describeError(error), commandFailureOf(error)), "error");
  } finally {
    if (!isBusy()) testConnBtn.disabled = false;
  }
});


document.querySelector("#pickKeyBtn")!.addEventListener("click", async () => {
  const selected = await open({ multiple: false });
  if (typeof selected === "string") {
    keyPathInput.value = selected;
    // 直接赋值不会触发 input 事件，手动派发一次，让连接摘要和本次会话记住的凭据跟着更新。
    keyPathInput.dispatchEvent(new Event("input"));
  }
});


document.querySelector("#pickFileBtn")!.addEventListener("click", () => void pickLocalPaths());

pickFolderBtn.addEventListener("click", () => void pickLocalFolders());

changeFileBtn.addEventListener("click", () => void pickLocalPaths());
document.querySelector("#editLocalPathBtn")!.addEventListener("click", () => {
  updateDropZoneState(true);
  localPathInput.focus();
  localPathInput.select();
});


forceOverwriteInput.addEventListener("change", () => {
  updateSaveCommandButton();
  if (state.probe.last) updateTransferStatePanel();
});


document.querySelectorAll<HTMLInputElement>('input[name="languageMode"]').forEach((radio) => {
  radio.addEventListener("change", () => {
    if (!radio.checked) return;
    // 切换语言会重新加载页面；传输虽在后端继续，但进行中视图会丢失本次的续传起点等信息，
    // 批量还会丢掉尚未开始的文件。提示在忙碌结束时由 syncBusyLock 清除。
    if (isBusy()) {
      initLanguagePreference();
      languageHint.textContent = t("传输进行中，完成后再切换语言");
      return;
    }
    setLanguagePreference(radio.value as LanguagePreference);
  });
});


document.querySelectorAll<HTMLInputElement>('input[name="themeMode"]').forEach((radio) => {
  radio.addEventListener("change", () => {
    if (!radio.checked) return;
    applyThemePreference(radio.value as ThemePreference);
  });
});


document.querySelectorAll<HTMLInputElement>('input[name="parallelConnections"]').forEach((radio) => {
  radio.addEventListener("change", () => {
    if (radio.checked) applyParallelConnections(Number(radio.value));
  });
});


localPathInput.addEventListener("input", () => {
  invalidateSelectionRequest();
  updateDropZoneState(document.activeElement === localPathInput);
  updateResolvedPathHint();
  invalidateProbeOnEdit();
});


// 是否该预检（忙碌、表单没变等）由 runBackgroundProbe 自己判断。
localPathInput.addEventListener("blur", () => void runBackgroundProbe());


bookmarkBtn.addEventListener("click", () => void toggleBookmark());

saveCommandBtn.addEventListener("click", () => void toggleSavedCommand());

commandMenuBtn.addEventListener("click", () => {
  if (commandMenu.isOpen) commandMenu.close();
  else openCommandMenu();
});

postCommandInput.addEventListener("input", () => {
  localStorage.setItem(commandStorageKey(), postCommandInput.value);
  updateSaveCommandButton();
});

void listen<TaskEventIdentity & { line: string }>("command-output", (event) => {
  if (!commandEvents.accept(event.payload, "command")) return;
  if (state.commandRunning) appendConsoleLine(event.payload.line);
});

pathMenuBtn.addEventListener("click", () => {
  if (pathMenu.isOpen) pathMenu.close();
  else openPathMenu();
});


remotePathInput.addEventListener("input", () => {
  invalidateSelectionRequest();
  updateResolvedPathHint();
  invalidateProbeOnEdit();
});


remotePathInput.addEventListener("blur", () => void runBackgroundProbe());


transferBtn.addEventListener("click", async () => {
  if (isBusy()) return;
  state.run.activityStartedAt = Date.now();
  state.run.warnings.clear();
  occupy({ type: "lock", name: "starting" });
  syncBusyLock();
  // 从这一刻到进入进行中视图之间要确认主机指纹、做一次完整的预检连接，弱网下可达数秒：
  // 立刻换掉按钮文案并在页脚说明进行到哪一步，否则看起来像点了没反应。
  transferBtn.textContent = t("准备中…");
  showStartPhase(t("正在连接服务器…"));
  try {
    // 先判断是否多文件：上传和下载都可能是队列，不能先按方向分流。
    if (isQueueSelection()) {
      await startQueueFlow();
    } else if (isDownloadMode()) {
      await startDownloadFlow();
    } else {
      await startUploadFlow();
    }
  } catch (error) {
    if (error instanceof SelectionConflictError) {
      revealSelectionConflicts();
      return;
    }
    setTransferring(false);
    // 后端拒绝启动时已经切到了进行中视图，退回编辑视图让用户看到错误并修改。
    if (state.ui.view === "run") showTransferView("compose");
    // 开始传输是需要解释错误的入口：有错误码时按错误码，没有时（尚未迁移的命令）退回按文案识别。
    setStatus(clarifyTransferError(describeError(error), commandFailureOf(error)), "error");
  } finally {
    occupy({ type: "unlock", name: "starting" });
    // 所有出口（成功进入传输、确认框里取消、出错）都走这里：撤掉阶段提示、还原按钮文案，
    // 并按最终状态决定锁不锁——已进入传输态时保持锁定，否则把表单和按钮还回去。
    clearStartPhase();
    updateTransferButtonLabel();
    syncBusyLock();
  }
});



resultBackBtn.addEventListener("click", async () => {
  // 成功后「再传一个」：保留服务器和目标目录，只清掉上一个文件，方便连续传多个文件。
  if (resultCard.dataset.transferOk === "1") {
    if (isDownloadMode()) remotePathInput.value = remotePathInput.value.replace(/[^/]*$/, "");
    else localPathInput.value = "";
    updateDropZoneState();
    updateResolvedPathHint();
    clearProbeResult();
  } else {
    // 在没传完的结果页上选择「返回修改」而不是「重试 / 继续传输」：用户不打算接着传这个批量了，
    // 下次启动不再提示。剩余文件仍留在选择里，再点开始会重新保存。
    await clearSavedBatch();
  }
  statusText.textContent = "";
  showTransferView("compose");
});


editServerBtn.addEventListener("click", () => showPage("servers"));

viewLogBtn.addEventListener("click", () => showPage("logs"));


document.querySelectorAll<HTMLInputElement>('input[name="logFilter"]').forEach((radio) => {
  radio.addEventListener("change", () => {
    if (radio.checked) activityLog.setFilter(radio.value as LogFilter);
  });
});


copyLogBtn.addEventListener("click", async () => {
  const label = copyLogBtn.lastChild;
  let feedback = t("已复制");
  try {
    await copyText(activityLog.toText([
      hostInput.value, usernameInput.value, localPathInput.value, remotePathInput.value,
      passwordInput.value, keyPassphraseInput.value, keyPathInput.value, postCommandInput.value,
      ...state.saved.profiles.flatMap((p) => [p.host, p.username, p.name, p.key_path ?? ""]),
      ...state.saved.history.flatMap((e) => [e.host, e.username, e.local_path, e.remote_path]),
    ]));
  } catch (error) {
    // 剪贴板写入可能被系统拒绝；日志页没有状态栏，就在按钮上如实说明没复制成功。
    console.warn("copy log failed", error);
    feedback = t("复制失败");
  }
  if (label) label.textContent = feedback;
  window.setTimeout(() => {
    if (label) label.textContent = t("复制");
  }, COPY_FEEDBACK_MS);
});


const clearLogBtn = document.querySelector<HTMLButtonElement>("#clearLogBtn")!;

clearLogBtn.addEventListener("click", () => {
  activityLog.clear();
  void invoke("clear_activity_log").catch(() => {});
});


activityLog.bindControls({
  // 没有可复制 / 可清空的内容时把按钮置灰，免得点了像是没反应。
  onCountsChange: (total, shown) => {
    copyLogBtn.disabled = shown === 0;
    clearLogBtn.disabled = total === 0;
  },
  // 走单选框自己的 click：选中状态和筛选结果由同一个 change 事件更新，不会对不上。
  onShowAll: () => document.querySelector<HTMLInputElement>('input[name="logFilter"][value="all"]')!.click(),
});


// 先监听再补拉：补拉期间到达的实时日志由 ActivityLogView 按 id 去重。
void listen<ActivityEntry>("activity-log", (event) => activityLog.append(event.payload));

void invoke<ActivityEntry[]>("list_activity_log")
  .then((entries) => activityLog.load(entries))
  .catch(() => {
    // 浏览器预览模式下没有后端，日志页保持空状态。
  });

newServerBtn.addEventListener("click", startNewServer);

miniTransfer.addEventListener("click", () => showPage("transfer"));


document.querySelectorAll<HTMLButtonElement>(".nav-item").forEach((item) => {
  item.addEventListener("click", () => showPage(item.dataset.page as PageId));
});


/** ⌘1–5 切页、⌘↩ 开始、⌘O 选文件：常用操作不必离开键盘。 */
document.addEventListener("keydown", (event) => {
  if (!event.metaKey || event.altKey || event.ctrlKey) return;
  if (confirmOverlay.classList.contains("is-visible") || remoteBrowseOverlay.classList.contains("is-visible")) return;
  const pageIndex = Number(event.key) - 1;
  if (Number.isInteger(pageIndex) && pageIndex >= 0 && pageIndex < PAGE_ORDER.length) {
    event.preventDefault();
    showPage(PAGE_ORDER[pageIndex]);
    return;
  }
  // 成功结果页上开始按钮只是被隐藏：不排除的话 ⌘↩ 会把刚完成的传输再跑一遍，连带重复执行传完后命令。
  const startVisible = !transferBtn.classList.contains("hidden");
  if (event.key === "Enter" && state.ui.page === "transfer" && state.ui.view !== "run" && startVisible) {
    event.preventDefault();
    transferBtn.click();
    return;
  }
  if (event.key.toLowerCase() === "o" && state.ui.page === "transfer" && state.ui.view === "compose" && !isBusy()) {
    event.preventDefault();
    document.querySelector<HTMLButtonElement>("#pickFileBtn")!.click();
  }
});


cancelBtn.addEventListener("click", requestCancel);


clearCheckpointBtn.addEventListener("click", () => {
  // 状态面板展示的就是「与当前表单对应」的那份断点，清除的也是它，而不是该方向上别的任务。
  const checkpoint = getActiveCheckpoint();
  if (checkpoint) void clearCheckpointFor(state.transferDirection, checkpoint);
});


void listen("transfer-close-requested", () => void handleCloseRequest());

void listen<UploadProgressEvent>("upload-progress", (event) => {
  const payload = event.payload;
  transferEventRouter.dispatch(payload, "upload", () => handleProgressUpdate(
    payload.uploaded_bytes,
    payload.total_bytes,
    payload.status,
    payload.message,
    payload.retry_count,
    "upload",
    payload.verify_summary,
    payload.done_ranges,
    payload.failure,
    payload.verified_sha256,
  ));
});


void listen<DownloadProgressEvent>("download-progress", (event) => {
  const payload = event.payload;
  transferEventRouter.dispatch(payload, "download", () => handleProgressUpdate(
    payload.downloaded_bytes,
    payload.total_bytes,
    payload.status,
    payload.message,
    payload.retry_count,
    "download",
    payload.verify_summary,
    payload.done_ranges,
    payload.failure,
    payload.verified_sha256,
  ));
});


void listen<UploadRetryEvent>("upload-retry", (event) => {
  transferEventRouter.dispatch(event.payload, "upload", () => handleRetryEvent(event.payload));
});

void listen<DownloadRetryEvent>("download-retry", (event) => {
  transferEventRouter.dispatch(event.payload, "download", () => handleRetryEvent(event.payload));
});


setupDragDrop();

initThemePreference();

initLanguagePreference();

initParallelConnections();

showTransferView("compose");

updateConnectionSummary();

updateModeHint();

updateTransferDirectionUI();

void loadHosts().catch((error) => setConnectionStatus(describeError(error), "error"));

void loadHistory();

void startupSequence();

void getVersion()
  .then((version) => {
    appVersion.textContent = `v${version}`;
  })
  .catch(() => {
    // 浏览器预览模式下拿不到版本号，留空即可。
  });

updateAuthFields();

updateDropZoneState();

updateResolvedPathHint();

updateAuthHintVisibility();

updateRemoteBrowseModeUi();


// 草稿仅留在内存，密码不写入浏览器存储。
rememberServerDraft();
for (const event of ["input", "change"]) {
  document.querySelector("#serverEditor")!.addEventListener(event, updateDraftIndicator);
}

document.querySelector("#serverEditor")!.addEventListener("submit", (event) => event.preventDefault());

setupSelectionReview(removeSelectedPath);
document.querySelector("#serverSearch")!.addEventListener("input", renderServerList);


// 紧凑窗口允许把列表收起，把空间留给完整表单；不改变选中服务器或编辑草稿。
const serverListToggle = document.querySelector<HTMLButtonElement>("#toggleServerListBtn")!;
serverListToggle.addEventListener("click", () => {
  const collapsed = document.querySelector(".servers-layout")!.classList.toggle("list-collapsed");
  serverListToggle.setAttribute("aria-expanded", String(!collapsed));
});
document.querySelector("#historySearch")!.addEventListener("input", renderHistory);
document.querySelector("#historyFilter")!.addEventListener("change", renderHistory);
document.querySelector<HTMLInputElement>("#logCurrentRun")!.addEventListener("change", (event) => {
  activityLog.setSince((event.target as HTMLInputElement).checked ? state.run.activityStartedAt || Date.now() : 0);
});

document.querySelector("#retryCommandBtn")!.addEventListener("click", () => void retryPostCommand());
