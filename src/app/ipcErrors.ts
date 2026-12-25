import type { TransferFailure } from "./types";

/** Tauri 拒绝值是普通对象而非 Error；校验字段后才用于语义提示，并兼容旧字符串。 */
export function commandFailureOf(error: unknown): TransferFailure | undefined {
  if (!error || typeof error !== "object") return undefined;
  const value = error as Record<string, unknown>;
  if (typeof value.message !== "string" || typeof value.code !== "string"
    || typeof value.retryable !== "boolean" || typeof value.action !== "string") return undefined;
  return { code: value.code, retryable: value.retryable, action: value.action };
}

/** 所有调用者都能读到后端 message，不把结构化拒绝显示成 [object Object]。 */
export function commandErrorMessage(error: unknown): string {
  if (error instanceof Error) return error.message;
  if (error && typeof error === "object" && "message" in error && typeof error.message === "string") return error.message;
  return String(error);
}
