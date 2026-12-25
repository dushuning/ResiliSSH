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
