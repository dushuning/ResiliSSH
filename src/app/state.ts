import { freeOccupancy, isOccupied, reduceOccupancy, reduceTask, type OccupancyAction, type TaskState, type TaskAction } from "./taskState";
import type { ConnectionPayload } from "./connection";
// 运行时可变状态的唯一来源：各模块通过 state.xxx 读写，避免模块间各自持有副本。
import { ActiveQueue, ConnectionProfile, DownloadCheckpoint, PageId, RemoteDirListing, RemoteDownloadProbe, RemoteUploadProbe, RunReceipt, RunStepResult, TransferDirection, TransferView, UploadCheckpoint, UploadHistoryEntry } from "./types";

/**
 * 运行时可变状态：集中在一个对象里，各模块通过 state.xxx 读写。
 * （ES 模块不能对导入的变量重新赋值，所以不能把 let 直接 export 给别的模块改。）
 */
export const state = {
  /** 任务之外的占用（四把锁和批量），只经 occupy() 改变；下面几个只读属性是它的视图。 */
  occupancy: freeOccupancy<ActiveQueue>(),
  /** 关闭确认后禁止启动后续文件或命令，避免取消与预检返回竞争。 */
  get appClosing(): boolean { return this.occupancy.locks.includes("closing"); },
  get serverSaving(): boolean { return this.occupancy.locks.includes("savingServer"); },
  /** 正在清除断点：后端要连服务器删临时文件，弱网下是几秒；期间不能开始新传输，否则新任务的临时文件可能被这次清理删掉。 */
  get checkpointClearing(): boolean { return this.occupancy.locks.includes("clearingCheckpoint"); },
  /** 整次任务使用不可变连接快照，不再依赖编辑表单的后续状态。 */
  taskConnection: null as ConnectionPayload | null,
  task: { kind: "idle" } as TaskState,
  get isTransferring(): boolean { return this.task.kind === "transfer"; },
  get cancelInFlight(): boolean { return (this.task.kind === "transfer" || this.task.kind === "command") && this.task.cancelRequested; },
  get isReconnecting(): boolean { return this.task.kind === "transfer" && this.task.phase === "reconnecting"; },
  /** 传输已发起但尚未收到首条进度：与 stall 等待区分，避免误判为卡死 */
  get isConnecting(): boolean { return this.task.kind === "transfer" && this.task.phase === "connecting"; },
  /** 块读回校验进行中：对用户透明，仅用于抑制误报 stall */
  get isChunkVerifying(): boolean { return this.task.kind === "transfer" && this.task.phase === "chunk_verifying"; },
  /** 全文件 SHA-256 校验进行中 */
  get isFullVerifying(): boolean { return this.task.kind === "transfer" && (this.task.phase === "verifying" || this.task.phase === "committing"); },
  retryDelayMs: 0,
  retryScheduledAt: 0,
  transferDirection: "upload" as TransferDirection,
  retryCount: 0,
  noProgressRetries: 0,
  bytesAtLastRetry: -1,
  runWarnings: new Set<string>(),
  activityStartedAt: 0,
  historyEntries: [] as UploadHistoryEntry[],
  savedProfiles: [] as ConnectionProfile[],
  /**
   * 所有未完成的传输（每个任务一份断点），最近更新的在前。「当前表单对应的是哪一份」不单独存：
   * 它完全由表单内容决定，用到时现找（见 paths.ts 的 checkpointForForm），不会和表单脱节。
   */
  pendingUploads: [] as UploadCheckpoint[],
  pendingDownloads: [] as DownloadCheckpoint[],
  lastProbe: null as RemoteUploadProbe | RemoteDownloadProbe | null,
  lastProgressEventAt: 0,
  speedSamples: [] as { t: number; bytes: number }[],
  speedDisplayTimer: null as number | null,
  progressWatchdogTimer: null as number | null,
  currentPage: "transfer" as PageId,
  currentView: "compose" as TransferView,
  /** 当前这次传输的总字节与起止信息：结果页的耗时、平均速度、本次实传量都从这里算。 */
  progressTotalBytes: 0,
  progressTransferredBytes: 0,
  runStartedAt: 0,
  runStartBytes: null as number | null,
  /** 传输开始时锁定方向：取消、结果展示都以它为准，不受之后界面状态影响。 */
  runDirection: "upload" as TransferDirection,
  /** 本次传输的远端完整路径（预检解析后的结果），传完后命令的变量从这里取。 */
  runRemotePath: "",
  /** 本次传输实际的本地文件（下载时由预检解析出的保存路径）。 */
  runLocalPath: "",
  /** 最近一次完整成功的传输，结果页的凭证按钮据此生成内容。 */
  lastReceipt: null as RunReceipt | null,
  /** 传输开始时锁定的「传完后执行」命令：传输中输入框已锁定，这里只是避免读到之后的改动。 */
  runPostCommandTemplate: "",
  /** 传完后命令执行中：此时传输已结束（isTransferring=false），但界面仍停留在进行中视图。 */
  get commandRunning(): boolean { return this.task.kind === "command"; },
  /**
   * 待上传的本地文件。单文件时与 localPathInput 一致；多选/多拖入时其余文件也在这里。
   * localPathInput 始终保存第一个文件，原有的单文件逻辑（预检、路径预览）无需感知队列。
   */
  selectedUploads: [] as string[],
  /** 文件夹上传时每个文件相对所选文件夹的目录（如 dist/js），用于在远端还原目录结构；直接选的文件不在表中。 */
  uploadRelDirs: new Map<string, string>(),
  uploadSizes: new Map<string, number>(),
  /** 批量下载时选中的远端文件；remotePathInput 始终保存第一个，单文件逻辑不受影响。 */
  selectedDownloads: [] as string[],
  /** 文件夹下载时每个远端文件相对所选文件夹的目录，用于在本地还原目录结构；与 uploadRelDirs 对称。 */
  downloadRelDirs: new Map<string, string>(),
  /** 当初选择的路径（拖入的文件夹、勾选的文件等），批量历史据此一键复用。 */
  uploadRoots: [] as string[],
  uploadExcluded: new Set<string>(),
  downloadRoots: [] as string[],
  downloadExcluded: new Set<string>(),
  downloadSizes: new Map<string, number>(),
  /** 队列执行中的状态；为 null 表示当前是普通单文件传输。 */
  get activeQueue(): ActiveQueue | null { return this.occupancy.batch?.queue ?? null; },
  resolveQueueStep: null as ((result: RunStepResult) => void) | null,
  /** 批量进行中用户点了取消：文件之间没有可取消的后端任务，只能由队列在启动下一个文件前检查这个标记。 */
  get queueCancelRequested(): boolean { return this.occupancy.batch?.cancelRequested ?? false; },
  probeDebounceTimer: null as number | null,
  backgroundProbeGeneration: 0,
  /** 在途的预检请求：目标相同的第二次预检直接复用它，弱网下不必为同一个问题再开一条 SSH 连接。 */
  inflightProbe: null as { key: string; promise: Promise<RemoteUploadProbe | RemoteDownloadProbe> } | null,
  /** lastProbe 对应的预检目标；表单没变时失焦不必重新预检。lastProbe 清空时一并清空。 */
  lastProbeKey: null as string | null,
  confirmResolver: null as ((value: "ok" | "cancel" | "dismissed") => void) | null,
  confirmClosing: false,
  /** 确认框关闭动画期间待完成的收尾；期间又弹出新确认框时要提前执行，不能让定时器作用到新框上。 */
  confirmPendingClose: null as { timer: number; settle: () => void } | null,
  remoteBrowseCurrent: null as RemoteDirListing | null,
  /** 远端浏览的请求代次：关闭对话框或发起新请求后，迟到的旧结果据此丢弃。 */
  remoteBrowseGeneration: 0,
  /** 开始流程里有预检、确认框等多个 await，期间按钮仍可点；不加闸门的话双击会并发出第二个流程。 */
  get startInFlight(): boolean { return this.occupancy.locks.includes("starting"); },
  /** 开始流程当前显示在页脚的阶段提示（连接中、检查中）；只清除自己写的这一句，不误删之后出现的错误信息。 */
  startPhaseText: "",
  /** 单文件传完到结果页（或传完后命令）之间有一段完成动画，这期间同样不能改表单或另起传输。 */
  get finishingRun(): boolean { return this.task.kind === "finishing"; },
};


/**
 * 「现在不能改输入、不能另起任务」的统一判断。只看 isTransferring 会漏掉批量的文件间隙、
 * 传完后命令执行期间和开始流程的预检阶段——这些时候表单仍会被后续步骤读取。
 */
export function isBusy(): boolean {
  return state.task.kind !== "idle" || isOccupied(state.occupancy);
}

/** 所有生命周期写入经过同一入口；日志只包含阶段，不记录连接和凭据。 */
export function transitionTask(action: TaskAction) {
  const previous = state.task;
  state.task = reduceTask(previous, action);
  if (previous.kind !== state.task.kind) console.info("task_transition", { from: previous.kind, to: state.task.kind, action: action.type });
}

/** 占用状态的唯一写入口，与 transitionTask 对称；日志只记锁名和批量的起止。 */
export function occupy(action: OccupancyAction<ActiveQueue>) {
  const previous = state.occupancy;
  state.occupancy = reduceOccupancy(previous, action);
  if (previous !== state.occupancy) {
    console.info("occupancy_transition", { action: action.type, lock: "name" in action ? action.name : undefined, locks: state.occupancy.locks, batch: state.occupancy.batch !== null });
  }
}
