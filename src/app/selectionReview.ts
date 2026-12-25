// 待传清单仅展示已选择数据，不重新扫描目录，以免预览与实际传输集合不一致。
import { t } from "../i18n";
import { fileNameOf, formatBytes } from "./format";
import { isBusy, state } from "./state";

const REVIEW_PAGE_SIZE = 100;
let visibleLimit = REVIEW_PAGE_SIZE;
let removeSelection: (path: string) => boolean = () => false;
let previousPaths: string[] | null = null;

/** 多关键词同时匹配，让名称、主机、用户名和路径能用同一种搜索规则。 */
export function matchesSearch(query: string, values: string[]): boolean {
  const text = values.join(" ").toLocaleLowerCase();
  return query.trim().toLocaleLowerCase().split(/\s+/u).every((word) => text.includes(word));
}

/** 按实际相对目标分组，发现不同来源会写入同一个目标的批量选择。 */
export function selectionRows(paths: string[], directories: Map<string, string>, sizes: Map<string, number>) {
  const rows = paths.map((path) => ({
    path,
    relative: [directories.get(path), fileNameOf(path)].filter(Boolean).join("/"),
    size: sizes.get(path),
    conflict: false,
  }));
  const counts = new Map<string, number>();
  rows.forEach((row) => counts.set(row.relative, (counts.get(row.relative) ?? 0) + 1));
  rows.forEach((row) => { row.conflict = counts.get(row.relative)! > 1; });
  return rows;
}

/** 限制一次创建的 DOM 数量；搜索仍覆盖全部文件，不只搜索当前页。 */
export function renderSelectionReview(reset = false) {
  const panel = document.querySelector<HTMLDetailsElement>("#selectionReview")!;
  const download = state.transferDirection === "download";
  const paths = download ? state.selectedDownloads : state.selectedUploads;
  const directories = download ? state.downloadRelDirs : state.uploadRelDirs;
  const sizes = download ? state.downloadSizes : state.uploadSizes;
  panel.classList.toggle("hidden", paths.length === 0);
  if (reset || paths !== previousPaths) visibleLimit = REVIEW_PAGE_SIZE;
  previousPaths = paths;
  const rows = selectionRows(paths, directories, sizes);
  document.querySelector("#selectionReviewTitle")!.textContent = t("待传清单 · {count} 个文件", { count: rows.length });
  const warning = document.querySelector<HTMLElement>("#selectionConflict")!;
  warning.classList.toggle("hidden", !rows.some((row) => row.conflict));
  warning.textContent = t("存在同名目标，后传的文件可能替换先传的文件。请更换选择或调整目录结构。");
  const query = document.querySelector<HTMLInputElement>("#selectionSearch")!.value;
  const filtered = rows.filter((row) => matchesSearch(query, [row.path, row.relative]));
  const list = document.querySelector("#selectionRows")!;
  list.replaceChildren(...filtered.slice(0, visibleLimit).map((row, index) => {
    const item = document.createElement("li");
    const name = document.createElement("strong");
    name.textContent = row.relative;
    const source = document.createElement("span");
    source.textContent = row.path;
    const meta = document.createElement("span");
    meta.className = "selection-meta";
    meta.textContent = row.conflict ? t("目标重名") : row.size === undefined ? t("大小待检查") : formatBytes(row.size);
    item.classList.toggle("selection-conflict", row.conflict);
    const remove = document.createElement("button");
    remove.type = "button";
    remove.className = "btn btn-plain btn-small selection-remove";
    remove.textContent = t("移除");
    remove.setAttribute("aria-label", t("从清单移除 {path}", { path: row.relative }));
    remove.disabled = isBusy();
    remove.addEventListener("click", () => {
      if (!removeSelection(row.path)) return;
      const buttons = list.querySelectorAll<HTMLButtonElement>(".selection-remove");
      // 重绘后保留键盘位置；移除最后一项则回到来源选择入口。
      const target = buttons[Math.min(index, buttons.length - 1)]
        ?? document.querySelector<HTMLElement>(!panel.classList.contains("hidden") ? "#selectionSearch" : download ? "#browseRemoteBtn" : "#pickFileBtn");
      target?.focus();
    });
    item.append(name, source, meta, remove);
    return item;
  }));
  document.querySelector("#selectionReviewCount")!.textContent = filtered.length === 0
    ? t("没有匹配的文件")
    : t("显示 {shown} / {total} 个文件", { shown: Math.min(visibleLimit, filtered.length), total: filtered.length });
  document.querySelector("#selectionShowMore")!.classList.toggle("hidden", filtered.length <= visibleLimit);
}

/** 清单搜索与分页只改变展示，不改变用户选择或传输顺序。 */
export function setupSelectionReview(onRemove: (path: string) => boolean) {
  removeSelection = onRemove;
  document.querySelector("#selectionSearch")!.addEventListener("input", () => renderSelectionReview(true));
  document.querySelector("#selectionShowMore")!.addEventListener("click", () => {
    visibleLimit += REVIEW_PAGE_SIZE;
    renderSelectionReview();
  });
}
