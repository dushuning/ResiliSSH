import type { LocalEntry } from "./types";

/** 排除按完整来源路径匹配，不能按文件名过滤，否则不同目录的同名文件会一起消失。 */
export function excludeSelectionEntries(entries: LocalEntry[], excluded: readonly string[]): LocalEntry[] {
  const removed = new Set(excluded);
  return entries.filter((entry) => !removed.has(entry.path));
}

/** 移除只改变本次清单，保留其余文件的相对目录与未知大小；原始根目录用于历史重新扫描。 */
export function withoutSelectionPath(paths: string[], directories: Map<string, string>, sizes: Map<string, number>, excluded: Set<string>, path: string) {
  if (!paths.includes(path)) return null;
  const remaining = paths.filter((value) => value !== path);
  const kept = new Set(remaining);
  return {
    paths: remaining,
    directories: new Map([...directories].filter(([key]) => kept.has(key))),
    sizes: new Map([...sizes].filter(([key]) => kept.has(key))),
    excluded: new Set([...excluded, path]),
  };
}
