import { retryPostCommand } from "./app/result";
import { commandFailureOf } from "./app/ipcErrors";
import { transferEventRouter, taskEvents, commandEvents, type TaskEventIdentity } from "./app/taskEvents";
import { invalidateSelectionRequest } from "./app/selectionRequest";
import { setupSelectionReview } from "./app/selectionReview";
import { configureServerDraftSave, rememberServerDraft, resolveServerDraft, serverDraftProfileId, updateDraftIndicator } from "./app/serverDraft";
import "./theme.css";
import "./style.css";
import { language, setLanguagePreference, t, type LanguagePreference } from "./i18n";
import { copyText, type ActivityEntry, type LogFilter } from "./ui/activityLog";
import { getVersion } from "@tauri-apps/api/app";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { open } from "@tauri-apps/plugin-dialog";
import { clarifyTransferError } from "./app/backendText";
import { appendConsoleLine, commandStorageKey, openCommandMenu, toggleSavedCommand, updateSaveCommandButton } from "./app/command";
import { connectionPayload, forgetJumpSecrets, prepareConnection, rememberForSession, setConnectionStatus, updateAuthFields, updateAuthHintVisibility, updateConnectionSummary } from "./app/connection";
import { COPY_FEEDBACK_MS, DEFAULT_SSH_PORT, PAGE_ORDER } from "./app/constants";
import { closeConfirm, showConfirm } from "./app/dialogs";
import { activityLog, appVersion, useServerBtn, authTypeSelect, blockMap, bookmarkBtn, browseRemoteBtn, cancelBtn, changeFileBtn, clearCheckpointBtn, commandMenu, commandMenuBtn, confirmCancel, confirmOk, confirmOverlay, copyLogBtn, copyReceiptBtn, deleteProfileBtn, editServerBtn, forceOverwriteInput, hostInput, hostSelect, jumpProfileSelect, keyPassphraseInput, keyPathInput, languageHint, localPathInput, miniTransfer, newServerBtn, passwordInput, pathMenu, pathMenuBtn, pickFolderBtn, portInput, postCommandInput, profileNameInput, profileSelect, rememberSecretsInput, remoteBrowseCancelNewDirBtn, remoteBrowseCloseBtn, remoteBrowseCreateDirBtn, remoteBrowseCopyPathBtn, remoteBrowseGoBtn, remoteBrowseRefreshBtn, remoteBrowseNewDirBtn, remoteBrowseNewDirName, remoteBrowseOverlay, remoteBrowsePath, remoteBrowseSelectDirBtn, remoteBrowseUpBtn, remotePathInput, resultBackBtn, resultCard, saveCommandBtn, saveProfileBtn, saveReceiptBtn, statusText, testConnBtn, transferBtn, usernameInput, viewLogBtn } from "./app/dom";
import { describeError, fileNameOf, floorPercent, formatBytes } from "./app/format";
import { clearCheckpointFor, renderHistory, loadHistory, refreshCheckpointFromDisk, restoreActiveCheckpoint, resumePendingTransfer } from "./app/history";
import { showPage } from "./app/nav";
import { isQueueSelection, removeSelectedPath, openPathMenu, pickLocalFolders, pickLocalPaths, setupDragDrop, toggleBookmark, updateDropZoneState, updateResolvedPathHint } from "./app/paths";
import { clearLastProbe, clearProbeResult, invalidateProbeOnEdit, runBackgroundProbe, updateTransferStatePanel } from "./app/probe";
import { setBadge, setProgressState, setStatus, showTransferStatus, syncMapLegend } from "./app/progress";
import { offerSavedBatchOnLaunch, startQueueFlow } from "./app/queue";
import { clearSavedBatch } from "./app/savedBatch";
import { applyRemoteBrowseSelection, applyRemoteDownloadPicks, closeRemoteBrowseOverlay, createRemoteBrowseDir, hideRemoteBrowseNewDirForm, loadRemoteBrowseDir, openRemoteBrowseDialog, remoteBrowsePicked, setRemoteBrowseStatus, showRemoteBrowseNewDirForm, updateRemoteBrowseModeUi } from "./app/remoteBrowse";
import { applyHostSelection, applyProfile, defaultProfileName, restoreLastServer, renderServerList, loadHosts, loadProfiles, setJumpSelection, startNewServer } from "./app/servers";
import { applyParallelConnections, applyThemePreference, initLanguagePreference, initParallelConnections, initThemePreference } from "./app/settings";
import { copyReceipt, saveReceipt } from "./app/receipt";
import { isBusy, state, transitionTask } from "./app/state";
import { clearStartPhase, getActiveCheckpoint, getTransferredBytes, handleProgressUpdate, handleRetryEvent, isDownloadMode, setTransferring, showStartPhase, showTransferView, startDownloadFlow, startUploadFlow, syncBusyLock, updateModeHint, updateTransferButtonLabel, updateTransferDirectionUI } from "./app/transfer";
import { ConnectionProfile, DownloadCheckpoint, DownloadProgressEvent, DownloadRetryEvent, PageId, ThemePreference, TransferDirection, UploadCheckpoint, UploadProgressEvent, UploadRetryEvent } from "./app/types";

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
    setJumpSelection(null);
    updateConnectionSummary();
    return;
  }
  const profile = state.savedProfiles.find((p) => p.id === id);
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

  state.serverSaving = true;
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
    state.serverSaving = false;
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

  try {
    await invoke("delete_connection_profile", { id });
    profileSelect.value = "";
    profileNameInput.value = "";
    await loadProfiles();
    rememberServerDraft();
    setConnectionStatus(t("连接配置已删除"), "ok");
  } catch (error) {
    setConnectionStatus(describeError(error), "error");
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
    rememberForSession();
    updateConnectionSummary();
    updateAuthHintVisibility();
  });
});


document.querySelectorAll('input[name="transferDirection"]').forEach((input) => {
  input.addEventListener("change", () => {
    const selected = document.querySelector<HTMLInputElement>(
      'input[name="transferDirection"]:checked',
    );
    state.transferDirection = (selected?.value as TransferDirection) ?? "upload";
    updateTransferDirectionUI();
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
    !state.confirmClosing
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
  if (state.remoteBrowseCurrent) void loadRemoteBrowseDir(state.remoteBrowseCurrent.path);
});

remoteBrowseCopyPathBtn.addEventListener("click", async () => {
  const path = state.remoteBrowseCurrent?.path;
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
  if (state.remoteBrowseCurrent?.parent) {
    void loadRemoteBrowseDir(state.remoteBrowseCurrent.parent);
  }
});


remoteBrowseSelectDirBtn.addEventListener("click", () => {
  if (isDownloadMode()) {
    // 保持列表中的显示顺序，下载顺序与用户看到的一致。
    const picked = (state.remoteBrowseCurrent?.entries ?? [])
      .map((entry) => entry.path)
      .filter((path) => remoteBrowsePicked.has(path));
    void applyRemoteDownloadPicks(picked);
    return;
  }
  const path = state.remoteBrowseCurrent?.path ?? remoteBrowsePath.value.trim();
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


forceOverwriteInput.addEventListener("change", () => {
  updateSaveCommandButton();
  if (state.lastProbe) updateTransferStatePanel();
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
  updateDropZoneState();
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
  state.activityStartedAt = Date.now();
  state.runWarnings.clear();
  state.startInFlight = true;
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
    setTransferring(false);
    // 后端拒绝启动时已经切到了进行中视图，退回编辑视图让用户看到错误并修改。
    if (state.currentView === "run") showTransferView("compose");
    const failure = commandFailureOf(error);
    setStatus(failure ? clarifyTransferError(describeError(error), failure) : describeError(error), "error");
  } finally {
    state.startInFlight = false;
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
      ...state.savedProfiles.flatMap((p) => [p.host, p.username, p.name, p.key_path ?? ""]),
      ...state.historyEntries.flatMap((e) => [e.host, e.username, e.local_path, e.remote_path]),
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
  if (event.key === "Enter" && state.currentPage === "transfer" && state.currentView !== "run" && startVisible) {
    event.preventDefault();
    transferBtn.click();
    return;
  }
  if (event.key.toLowerCase() === "o" && state.currentPage === "transfer" && state.currentView === "compose" && !isBusy()) {
    event.preventDefault();
    document.querySelector<HTMLButtonElement>("#pickFileBtn")!.click();
  }
});


cancelBtn.addEventListener("click", () => {
  if (state.commandRunning) {
    cancelBtn.disabled = true;
    cancelBtn.textContent = t("停止中…");
    transitionTask({ type: "cancel", requested: true });
    void invoke("cancel_remote_command").catch((error) => {
      if (!state.commandRunning) return;
      transitionTask({ type: "cancel", requested: false });
      cancelBtn.disabled = false;
      cancelBtn.textContent = t("停止命令");
      setStatus(describeError(error), "error");
      console.warn("command_cancel_failed", { error });
    });
    return;
  }
  if (state.cancelInFlight) return;
  if (!state.isTransferring && !state.activeQueue) return;

  cancelBtn.disabled = true;
  cancelBtn.textContent = t("取消中…");
  setBadge(t("取消中"), "retrying");
  // 批量：无论当前文件能否被取消，都不再开始后面的文件。也覆盖「取消发出时当前文件刚好传完」的情况。
  if (state.activeQueue) state.queueCancelRequested = true;
  // 批量的文件间隙（上一个已结束、下一个还在预检）没有后端任务可取消，置好标记即可，
  // 队列会在启动下一个文件前停下。
  if (!state.isTransferring) return;

  transitionTask({ type: "cancel", requested: true });
  setStatus(t("正在取消…"));

  const cmd = state.runDirection === "download" ? "cancel_download" : "cancel_upload";
  void invoke(cmd).catch((error) => {
    transitionTask({ type: "cancel", requested: false });
    // 取消被后端拒绝，最常见的原因是当前文件刚好传完、已经没有任务可取消。批量的取消意图不能
    // 因此撤销：拒绝若先于「完成」事件到达，清掉标记会让批量接着传下一个文件，与用户的操作相反。
    // 标记留给队列在启动下一个文件前兑现；当前文件若确实还在传，把按钮还给用户重试。
    if (state.isTransferring) {
      cancelBtn.disabled = false;
      cancelBtn.textContent = t("取消传输");
    }
    console.warn("transfer_cancel_rejected", { command: cmd, batch: state.activeQueue !== null, error });
    // 批量已确定会停下时，「当前没有进行中的上传」对用户只是噪音，不必显示成错误。
    if (!state.activeQueue) setStatus(describeError(error), "error");
  });
});


clearCheckpointBtn.addEventListener("click", () => {
  // 状态面板展示的就是「与当前表单对应」的那份断点，清除的也是它，而不是该方向上别的任务。
  const checkpoint = getActiveCheckpoint();
  if (checkpoint) void clearCheckpointFor(state.transferDirection, checkpoint);
});


// 连点关闭只共享一次确认；后端空闲不代表前端队列/预检已经结束。
let closeRequested = false;
void listen("transfer-close-requested", async () => {
  if (closeRequested) return;
  closeRequested = true;
  try {
    if (isBusy()) {
      const body = state.commandRunning
        ? t("关闭将断开命令连接，但远端命令可能仍在运行。请核对服务器上的结果，不要直接重复执行。")
        : t("关闭将停止当前任务。已保存的断点可在下次继续；批量恢复以界面显示的恢复状态为准。");
      if (!(await showConfirm(t("任务进行中"), body, {
        ok: t("停止并关闭"), cancel: t("不关闭"), tone: "danger",
      }))) return;
    }
    if (!(await resolveServerDraft())) return;
    state.appClosing = true;
    // 这个标记属于批量队列，由队列在收尾时复位。没有队列时不能置：关闭失败（等待任务停止超时）后
    // 没有任何地方会清掉它，之后每次点「开始」都会被 startOne* 当成「批量已取消」而静默拒绝。
    if (state.activeQueue) state.queueCancelRequested = true;
    syncBusyLock();
    await invoke("prepare_app_close");
    await getCurrentWindow().close();
  } catch (error) {
    state.appClosing = false;
    syncBusyLock();
    console.warn("close after confirm failed", error);
    showTransferStatus(describeError(error), "error");
  } finally {
    closeRequested = false;
  }
});

/**
 * 启动顺序有依赖：恢复断点时要按 host/user 匹配已保存的服务器，所以先加载服务器列表；
 * 是否提示继续传输，又要等确认后端当前没有正在进行的任务之后才能决定。
 */
async function startupSequence() {
  const settle = (task: Promise<unknown>) => task.catch(() => {});
  await settle(loadProfiles());
  await settle(restoreActiveCheckpoint());
  await settle(restoreLastServer());
  await settle(syncTransferStateOnStartup());
  await offerResumeOnLaunch();
}


/**
 * 启动时发现未完成的传输就主动询问是否继续：应用崩溃或电脑重启后，
 * 用户往往不记得还有传了一半的文件，等他去历史页翻就晚了。
 */
async function offerResumeOnLaunch() {
  if (isBusy()) return;
  // 批量优先：它包含了那个传到一半的文件，问过批量就不必再为单个文件问一遍。
  try {
    if (await offerSavedBatchOnLaunch()) return;
  } catch (error) {
    console.error("batch_restore_failed", { error });
    setStatus(t("批量恢复记录无法读取，原记录已保留") + ": " + describeError(error), "error");
    return;
  }
  const pending: [TransferDirection, UploadCheckpoint | DownloadCheckpoint][] = [
    ...state.pendingUploads.map((cp): [TransferDirection, UploadCheckpoint] => ["upload", cp]),
    ...state.pendingDownloads.map((cp): [TransferDirection, DownloadCheckpoint] => ["download", cp]),
  ];
  if (pending.length === 0) return;

  const [direction, cp] = pending[0];
  const transferred = getTransferredBytes(cp);
  const name = fileNameOf(direction === "download" ? cp.remote_path : cp.local_path);
  const percent = floorPercent(transferred, cp.file_size);
  // 只问最近的一个；其余的留在历史页，不在启动时连着弹好几次。
  const more = pending.length > 1
    ? t("\n\n另有 {count} 个未完成的传输，可在「历史」页查看。", { count: pending.length - 1 })
    : "";
  const resume = await showConfirm(
    t("有未完成的传输"),
    t("「{name}」已{verb} {percent}%（{done} / {total}）。\n要现在继续吗？", {
      name,
      verb: direction === "download" ? t("下载") : t("上传"),
      percent,
      done: formatBytes(transferred),
      total: formatBytes(cp.file_size),
    }) + more,
    { ok: t("继续传输"), cancel: t("稍后") },
  );
  if (!resume) return;
  await resumePendingTransfer(direction, cp);
  transferBtn.click();
}


async function syncTransferStateOnStartup() {
  try {
    const running = await invoke<{ upload_running: boolean; download_running: boolean; upload_task_id: string | null; download_task_id: string | null }>(
      "get_transfer_running",
    );
    if (running.upload_running || running.download_running) {
      state.transferDirection = running.download_running ? "download" : "upload";
      const taskId = running.download_running ? running.download_task_id : running.upload_task_id;
      if (!taskId) throw new Error("Running transfer has no task identity");
      taskEvents.activate(taskId, state.transferDirection);
      const radio = document.querySelector<HTMLInputElement>(
        `input[name="transferDirection"][value="${state.transferDirection}"]`,
      );
      if (radio) radio.checked = true;
      updateTransferDirectionUI();
      setTransferring(true);
      // 重新接上已在进行的传输：真实起点未知，不能把此刻的进度画成「之前已续传」。
      blockMap.reset(0, 0);
      syncMapLegend();
      setProgressState("uploading");
      setBadge(running.download_running ? t("下载中") : t("上传中"), "uploading");
      setStatus(t("检测到进行中的传输任务…"));
    }
  } catch {
    // 忽略启动同步失败
  } finally {
    transferEventRouter.finishRestore();
  }
}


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

void loadHosts();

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
  activityLog.setSince((event.target as HTMLInputElement).checked ? state.activityStartedAt || Date.now() : 0);
});

document.querySelector("#retryCommandBtn")!.addEventListener("click", () => void retryPostCommand());
