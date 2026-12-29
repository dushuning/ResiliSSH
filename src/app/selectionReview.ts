// 待传清单仅展示已选择数据，不重新扫描目录，以免预览与实际传输集合不一致。
import { t } from "../i18n";
import { selectionRows } from "./selectionModel";
import { localPathInput } from "./dom";
import { formatBytes } from "./format";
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

/** 限制一次创建的 DOM 数量；搜索仍覆盖全部文件，不只搜索当前页。 */
export function renderSelectionReview(reset = false) {
  const panel = document.querySelector<HTMLDetailsElement>("#selectionReview")!;
  const download = state.transferDirection === "download";
  const { paths, relDirs: directories, sizes } = state.selection[download ? "download" : "upload"];
  panel.classList.toggle("hidden", paths.length === 0);
  if (reset || paths !== previousPaths) visibleLimit = REVIEW_PAGE_SIZE;
  previousPaths = paths;
  const insensitive = state.ui.caseInsensitiveDirectory === localPathInput.value;
  const rows = selectionRows(paths, directories, sizes, !download ? "remote" : insensitive ? "insensitive" : "sensitive");
  const conflicts = rows.filter((row) => row.conflict);
  const title = document.querySelector("#selectionReviewTitle")!;
  title.textContent = t("待传清单 · {count} 个文件", { count: rows.length })
    + (conflicts.length ? t(" · {count} 项冲突", { count: conflicts.length }) : "");
  title.classList.toggle("has-conflicts", conflicts.length > 0);
  const warning = document.querySelector<HTMLElement>("#selectionConflict")!;
  warning.classList.toggle("hidden", conflicts.length === 0);
  warning.textContent = t("目标路径冲突。请移除重名文件，或检查文件名与目录名是否相同。");
  const query = document.querySelector<HTMLInputElement>("#selectionSearch")!.value;
  // 冲突置顶仅改变预览顺序，清空搜索后无需翻页即可处理。
  const ordered = conflicts.length ? conflicts.concat(rows.filter((row) => !row.conflict)) : rows;
  const filtered = ordered.filter((row) => matchesSearch(query, [row.path, row.relative]));
  const list = document.querySelector("#selectionRows")!;
  list.replaceChildren(...filtered.slice(0, visibleLimit).map((row, index) => {
    const item = document.createElement("li");
    const name = document.createElement("strong");
    name.textContent = row.relative;
    const source = document.createElement("span");
    source.textContent = row.path;
    const meta = document.createElement("span");
    meta.className = "selection-meta";
    meta.textContent = row.conflict ? t("路径冲突") : row.size === undefined ? t("大小待检查") : formatBytes(row.size);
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

/** 提交时让被搜索或分页隐藏的冲突重新可见。 */
export function revealSelectionConflicts() {
  const panel = document.querySelector<HTMLDetailsElement>("#selectionReview")!;
  document.querySelector<HTMLInputElement>("#selectionSearch")!.value = "";
  renderSelectionReview(true);
  panel.open = true;
  document.querySelector<HTMLElement>("#selectionReviewTitle")!.focus();
  panel.scrollIntoView({ block: "start" });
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
