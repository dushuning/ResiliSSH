import { commandEvents } from "./taskEvents";
// 「传完后执行」：命令模板、常用命令收藏，以及远端命令输出的实时展示。
import { t } from "../i18n";
import { icons } from "../ui/icons";
import { invoke } from "@tauri-apps/api/core";
import { connectionPayload, type ConnectionPayload } from "./connection";
import { cancelBtn, commandConsole, commandConsoleCmd, commandMenu, commandOutput, forceOverwriteInput, hostInput, navTransferLive, portInput, postCommandInput, profileSelect, resultCommand, resultCommandLine, resultCommandOutput, saveCommandBtn } from "./dom";
import { describeError, fileNameOf, remoteDirOf } from "./format";
import { renderTaskStages, setBadge, setStatus } from "./progress";
import { currentProfile, saveProfileExtras } from "./servers";
import { isBusy, state, transitionTask } from "./state";
import { syncBusyLock } from "./transfer";
import { CommandContext, CommandOutcome } from "./types";

/** 控制台只保留最近若干行，长时间输出的命令也不会让 DOM 无限增长。 */
export const CONSOLE_MAX_LINES = 200;

export const COMMAND_STORAGE_PREFIX = "resiliss-post-command:";

export const COMMAND_VARIABLES_HINT = "{remote_dir} {file_name} {remote_path} {files}";


/** 按服务器记住上次填写的命令：不同服务器的部署命令通常不同。 */
export function commandStorageKey(): string {
  return COMMAND_STORAGE_PREFIX + (profileSelect.value || `${hostInput.value.trim()}:${portInput.value}`);
}


export function restorePostCommand() {
  postCommandInput.value = localStorage.getItem(commandStorageKey()) ?? "";
  updateSaveCommandButton();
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


export async function toggleSavedCommand() {
  const profile = currentProfile();
  const command = postCommandInput.value.trim();
  if (!profile || !command) return;
  const commands = profile.post_commands.includes(command)
    ? profile.post_commands.filter((c) => c !== command)
    : [command, ...profile.post_commands];
  try {
    await saveProfileExtras(profile, { post_commands: commands });
    updateSaveCommandButton();
  } catch (error) {
    setStatus(describeError(error), "error");
  }
}


export function openCommandMenu() {
  const profile = currentProfile();
  const commands = profile?.post_commands ?? [];
  const footer = document.createElement("div");
  footer.append(t("可用变量（自动加引号）："));
  const vars = document.createElement("code");
  vars.textContent = COMMAND_VARIABLES_HINT;
  footer.append(vars);
  commandMenu.show(
    [
      {
        items: commands.map((command) => ({
          label: command,
          onSelect: () => {
            postCommandInput.value = command;
            postCommandInput.dispatchEvent(new Event("input"));
          },
          onRemove: () => {
            if (!profile) return;
            void saveProfileExtras(profile, {
              post_commands: commands.filter((c) => c !== command),
            }).then(() => {
              updateSaveCommandButton();
              openCommandMenu();
            });
          },
        })),
      },
    ],
    profile ? t("还没有常用命令\n填好命令后点输入框里的 ☆ 保存") : t("保存服务器后即可保存常用命令"),
    footer,
  );
}


export function commandContextFor(remotePaths: string[]): CommandContext {
  const last = remotePaths[remotePaths.length - 1] ?? "";
  return {
    remote_dir: remoteDirOf(last),
    file_name: fileNameOf(last),
    remote_path: last,
    files: remotePaths.map(fileNameOf),
  };
}


export function appendConsoleLine(line: string) {
  commandOutput.append(`${line}\n`);
  while (commandOutput.childNodes.length > CONSOLE_MAX_LINES) commandOutput.firstChild?.remove();
  commandOutput.scrollTop = commandOutput.scrollHeight;
}


/**
 * 传输全部成功后执行命令。期间留在进行中视图：地图保持完成态，下方控制台实时显示输出，
 * 「取消」按钮改为停止命令。返回 null 表示命令根本没跑起来（连接失败等），错误文本放在 error 里。
 */
export let retryableCommand: { template: string; context: CommandContext; connection: ConnectionPayload } | null = null;

export async function runPostCommand(
  template: string,
  context: CommandContext,
  connection = connectionPayload(),
): Promise<{ outcome: CommandOutcome | null; error?: string }> {
  if (state.appClosing) return { outcome: null, error: t("应用正在关闭，未执行后续命令") };
  retryableCommand = { template, context: structuredClone(context), connection: structuredClone(connection) };
  const taskId = crypto.randomUUID();
  commandEvents.activate(taskId, "command");
  transitionTask({ type: "command" });
  renderTaskStages();
  // 命令用的是当前表单里的连接参数，执行期间表单必须保持锁定，也不能另起一次传输。
  syncBusyLock();
  commandOutput.textContent = "";
  commandConsoleCmd.textContent = template;
  commandConsole.classList.remove("hidden");
  setBadge(t("执行命令中"), "verifying");
  cancelBtn.textContent = t("停止命令");
  cancelBtn.disabled = false;
  cancelBtn.classList.remove("hidden");
  navTransferLive.classList.remove("hidden");
  try {
    const outcome = await invoke<CommandOutcome>("run_remote_command", {
      request: { task_id: taskId, connection, template, context },
    });
    if (outcome.exit_code === 0 && !outcome.cancelled && !outcome.timed_out) retryableCommand = null;
    return { outcome };
  } catch (error) {
    return { outcome: null, error: describeError(error) };
  } finally {
    commandEvents.retire(taskId);
    transitionTask({ type: "stop", finishing: true });
    syncBusyLock();
    commandConsole.classList.add("hidden");
    cancelBtn.classList.add("hidden");
    // 点过「停止命令」后按钮处于禁用状态；这里不复位的话，下一次传输的「取消传输」会一直点不了。
    cancelBtn.disabled = false;
    navTransferLive.classList.add("hidden");
  }
}


/** 结果页的命令区：成功也展示末尾输出，方便确认服务确实起来了。 */
export function showCommandResult(outcome: CommandOutcome | null, error?: string) {
  const retry = document.querySelector<HTMLButtonElement>("#retryCommandBtn");
  if (retry) retry.classList.toggle("hidden", !retryableCommand || (!outcome && !error));
  if (!outcome && !error) {
    retryableCommand = null;
    resultCommand.classList.add("hidden");
    return;
  }
  resultCommand.classList.remove("hidden");
  resultCommandLine.textContent = `$ ${outcome?.command ?? state.runPostCommandTemplate}`;
  const output = outcome ? outcome.output_tail.join("\n") : (error ?? "");
  resultCommandOutput.textContent = output || t("（没有输出）");
}


export function describeCommandFailure(outcome: CommandOutcome | null, error?: string): string {
  if (!outcome) return t("命令结果未知，请先核对远端状态，避免重复执行：{error}", { error: error ?? t("未知错误") });
  if (outcome.cancelled) return t("命令已被停止（远端进程可能仍在运行）");
  if (outcome.timed_out) return t("命令超过 10 分钟没有任何输出，已停止等待");
  return t("命令执行失败，退出码 {p1}", { p1: outcome.exit_code ?? t("未知") });
}

