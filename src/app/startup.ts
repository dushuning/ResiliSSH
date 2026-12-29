// 应用启动时的恢复流程：加载服务器、恢复断点和上次使用的服务器、重新接上仍在后端运行的传输，
// 最后询问是否继续未完成的任务。
import { invoke } from "@tauri-apps/api/core";
import { t } from "../i18n";
import { showConfirm } from "./dialogs";
import { blockMap, transferBtn } from "./dom";
import { describeError, fileNameOf, floorPercent, formatBytes } from "./format";
import { restoreActiveCheckpoint, resumePendingTransfer } from "./history";
import { setBadge, setProgressState, setStatus, syncMapLegend } from "./progress";
import { offerSavedBatchOnLaunch } from "./queue";
import { loadProfiles, restoreLastServer } from "./servers";
import { isBusy, state } from "./state";
import { taskEvents, transferEventRouter } from "./taskEvents";
import { getTransferredBytes, setTransferring, updateTransferDirectionUI } from "./transfer";
import { DownloadCheckpoint, TransferDirection, UploadCheckpoint } from "./types";


/**
 * 启动顺序有依赖：恢复断点时要按 host/user 匹配已保存的服务器，所以先加载服务器列表；
 * 是否提示继续传输，又要等确认后端当前没有正在进行的任务之后才能决定。
 */
export async function startupSequence() {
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
    ...state.saved.pendingUploads.map((cp): [TransferDirection, UploadCheckpoint] => ["upload", cp]),
    ...state.saved.pendingDownloads.map((cp): [TransferDirection, DownloadCheckpoint] => ["download", cp]),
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
