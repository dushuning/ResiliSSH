// 批量清单与进度由后端原子保存；localStorage 仅用于迁移旧记录。
// 这里负责存取和持久化状态提示；什么时候保存、怎么恢复由 queue.ts 决定。
import { invoke } from "@tauri-apps/api/core";
import { t } from "../i18n";
import { LocalEntry, TransferDirection } from "./types";

/** 批量的描述（文件列表等）：开始时写一次，之后不变。 */
export const BATCH_STORAGE_KEY = "resiliss-batch";

/** 旧版本的分离状态键，只用于一次性迁移。 */
export const BATCH_STATUS_STORAGE_KEY = "resiliss-batch-status";

/** 存储格式的版本：结构变了就加一，读到别的版本时直接丢弃，不去猜旧数据的含义。 */
const BATCH_FORMAT_VERSION = 1;

/** 正在传和被取消的文件都算 pending：它们的进度在后端断点里，恢复时经正常预检续传。 */
export type SavedFileStatus = "pending" | "done" | "failed";

const STATUS_CODES: Record<SavedFileStatus, string> = { pending: "p", done: "d", failed: "f" };

const STATUS_BY_CODE = new Map(
  (Object.entries(STATUS_CODES) as [SavedFileStatus, string][]).map(([status, code]) => [code, status]),
);


/**
 * 重建剩余工作所需的全部信息。不含密码和口令：服务器只记 id，凭据在恢复时照常从钥匙串读；
 * host/port/username 用于核对「这台服务器还是不是当初那台」。
 */
export interface SavedBatch {
  version: number;
  direction: TransferDirection;
  server: { profileId: string; host: string; port: number; username: string };
  /** 目标目录（上传为远端目录，下载为本地目录）。 */
  baseDir: string;
  /** 当初选择的路径：恢复后产生的批量历史仍要靠它一键复用。 */
  roots: string[];
  excluded?: string[];
  postCommand: string;
  reliable: boolean;
  /** 本轮要传的文件，含相对目录（还原目录结构）与大小（总进度）。 */
  files: LocalEntry[];
  /** 同一个批量在之前几轮（重试、继续）里已经完成的文件数，只用于提示「共多少个」。 */
  completedBefore: number;
}


export interface LoadedBatch extends SavedBatch {
  statuses: SavedFileStatus[];
}


let currentBatch: LoadedBatch | null = null;

/** 恢复保证需要可见，不能仅写 console 后让用户以为整批一定能恢复。 */
export function showBatchRecoveryStatus(saved: boolean) {
  const banner = document.querySelector<HTMLElement>("#batchRecoveryStatus")!;
  banner.classList.remove("hidden");
  banner.classList.toggle("recovery-warning", !saved);
  banner.textContent = saved
    ? t("批量恢复信息已保存，退出后可继续未完成的文件")
    : t("本批次恢复信息未保存，请勿依赖退出后整批恢复。当前文件的断点仍单独保留。");
}

/** 一份完整快照只对应一次原子写，文件与状态不再分开落盘。 */
export async function saveBatch(batch: Omit<SavedBatch, "version">, statuses: SavedFileStatus[]): Promise<boolean> {
  currentBatch = { ...batch, version: BATCH_FORMAT_VERSION, statuses };
  try {
    await invoke("save_batch", { batch: currentBatch });
    showBatchRecoveryStatus(true);
    return true;
  } catch (error) {
    console.error("batch_save_failed", { files: batch.files.length, error });
    await clearSavedBatch();
    showBatchRecoveryStatus(false);
    return false;
  }
}

/** 状态落盘失败后仍可继续传输，但必须告诉用户恢复清单可能落后。 */
export async function saveBatchStatuses(statuses: SavedFileStatus[]): Promise<boolean> {
  if (!currentBatch) return false;
  return saveBatch(currentBatch, statuses);
}

/** 清除失败不能伪装为成功；保留可见告警，避免下次误解残留清单。 */
export async function clearSavedBatch(): Promise<boolean> {
  currentBatch = null;
  try {
    await invoke("clear_batch");
    localStorage.removeItem(BATCH_STORAGE_KEY);
    localStorage.removeItem(BATCH_STATUS_STORAGE_KEY);
    document.querySelector("#batchRecoveryStatus")?.classList.add("hidden");
    return true;
  } catch (error) {
    console.error("batch_clear_failed", { error });
    showBatchRecoveryStatus(false);
    return false;
  }
}

/** 先读后端记录；只有迁移成功后才移除旧 WebView 数据。 */
export async function loadSavedBatch(): Promise<LoadedBatch | null> {
  const stored = await invoke<LoadedBatch | null>("load_batch");
  if (stored) { currentBatch = stored; return stored; }
  const serialized = localStorage.getItem(BATCH_STORAGE_KEY);
  if (serialized === null) return null;
  const batch = JSON.parse(serialized) as SavedBatch;
  const codes = localStorage.getItem(BATCH_STATUS_STORAGE_KEY) ?? "";
  const statuses = [...codes].map((code) => STATUS_BY_CODE.get(code));
  if (statuses.some((status) => status === undefined)) {
    throw new Error(t("批量恢复记录无法读取，原记录已保留"));
  }
  const migrated = { ...batch, statuses: statuses as SavedFileStatus[] };
  // 后端校验版本、数量和路径，失败会保留旧记录并由启动流程显示原因。
  await invoke("save_batch", { batch: migrated });
  localStorage.removeItem(BATCH_STORAGE_KEY);
  localStorage.removeItem(BATCH_STATUS_STORAGE_KEY);
  currentBatch = migrated;
  return migrated;
}
