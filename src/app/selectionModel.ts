import { fileNameOf } from "./format";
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

export class SelectionConflictError extends Error {}

/** 按实际相对目标分组，发现不同来源会写入同一个目标的批量选择。 */
export function selectionRows(
  paths: string[], directories: Map<string, string>, sizes: Map<string, number>,
  policy: "remote" | "sensitive" | "insensitive" = "remote",
) {
  // 仅比较键规范化，传输路径和展示始终保留原始拼写。
  const key = (path: string) => {
    if (policy === "remote") return path;
    const normalized = path.normalize("NFC");
    return policy === "insensitive" ? normalized.toLowerCase() : normalized;
  };
  const rows = paths.map((path) => ({
    path,
    relative: [directories.get(path), fileNameOf(path)].filter(Boolean).join("/"),
    size: sizes.get(path),
    conflict: false,
  }));
  // 文件不能同时作为另一个目标的父目录。逐级查找，避免对大批次做两两比较。
  const files = new Map<string, typeof rows[number]>();
  for (const row of rows) {
    const name = key(row.relative);
    const other = files.get(name);
    if (other) other.conflict = row.conflict = true;
    files.set(name, row);
  }
  for (const row of rows) {
    const name = key(row.relative);
    for (let i = name.indexOf("/"); i >= 0; i = name.indexOf("/", i + 1)) {
      const parent = files.get(name.slice(0, i));
      if (parent) parent.conflict = row.conflict = true;
    }
  }
  return rows;
}
