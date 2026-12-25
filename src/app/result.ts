// 结果展示独立于传输事件处理；保持凭证、命令与批量结果的既有语义。
import { showConfirm } from "./dialogs";
import { t } from "../i18n";
import { icons } from "../ui/icons";
import { retryableCommand, commandContextFor, describeCommandFailure, runPostCommand, showCommandResult } from "./command";
import { blockMap, resultCard, resultCommand, resultIcon, resultStats, resultSubtitle, resultTitle, verifySummary } from "./dom";
import { formatBytes, formatDuration } from "./format";
import { hideVerifySummary } from "./progress";
import { recordReceipt, syncReceiptVisibility } from "./receipt";
import { isBusy, state, transitionTask } from "./state";
import { showTransferView, syncBusyLock, verificationModeText } from "./transfer";
import type { ReceiptFile, ResultKind, RunStats } from "./types";

/** 必须在 setTransferring(false) / resetSpeedTracker 之前取，之后计数会被清零。 */
export function collectRunStats(): RunStats {
  return {
    elapsedMs: state.runStartedAt > 0 ? Date.now() - state.runStartedAt : 0,
    movedBytes: Math.max(0, state.progressTransferredBytes - (state.runStartBytes ?? state.progressTransferredBytes)),
    retries: Math.max(state.retryCount, blockMap.retryCount),
  };
}


/** 传输成功后的收尾：有命令就先执行命令，再按命令结果决定结果页是「完成」还是「警告」。 */
export async function finishSuccessfulRun(
  title: string,
  message: string,
  stats: RunStats,
  remotePaths: string[],
  files: ReceiptFile[] = [{ local: state.runLocalPath, remote: state.runRemotePath }],
  verification = verifySummary.textContent || verificationModeText(),
) {
  // 走到这里说明文件都已送达且校验通过（命令失败不影响这一点），可以出具凭证。
  recordReceipt(state.runDirection, files, stats, verification);
  if (!state.runPostCommandTemplate) {
    showCommandResult(null);
    showResult("ok", title, message, stats);
    return;
  }
  const { outcome, error } = await runPostCommand(state.runPostCommandTemplate, commandContextFor(remotePaths));
  showCommandResult(outcome, error);
  if (outcome?.exit_code === 0 && !outcome.cancelled && !outcome.timed_out) {
    showResult("ok", title, t("{message}\n已执行命令，退出码 0", { message }), stats);
  } else {
    showResult("warn", t("{title}，但命令未成功", { title }), describeCommandFailure(outcome, error), stats);
  }
}


/**
 * transferOk：本次的文件是否全部传输成功。「传完但命令失败」仍为 true（下一步是再传一个），
 * 「批量中部分文件失败」为 false（下一步是重试失败的文件）。两者都显示为警告，但后续操作不同。
 */
let lastResultStats: RunStats = { elapsedMs: 0, movedBytes: 0, retries: 0 };

export function showResult(
  kind: ResultKind,
  title: string,
  subtitle: string,
  stats: RunStats,
  transferOk = kind === "ok" || kind === "warn",
) {
  lastResultStats = stats;
  transitionTask({ type: "settle" });
  syncBusyLock();
  resultCard.className = `result-card ${kind}`;
  resultCard.dataset.transferOk = transferOk ? "1" : "";
  syncReceiptVisibility(transferOk);
  resultIcon.innerHTML =
    kind === "ok" ? icons.check : kind === "paused" ? icons.pause : icons.alert;
  resultTitle.textContent = title;
  resultSubtitle.textContent = [subtitle, ...state.runWarnings].filter(Boolean).join("\n");
  // 「传完但命令失败」时文件本身已校验通过，校验结论仍然有效，要保留。
  if (kind !== "ok" && kind !== "warn") hideVerifySummary();
  if (kind === "error" || kind === "paused") resultCommand.classList.add("hidden");

  const avg = stats.elapsedMs > 0 ? stats.movedBytes / (stats.elapsedMs / 1000) : 0;
  const rows: [string, string][] = [
    [t("用时"), formatDuration(stats.elapsedMs)],
    [t("本次传输"), formatBytes(stats.movedBytes)],
    [stats.retries > 0 ? t("自动重连") : t("平均速度"), stats.retries > 0 ? t("{retries} 次", { retries: stats.retries }) : `${formatBytes(avg)}/s`],
  ];
  // 没有实际传输（如远端已是最新）时，用时、速度都没有意义。
  resultStats.classList.toggle("hidden", stats.movedBytes === 0 && stats.retries === 0);
  resultStats.replaceChildren(
    ...rows.map(([label, value]) => {
      const item = document.createElement("div");
      const dt = document.createElement("dt");
      dt.textContent = label;
      const dd = document.createElement("dd");
      dd.textContent = value;
      item.append(dt, dd);
      return item;
    }),
  );
  showTransferView("result");
}



/** 命令可能已在远端生效；独立重试前必须明确确认，不重复传文件。 */
export async function retryPostCommand() {
  const saved = retryableCommand;
  if (isBusy() || !saved) return;
  const confirmed = await showConfirm(t("仅重试命令"), t("远端命令可能已经生效，请先核对状态。确认在 {endpoint} 再执行一次？\n{command}", {
    endpoint: `${saved.connection.username}@${saved.connection.host}:${saved.connection.port}`, command: saved.template,
  }), { ok: t("仅重试命令"), tone: "warn" });
  if (!confirmed || isBusy() || saved !== retryableCommand) return;
  state.runPostCommandTemplate = saved.template;
  showTransferView("run");
  const { outcome, error } = await runPostCommand(saved.template, saved.context, saved.connection);
  showCommandResult(outcome, error);
  const ok = outcome?.exit_code === 0 && !outcome.cancelled && !outcome.timed_out;
  showResult(ok ? "ok" : "warn", t("文件已送达"), ok ? t("命令执行成功") : describeCommandFailure(outcome, error), lastResultStats, true);
}
