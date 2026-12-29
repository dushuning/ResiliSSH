import { freeOccupancy, isOccupied, reduceOccupancy, reduceTask, type OccupancyAction, type TaskState, type TaskAction } from "./taskState";
import type { ConnectionPayload } from "./connection";
// 运行时可变状态的唯一来源：各模块通过 state.xxx 读写，避免模块间各自持有副本。
import { ActiveQueue, ConnectionProfile, DownloadCheckpoint, PageId, RemoteDirListing, RemoteDownloadProbe, RemoteUploadProbe, RunReceipt, RunStepResult, TransferDirection, TransferView, UploadCheckpoint, UploadHistoryEntry } from "./types";

/** 本次运行（一个文件的一次传输，或一次批量里正在传的那个文件）的事实。传输开始时写入，之后只读。 */
function freshRun() {
  return {
    /** 整次任务使用不可变连接快照，不再依赖编辑表单的后续状态。 */
    connection: null as ConnectionPayload | null,
    /** 传输开始时锁定方向：取消、结果展示都以它为准，不受之后界面状态影响。 */
    direction: "upload" as TransferDirection,
    /** 远端完整路径（预检解析后的结果），传完后命令的变量从这里取。 */
    remotePath: "",
    /** 实际的本地文件（下载时由预检解析出的保存路径）。 */
    localPath: "",
    /** 传输开始时锁定的「传完后执行」命令：传输中输入框已锁定，这里只是避免读到之后的改动。 */
    postCommand: "",
    /** 总字节与起止信息：结果页的耗时、平均速度、本次实传量都从这里算。 */
    totalBytes: 0,
    transferredBytes: 0,
    startedAt: 0,
    startBytes: null as number | null,
    activityStartedAt: 0,
    warnings: new Set<string>(),
    retryCount: 0,
    retryDelayMs: 0,
    retryScheduledAt: 0,
    noProgressRetries: 0,
    bytesAtLastRetry: -1,
    lastProgressEventAt: 0,
    speedSamples: [] as { t: number; bytes: number }[],
    /** 最近一次完整成功的传输，结果页的凭证按钮据此生成内容。 */
    lastReceipt: null as RunReceipt | null,
    /** 批量中：当前文件结束时用它把结果交回队列。为 null 表示这是普通的单文件传输。 */
    resolveQueueStep: null as ((result: RunStepResult) => void) | null,
    /** 开始流程当前显示在页脚的阶段提示（连接中、检查中）；只清除自己写的这一句，不误删之后出现的错误信息。 */
    startPhaseText: "",
  };
}

/** 一个方向上用户选中要传的文件。上传、下载结构相同，按方向取用，不必每处写两遍。 */
function freshSelection() {
  return {
    /** 待传的文件。单文件时与对应的路径输入框一致；多选时其余文件也在这里，输入框保存第一个。 */
    paths: [] as string[],
    /** 切回此方向时恢复目标，避免上传源文件变成下载覆盖目标。 */
    destination: "",
    /** 选文件夹时每个文件相对所选文件夹的目录（如 dist/js），用于在目标端还原目录结构；直接选的文件不在表中。 */
    relDirs: new Map<string, string>(),
    sizes: new Map<string, number>(),
    /** 当初选择的路径（拖入的文件夹、勾选的文件等），批量历史据此一键复用。 */
    roots: [] as string[],
    excluded: new Set<string>(),
  };
}

/**
 * 运行时可变状态的唯一来源，按用途分组。各模块通过 state.xxx 读写，避免各自持有副本。
 * （ES 模块不能对导入的变量重新赋值，所以不能把 let 直接 export 给别的模块改。）
 *
 * - task / occupancy：现在在忙什么，只能经 transitionTask() / occupy() 改变
 * - run：本次运行的事实
 * - selection：用户选了哪些文件
 * - probe：预检的结果与在途请求
 * - saved：从后端读来的已保存数据
 * - ui：只与界面呈现有关的状态
 */
export const state = {
  task: { kind: "idle" } as TaskState,
  /** 任务之外的占用（四把锁和批量），只经 occupy() 改变；下面几个只读属性是它的视图。 */
  occupancy: freeOccupancy<ActiveQueue>(),
  /** 表单上选的方向。运行中以 run.direction 为准。 */
  transferDirection: "upload" as TransferDirection,

  run: freshRun(),
  selection: { upload: freshSelection(), download: freshSelection() },
  probe: {
    last: null as RemoteUploadProbe | RemoteDownloadProbe | null,
    /** last 对应的预检目标；表单没变时失焦不必重新预检。last 清空时一并清空。 */
    lastKey: null as string | null,
    /** 在途的预检请求：目标相同的第二次预检直接复用它，弱网下不必为同一个问题再开一条 SSH 连接。 */
    inflight: null as { key: string; promise: Promise<RemoteUploadProbe | RemoteDownloadProbe> } | null,
    debounceTimer: null as number | null,
    backgroundGeneration: 0,
  },
  saved: {
    history: [] as UploadHistoryEntry[],
    profiles: [] as ConnectionProfile[],
    /**
     * 所有未完成的传输（每个任务一份断点），最近更新的在前。「当前表单对应的是哪一份」不单独存：
     * 它完全由表单内容决定，用到时现找（见 paths.ts 的 checkpointForForm），不会和表单脱节。
     */
    pendingUploads: [] as UploadCheckpoint[],
    pendingDownloads: [] as DownloadCheckpoint[],
    /** 最近一次读取断点时更新最晚的方向，供启动提示使用。 */
    newestDirection: null as TransferDirection | null,
  },
  ui: {
    page: "transfer" as PageId,
    caseInsensitiveDirectory: null as string | null,
    view: "compose" as TransferView,
    confirmResolver: null as ((value: "ok" | "cancel" | "dismissed") => void) | null,
    confirmClosing: false,
    /** 确认框关闭动画期间待完成的收尾；期间又弹出新确认框时要提前执行，不能让定时器作用到新框上。 */
    confirmPendingClose: null as { timer: number; settle: () => void } | null,
    remoteBrowse: null as RemoteDirListing | null,
    /** 远端浏览的请求代次：关闭对话框或发起新请求后，迟到的旧结果据此丢弃。 */
    remoteBrowseGeneration: 0,
    speedDisplayTimer: null as number | null,
    progressWatchdogTimer: null as number | null,
  },

  // ---- task 的只读视图 ----
  get isTransferring(): boolean { return this.task.kind === "transfer"; },
  get cancelInFlight(): boolean { return (this.task.kind === "transfer" || this.task.kind === "command") && this.task.cancelRequested; },
  get isReconnecting(): boolean { return this.task.kind === "transfer" && this.task.phase === "reconnecting"; },
  /** 传输已发起但尚未收到首条进度：与 stall 等待区分，避免误判为卡死 */
  get isConnecting(): boolean { return this.task.kind === "transfer" && this.task.phase === "connecting"; },
  /** 块读回校验进行中：对用户透明，仅用于抑制误报 stall */
  get isChunkVerifying(): boolean { return this.task.kind === "transfer" && this.task.phase === "chunk_verifying"; },
  /** 全文件 SHA-256 校验进行中 */
  get isFullVerifying(): boolean { return this.task.kind === "transfer" && (this.task.phase === "verifying" || this.task.phase === "committing"); },
  /** 传完后命令执行中：此时传输已结束（isTransferring=false），但界面仍停留在进行中视图。 */
  get commandRunning(): boolean { return this.task.kind === "command"; },
  /** 单文件传完到结果页（或传完后命令）之间有一段完成动画，这期间同样不能改表单或另起传输。 */
  get finishingRun(): boolean { return this.task.kind === "finishing"; },

  // ---- occupancy 的只读视图 ----
  /** 关闭确认后禁止启动后续文件或命令，避免取消与预检返回竞争。 */
  get appClosing(): boolean { return this.occupancy.locks.includes("closing"); },
  get serverSaving(): boolean { return this.occupancy.locks.includes("savingServer"); },
  /** 正在清除断点：后端要连服务器删临时文件，弱网下是几秒；期间不能开始新传输，否则新任务的临时文件可能被这次清理删掉。 */
  get checkpointClearing(): boolean { return this.occupancy.locks.includes("clearingCheckpoint"); },
  /** 开始流程里有预检、确认框等多个 await，期间按钮仍可点；不加闸门的话双击会并发出第二个流程。 */
  get startInFlight(): boolean { return this.occupancy.locks.includes("starting"); },
  /** 队列执行中的状态；为 null 表示当前是普通单文件传输。 */
  get activeQueue(): ActiveQueue | null { return this.occupancy.batch?.queue ?? null; },
  /** 批量进行中用户点了取消：文件之间没有可取消的后端任务，只能由队列在启动下一个文件前检查这个标记。 */
  get queueCancelRequested(): boolean { return this.occupancy.batch?.cancelRequested ?? false; },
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
