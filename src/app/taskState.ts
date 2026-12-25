/** 单文件/命令的互斥生命周期；队列和启动请求是外层调度锁，不伪装成文件阶段。 */
export type TransferPhase = 'connecting' | 'transferring' | 'chunk_verifying' | 'verifying' | 'committing' | 'reconnecting';
export type TaskState =
  | { kind: 'idle' }
  | { kind: 'transfer'; phase: TransferPhase; cancelRequested: boolean }
  | { kind: 'finishing' }
  | { kind: 'command'; cancelRequested: boolean };
export type TaskAction =
  | { type: 'start' }
  | { type: 'phase'; phase: TransferPhase }
  | { type: 'stop'; finishing?: boolean }
  | { type: 'command' }
  | { type: 'settle' }
  | { type: 'cancel'; requested: boolean };

/** 阶段消息不能复活结束的任务，取消期间也不能被迟到进度解除取消。事件身份另由 TaskEventGate 校验。 */
export function reduceTask(task: TaskState, action: TaskAction): TaskState {
  switch (action.type) {
    case 'start': return { kind: 'transfer', phase: 'connecting', cancelRequested: false };
    case 'phase': return task.kind === 'transfer' ? { ...task, phase: action.phase } : task;
    case 'stop': return action.finishing ? { kind: 'finishing' } : { kind: 'idle' };
    case 'command': return { kind: 'command', cancelRequested: false };
    case 'settle': return task.kind === 'finishing' || task.kind === 'command' ? { kind: 'idle' } : task;
    case 'cancel': return task.kind === 'transfer' || task.kind === 'command' ? { ...task, cancelRequested: action.requested } : task;
  }
}


/**
 * 任务之外的「占用」：这些状态会和单文件生命周期同时成立（传输中关闭窗口、批量里正在传某个文件），
 * 所以不并进 TaskState，而是单独一份。它们以前是六个各处置位、各处复位的布尔值，
 * 漏掉一处复位就会让「开始」按钮永久失效；现在只能经 reduceOccupancy 改变。
 */
export type LockName = 'closing' | 'savingServer' | 'clearingCheckpoint' | 'starting';
export interface Occupancy<Q> {
  readonly locks: readonly LockName[];
  /** 批量进行中。取消意图放在批量内部：没有批量时无处可置，也就不会有无人复位的取消标记。 */
  readonly batch: { readonly queue: Q; readonly cancelRequested: boolean } | null;
}
export type OccupancyAction<Q> =
  | { type: 'lock'; name: LockName }
  | { type: 'unlock'; name: LockName }
  | { type: 'batchStart'; queue: Q }
  | { type: 'batchCancel' }
  | { type: 'batchEnd' };

export function freeOccupancy<Q>(): Occupancy<Q> {
  return { locks: [], batch: null };
}

/** 重复加锁、解一把没上的锁、取消不存在的批量都原样返回：调用方的 finally 可以无条件执行。 */
export function reduceOccupancy<Q>(occupancy: Occupancy<Q>, action: OccupancyAction<Q>): Occupancy<Q> {
  switch (action.type) {
    case 'lock': return occupancy.locks.includes(action.name) ? occupancy : { ...occupancy, locks: [...occupancy.locks, action.name] };
    case 'unlock': return occupancy.locks.includes(action.name) ? { ...occupancy, locks: occupancy.locks.filter((name) => name !== action.name) } : occupancy;
    case 'batchStart': return { ...occupancy, batch: { queue: action.queue, cancelRequested: false } };
    case 'batchCancel': return occupancy.batch && !occupancy.batch.cancelRequested ? { ...occupancy, batch: { ...occupancy.batch, cancelRequested: true } } : occupancy;
    case 'batchEnd': return occupancy.batch ? { ...occupancy, batch: null } : occupancy;
  }
}

export function isOccupied<Q>(occupancy: Occupancy<Q>): boolean {
  return occupancy.locks.length > 0 || occupancy.batch !== null;
}
