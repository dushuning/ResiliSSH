// 表单与结果页共用的派生状态。此层不发起传输，也不依赖队列或连接流程。
import { invalidateSelectionRequest } from "./selectionRequest";
import { t } from "../i18n";
import { icons } from "../ui/icons";
import { TRANSFER_LOCK_SELECTORS } from "./constants";
import { browseRemoteBtn, deleteProfileBtn, hostInput, onboarding, serverPicker, bookmarkBtn, cancelBtn, composeView, forceOverwriteInput, languageHint, localPathInput, postCommandInput, profileSelect, remotePathInput, resultBackBtn, resultCard, resultView, runView, saveCommandBtn, statusText, testConnBtn, transferBtn, viewLogBtn } from "./dom";
import { remoteDirOf } from "./format";
import { isBusy, state } from "./state";
import { ConnectionProfile, TransferView } from "./types";

/** 未保存的恢复任务也可能已填入主机，保留其编辑入口。 */
export function syncServerActions() {
  const missingHost = !hostInput.value.trim();
  const firstRun = !state.saved.profiles.length && missingHost;
  onboarding.classList.toggle("hidden", !firstRun);
  serverPicker.classList.toggle("hidden", firstRun);
  transferBtn.disabled = isBusy() || (missingHost && state.ui.view === "compose");
  browseRemoteBtn.disabled = isBusy() || missingHost;
  deleteProfileBtn.disabled = isBusy() || !profileSelect.value;
}

export function isDownloadMode(): boolean {
  return state.transferDirection === "download";
}

export function isReliableMode(): boolean {
  const selected = document.querySelector<HTMLInputElement>(
    'input[name="transferMode"]:checked',
  );
  return selected?.value !== "fast";
}

function setTransferFormLocked(locked: boolean) {
  // 必须用 querySelectorAll：单选组有多个同名 input，只锁第一个会让用户在传输中
  // 切换上传/下载方向，之后「取消」会发给错误方向的任务。
  for (const selector of TRANSFER_LOCK_SELECTORS) {
    document
      .querySelectorAll<HTMLInputElement | HTMLSelectElement | HTMLButtonElement>(selector)
      .forEach((el) => {
        el.disabled = locked;
      });
  }
  localPathInput.readOnly = locked;
  remotePathInput.readOnly = locked;
}

/**
 * 按 isBusy() 统一锁定或解锁「开始」「测试连接」和整张表单。所有会改变忙碌状态的地方
 * （传输起止、队列起止、传完后命令起止、开始流程起止）改完状态后都调用它，
 * 而不是各自去开关控件：批量的文件间隙里 isTransferring 会短暂为 false，
 * 各管各的就会在那一瞬间把表单放开，下一个文件读到的可能已是被改过的服务器。
 */
export function syncBusyLock() {
  const busy = isBusy();
  document.querySelectorAll<HTMLButtonElement>(".selection-remove").forEach((button) => { button.disabled = busy; });
  testConnBtn.disabled = busy;
  setTransferFormLocked(busy);
  syncServerActions();
  // 方向同时受忙碌状态和视图限制。
  syncDirectionLock();
  if (busy) { invalidateSelectionRequest(); return; }
  state.run.connection = null;
  // 解锁是「一律启用」，而这两个星标还取决于是否选了已保存的服务器、是否填了内容。
  updateBookmarkButton();
  updateSaveCommandButton();
  // 「完成后再切换语言」的提示只在忙碌时成立。
  languageHint.textContent = "";
}

/** 只清掉自己写的阶段提示：期间如果已被错误信息等替换，就保留那条信息。 */
export function clearStartPhase() {
  if (state.run.startPhaseText && statusText.textContent === state.run.startPhaseText) {
    statusText.textContent = "";
  }
  state.run.startPhaseText = "";
}

/** 传输页三种视图互斥：编辑 → 进行中 → 结果；页脚按钮随视图切换，主操作位置保持不变。 */
export function showTransferView(view: TransferView) {
  state.ui.view = view;
  // 进入进行中视图后由视图自己说明状态，页脚的阶段提示不再需要。
  if (view === "run") clearStartPhase();
  composeView.classList.toggle("hidden", view !== "compose");
  runView.classList.toggle("hidden", view !== "run");
  resultView.classList.toggle("hidden", view !== "result");
  transferBtn.classList.toggle("hidden", view === "run");
  cancelBtn.classList.toggle("hidden", view !== "run");
  resultBackBtn.classList.toggle("hidden", view !== "result");
  // 传输中和出结果后，用户最想知道「刚才到底发生了什么」，此时才露出日志入口。
  viewLogBtn.classList.toggle("hidden", view === "compose");
  syncDirectionLock();
  syncServerActions();
  updateTransferButtonLabel();
}

/** 方向只能在编辑视图里改：进行中/结果视图展示的是某个方向的具体任务，切换会让界面与任务对不上。 */
function syncDirectionLock() {
  document
    .querySelectorAll<HTMLInputElement>('input[name="transferDirection"]')
    .forEach((el) => {
      el.disabled = isBusy() || state.ui.view !== "compose";
    });
}

export function updateTransferButtonLabel() {
  const verb = isDownloadMode() ? t("下载") : t("上传");
  // 成功后唯一的下一步是「再传一个」，把它升级为主按钮；其他情况它只是次要的「返回修改」。
  // 「传完但命令失败」也算传输成功：下一步同样是「再传一个」，重试传输没有意义。
  const successResult = state.ui.view === "result" && resultCard.dataset.transferOk === "1";
  resultBackBtn.classList.toggle("btn-primary", successResult);
  resultBackBtn.classList.toggle("btn-large", successResult);
  resultBackBtn.classList.toggle("btn-secondary", !successResult);
  if (successResult) {
    transferBtn.classList.add("hidden");
    resultBackBtn.textContent = t("再{verb}一个", { verb });
    return;
  }
  resultBackBtn.textContent = t("返回修改");
  if (state.ui.view === "result") {
    const queued = state.selection[state.transferDirection].paths.length;
    const retryLabel = isQueueSelection() ? t("重试 {length} 个文件", { length: queued }) : t("重试");
    transferBtn.innerHTML = resultCard.classList.contains("paused") ? t("继续传输") : retryLabel;
  } else {
    // 用整句翻译而不是拼接动词：后端提示里会引用按钮原文（如 click "Start upload"），两边必须一致。
    transferBtn.innerHTML = `${isDownloadMode() ? t("开始下载") : t("开始上传")} <kbd>⌘↩</kbd>`;
  }
}

/** 折叠选项仍展示已启用命令，避免沿用旧命令时发生隐性执行。 */
export function updateTransferOptionsSummary() {
  const summary = document.querySelector<HTMLElement>("#transferOptionsSummary")!;
  const reliable = document.querySelector<HTMLInputElement>('input[name="transferMode"][value="reliable"]')!.checked;
  const parts = [reliable ? t("弱网可靠") : t("快速")];
  if (forceOverwriteInput.checked) parts.push(t("忽略断点，重新传输"));
  const command = state.transferDirection === "upload" ? postCommandInput.value.trim() : "";
  if (command) parts.push(t("随后执行：{command}", { command }));
  summary.textContent = parts.join(" · ");
  summary.title = summary.textContent;
  summary.classList.toggle("has-side-effects", forceOverwriteInput.checked || Boolean(command));
}

export function updateSaveCommandButton() {
  updateTransferOptionsSummary();
  const profile = currentProfile();
  const command = postCommandInput.value.trim();
  const saved = Boolean(profile && command && profile.post_commands.includes(command));
  saveCommandBtn.disabled = !profile || !command || isBusy();
  saveCommandBtn.classList.toggle("is-active", saved);
  saveCommandBtn.innerHTML = saved ? icons.starFilled : icons.star;
  saveCommandBtn.title = !profile
    ? t("保存服务器后才能保存常用命令")
    : saved
      ? t("从常用命令中移除")
      : t("保存为常用命令");
}

export function updateBookmarkButton() {
  const profile = currentProfile();
  const dir = remoteDirOf(remotePathInput.value);
  const bookmarked = Boolean(profile && dir && profile.bookmarks.includes(dir));
  bookmarkBtn.disabled = !profile || !dir || isBusy();
  bookmarkBtn.classList.toggle("is-active", bookmarked);
  bookmarkBtn.innerHTML = bookmarked ? icons.starFilled : icons.star;
  bookmarkBtn.title = !profile
    ? t("保存服务器后才能收藏目录")
    : !dir
      ? t("填写远端目录后可收藏")
      : bookmarked
        ? t("取消收藏 {dir}", { dir })
        : t("收藏 {dir}", { dir });
}

export function isQueueSelection(): boolean {
  // 文件夹里只有一个文件时也要走队列：它需要放进目标端的子目录。
  const { paths, relDirs } = state.selection[state.transferDirection];
  return paths.length > 1 || relDirs.size > 0;
}

export function currentProfile(): ConnectionProfile | undefined {
  return state.saved.profiles.find((p) => p.id === profileSelect.value);
}
