// 关闭窗口的流程：有任务时先确认，处理未保存的服务器编辑，让后端停下所有任务，然后才真正关闭。
// 后端拦下关闭请求后发事件过来，由这里决定能不能关（见后端的 CloseGate）。
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { t } from "../i18n";
import { showConfirm } from "./dialogs";
import { describeError } from "./format";
import { showTransferStatus } from "./progress";
import { resolveServerDraft } from "./serverDraft";
import { isBusy, state } from "./state";
import { syncBusyLock } from "./transfer";

// 连点关闭只共享一次确认；后端空闲不代表前端队列/预检已经结束。
let closeRequested = false;


export async function handleCloseRequest() {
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
}
