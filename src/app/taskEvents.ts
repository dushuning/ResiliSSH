import type { TransferDirection } from "./types";

type EventLane = TransferDirection | "command";

export interface TaskEventIdentity { task_id: string; sequence: number }

/** 每次文件尝试独立关联；重试同一路径也不能沿用上次 ID。 */
export class TaskEventGate {
  private active: { id: string; direction: EventLane; sequence: number } | null = null;

  activate(id: string, direction: EventLane) {
    this.active = { id, direction, sequence: 0 };
  }

  /** 启动失败只撤销自己的尝试，不能清掉已切换到的下一文件。 */
  retire(id?: string) {
    if (id === undefined || this.active?.id === id) this.active = null;
  }

  /** 无标识、旧任务、错误方向、重复或乱序事件一律不触及 UI/队列。 */
  accept(event: TaskEventIdentity, direction: EventLane, terminal = false): boolean {
    const active = this.active;
    if (!active || event.task_id !== active.id || direction !== active.direction
      || !Number.isSafeInteger(event.sequence) || event.sequence <= active.sequence) return false;
    active.sequence = event.sequence;
    if (terminal) this.retire(active.id);
    return true;
  }
}

export const taskEvents = new TaskEventGate();
export const commandEvents = new TaskEventGate();

/** 在调用 IPC 前安装关联，首条进度可能早于 start 的响应到达。 */
export function beginTransferAttempt(direction: TransferDirection): string {
  const id = crypto.randomUUID();
  taskEvents.activate(id, direction);
  console.info("transfer_attempt_started", { taskId: id, direction });
  return id;
}

export function acceptTransferEvent(event: TaskEventIdentity & { status?: string }, direction: TransferDirection): boolean {
  const terminal = event.status === "completed" || event.status === "cancelled" || event.status === "failed";
  return taskEvents.accept(event, direction, terminal);
}

/** 启动同步 IPC 返回前可能已收到终态；只暂存每个任务的最新进度/重试，避免丢掉完成事件。 */
export class RestoringEventRouter {
  private restoring = true;
  private pending = new Map<string, { event: TaskEventIdentity & { status?: string }; direction: TransferDirection; deliver: () => void }>();
  private static readonly MAX_PENDING = 16;

  constructor(private gate: TaskEventGate) {}

  dispatch(event: TaskEventIdentity & { status?: string }, direction: TransferDirection, deliver: () => void) {
    const terminal = (status?: string) => status === "completed" || status === "cancelled" || status === "failed";
    if (this.gate.accept(event, direction, terminal(event.status))) { deliver(); return; }
    if (!this.restoring || !event.task_id || !Number.isSafeInteger(event.sequence) || event.sequence <= 0) return;
    const key = `${event.task_id}:${event.status === undefined ? "retry" : "progress"}`;
    const previous = this.pending.get(key);
    if (previous && (terminal(previous.event.status) || previous.event.sequence >= event.sequence)) return;
    this.pending.set(key, { event, direction, deliver });
    if (this.pending.size > RestoringEventRouter.MAX_PENDING) this.pending.delete(this.pending.keys().next().value!);
  }

  /** 激活后端返回的任务 ID 后重放；其他任务仍被同一个过滤器拒绝。 */
  finishRestore() {
    this.restoring = false;
    const pending = [...this.pending.values()].sort((a, b) => a.event.sequence - b.event.sequence);
    this.pending.clear();
    pending.forEach(({ event, direction, deliver }) => this.dispatch(event, direction, deliver));
  }
}

export const transferEventRouter = new RestoringEventRouter(taskEvents);
