import type { TaskEventIdentity } from "./taskEvents";
// 前后端共享的数据结构（与 Rust 端 serde 结构对应）及界面内部类型。
import type { ByteRange } from "../ui/blockMap";

export type { ByteRange };

export interface SshHostEntry {
  alias: string;
  hostname: string | null;
  user: string | null;
  port: number | null;
  identity_file: string | null;
  /** ProxyJump 中离目标最近的一跳：别名或 user@host:port。 */
  proxy_jump: string | null;
}


export interface ConnectionProfile {
  id: string;
  name: string;
  host: string;
  port: number;
  username: string;
  auth_kind: "password" | "private_key";
  key_path: string | null;
  password?: string | null;
  key_passphrase?: string | null;
  created_at: number;
  bookmarks: string[];
  post_commands: string[];
  remember_secrets: boolean;
  /** 经由的跳板机（另一台已保存服务器的 id）。 */
  jump_profile_id?: string | null;
}


export interface CommandOutcome {
  command: string;
  exit_code: number | null;
  cancelled: boolean;
  timed_out: boolean;
  output_tail: string[];
}


export interface CommandContext {
  remote_dir: string;
  file_name: string;
  remote_path: string;
  files: string[];
}


export interface ProfileSecrets {
  password: string | null;
  key_passphrase: string | null;
}


export interface UploadHistoryEntry {
  id: string;
  local_path: string;
  remote_path: string;
  host: string;
  port: number;
  username: string;
  file_size: number;
  status: string;
  retry_count: number;
  finished_at: number;
  message: string | null;
  direction?: string;
  /** 批量传输整体一条记录；单文件传输为空。 */
  batch?: BatchSummary | null;
}


export interface BatchSummary {
  label: string;
  file_count: number;
  done_count: number;
  failed_count: number;
  /** 当初选择的路径，复用时重新展开；选择过多时为空，表示不能一键复用。 */
  roots: string[];
  excluded?: string[];
}


export interface HostKeyInfo {
  status: "trusted" | "unknown" | "changed";
  fingerprint: string;
  key_type: string;
}


export interface UploadCheckpoint {
  /** 断点的标识（也是它的文件名）；旧版本留下的单一断点为空串。清除断点时原样传回后端。 */
  id: string;
  local_path: string;
  remote_path: string;
  host: string;
  port: number;
  username: string;
  auth_kind: "password" | "private_key";
  key_path: string | null;
  file_size: number;
  /** 已上传的字节总数。并行传输时已完成的部分不一定连续，所以它是数量，不是续传偏移。 */
  /** 开始上传时本地文件的修改时间（秒）；旧版断点没有记录时为 null。 */
  local_mtime: number | null;
  uploaded_bytes: number;
  // 以下字段后端总会给出（旧版断点文件里缺的由后端补默认值），所以不是可选的。
  verified_bytes: number;
  retry_count: number;
  failure_reason: string | null;
  status: "in_progress" | "failed" | "completed";
  /** 数据是否先写临时文件、校验通过后再替换目标；旧版断点为 false（直接写在目标文件里）。 */
  staged: boolean;
  /** 目标端现有的每一块是否都做过读回比对。 */
  all_chunks_verified: boolean;
  /** 已完成的字节区间；旧版断点为空，此时进度是开头连续的 verified_bytes 字节。 */
  done_ranges: ByteRange[];
}


export interface RemoteUploadProbe {
  resolved_remote_path: string;
  remote_exists: boolean;
  remote_size: number;
  local_size: number;
  verified_bytes: number;
  verified_sha256?: string | null;
  action:
    | "new"
    | "resume"
    | "overwrite"
    | "full_reupload"
    | "verify_retry"
    | "identical"
    | "insufficient_space"
    /** 目标已存在，而服务器只开放 SFTP、无法安全替换它；与空间不足一样在开始前拦下。 */
    | "replace_unavailable";
  message: string;
}


/** 引擎语义不依赖错误文案；兼容旧事件时此对象可缺省。 */
export interface TransferFailure {
  code: string;
  retryable: boolean;
  action: string;
}

export interface UploadProgressEvent extends TaskEventIdentity {
  failure?: TransferFailure;
  /** 已传字节总数（已完成的区间 + 正在传的块里已传的部分）：用于百分比、速度和剩余时间，不是文件偏移。 */
  uploaded_bytes: number;
  total_bytes: number;
  status: string;
  message: string;
  retry_count: number;
  verify_summary?: string | null;
  verified_sha256?: string | null;
  /** 已完成的字节区间，供分块地图画出不连续的进度；与进度无关的事件（取消、等待、完成等）不带。 */
  done_ranges?: ByteRange[];
}


export interface UploadRetryEvent extends TaskEventIdentity {
  delay_ms: number;
  message: string;
  retry_count: number;
}


export interface DownloadCheckpoint {
  /** 断点的标识，含义同 UploadCheckpoint.id。 */
  id: string;
  local_path: string;
  remote_path: string;
  host: string;
  port: number;
  username: string;
  auth_kind: "password" | "private_key";
  key_path: string | null;
  file_size: number;
  /** 已下载的字节总数，含义与 UploadCheckpoint.uploaded_bytes 相同：是数量，不是偏移。 */
  /** 开始下载时远端文件的修改时间（秒）；旧版断点没有记录时为 null。 */
  remote_mtime: number | null;
  downloaded_bytes: number;
  verified_bytes: number;
  retry_count: number;
  failure_reason: string | null;
  status: "in_progress" | "failed" | "completed";
  /** 数据是否先写临时文件、校验通过后再换成正式文件；旧版断点为 false。 */
  staged: boolean;
  all_chunks_verified: boolean;
  /** 已完成的字节区间；旧版断点为空，此时进度是开头连续的 verified_bytes 字节。 */
  done_ranges: ByteRange[];
}


export interface RemoteDownloadProbe {
  resolved_local_path: string;
  resolved_remote_path: string;
  remote_exists: boolean;
  remote_size: number;
  local_size: number;
  verified_bytes: number;
  verified_sha256?: string | null;
  action:
    | "new"
    | "resume"
    | "overwrite"
    | "full_redownload"
    | "verify_retry"
    | "identical"
    | "insufficient_space";
  message: string;
}


export interface DownloadProgressEvent extends TaskEventIdentity {
  failure?: TransferFailure;
  /** 含义与 UploadProgressEvent.uploaded_bytes 相同。 */
  downloaded_bytes: number;
  total_bytes: number;
  status: string;
  message: string;
  retry_count: number;
  verify_summary?: string | null;
  verified_sha256?: string | null;
  done_ranges?: ByteRange[];
}


export interface DownloadRetryEvent extends TaskEventIdentity {
  delay_ms: number;
  message: string;
  retry_count: number;
}


export interface RemoteDirEntry {
  name: string;
  path: string;
  is_dir: boolean;
  size: number;
}


export interface RemoteDirListing {
  path: string;
  parent: string | null;
  entries: RemoteDirEntry[];
}


export type TransferDirection = "upload" | "download";


export type ThemePreference = "system" | "light" | "dark";


export type StatePanelKind = "info" | "warn" | "error" | "neutral";


export interface TransferStateView {
  kind: StatePanelKind;
  title: string;
  detail?: string;
  hint?: string;
  showClear: boolean;
}


export type PageId = "transfer" | "servers" | "history" | "logs" | "settings";

export type TransferView = "compose" | "run" | "result";

/** 展开后的待传文件。上传时 path 是本地路径，下载时是远端路径；rel_dir 是相对所选文件夹的目录。 */
export interface LocalEntry {
  path: string;
  rel_dir: string;
  size: number;
}


export interface ExpandedPaths {
  entries: LocalEntry[];
  truncated: boolean;
  /** 读不了的子目录：其中的文件不在 entries 里，必须提醒用户。 */
  unreadable_dirs: string[];
  /** 存在但不会传输的条目（文件夹里的符号链接、特殊文件、名字无法识别的文件）。 */
  skipped: string[];
}


export type QueueItemStatus = "pending" | "running" | "done" | "failed" | "cancelled";


/**
 * 队列中的一个文件。source 是被传的文件（上传为本地路径、下载为远端路径），
 * target 是它要放进的目录（上传为远端目录、下载为本地目录），开始时分别填入两个路径输入框。
 */
export interface QueueItem {
  source: string;
  target: string;
  /** 展示用名称：文件夹上传时带上相对目录，便于区分同名文件。 */
  label: string;
  remote: string;
  /** 实际的本地文件路径（下载时由预检解析出），用于传输凭证。 */
  local: string;
  status: QueueItemStatus;
  message?: string;
  stats?: RunStats;
  /** 两端已完全一致而跳过，凭证里需注明「本次未传输」。 */
  identical?: boolean;
  proof?: FileProof;
}


/** 单个文件传输的终态，由 handleProgressUpdate 交回给队列调度。 */
export interface RunStepResult {
  proof?: FileProof;
  failure?: TransferFailure;
  status: "completed" | "failed" | "cancelled";
  message: string;
  stats: RunStats;
}


export interface ConnectionReadiness {
  ready: boolean;
  summary: string;
  detail?: string;
}


/**
 * 预检、确认、启动一个文件（startOneUpload / startOneDownload）的结果。
 * started：后端已开始传输；identical：两端已完全一致，无需传输；
 * declined：没有启动——单文件时是用户在确认框里放弃，批量时是用户在预检期间取消了整个批量。
 * 单文件与队列共用：队列只是对每个文件依次调用它，续传、校验等行为完全一致。
 */
export type UploadStart = "started" | "declined" | "identical";


export type ResultKind = "ok" | "warn" | "error" | "paused";


/**
 * 启动一个文件要用到的表单内容。点「开始」时（批量则在整批开始时）从表单读一次，
 * 之后预检、确认、发给后端的启动请求都用这一份：隔着几次网络等待再回头读输入框的话，
 * 「检查过的」和「实际传的」可能不是同一组值。
 */
export interface RunSpec {
  localPath: string;
  remotePath: string;
  forceOverwrite: boolean;
  reliable: boolean;
  /** 传完后命令；下载时恒为空（该字段在下载模式下隐藏，不能悄悄执行）。 */
  postCommand: string;
}


export interface ActiveQueue {
  items: QueueItem[];
  index: number;
  /** 全部文件的总字节数；有文件大小未知时为 0，此时只显示个数，不显示可能误导的总量。 */
  totalBytes: number;
  /** 已结束（成功、跳过或失败）的文件字节数之和。 */
  doneBytes: number;
}


export interface FileProof {
  size?: number;
  sha256?: string | null;
  verification: string;
}

export interface ReceiptFile extends FileProof {
  local: string;
  remote: string;
  skipped?: boolean;
}


export interface RunReceipt {
  direction: TransferDirection;
  endpoint: string;
  /** 经过的跳板机，按连接顺序从最外层写起。 */
  via: string[];
  startedAt: number;
  finishedAt: number;
  elapsedMs: number;
  retries: number;
  files: ReceiptFile[];
}


export interface RunStats {
  elapsedMs: number;
  movedBytes: number;
  retries: number;
}

