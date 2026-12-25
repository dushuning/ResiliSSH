// 「取消」按钮背后的流程：停止传完后命令、取消当前传输、或让批量在下一个文件前停下。
// 单独成模块而不是写在入口文件的事件回调里：这里的分支和时序（取消请求与完成事件谁先到）
// 出过问题，需要能脱离页面测试。
import { invoke } from "@tauri-apps/api/core";
import { t } from "../i18n";
import { cancelBtn } from "./dom";
import { describeError } from "./format";
import { setBadge, setStatus } from "./progress";
import { state, transitionTask } from "./state";


export function requestCancel() {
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
}
