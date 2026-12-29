/** symbol 仅传入内置 SVG 图标，用户内容通过 textContent 写入。 */
export function createEmptyState(symbol: string) {
  const empty = document.createElement("div");
  empty.className = "empty-state";
  const icon = document.createElement("span");
  icon.className = "empty-state-icon";
  icon.innerHTML = symbol;
  const title = document.createElement("div");
  title.className = "empty-state-title";
  const detail = document.createElement("div");
  detail.className = "empty-state-detail";
  empty.append(icon, title, detail);
  return { empty, title, detail };
}
