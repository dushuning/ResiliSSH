// 共用模态焦点栈：远端浏览上再弹确认框时，背景与下层弹窗都不能接收键盘操作。
const FOCUSABLE = 'button:not(:disabled), input:not(:disabled), select:not(:disabled), textarea:not(:disabled), a[href], [tabindex]:not([tabindex="-1"])';
const stack: { overlay: HTMLElement; previous: HTMLElement | null; initial: HTMLElement }[] = [];

function candidates(overlay: HTMLElement): HTMLElement[] {
  return [...overlay.querySelectorAll<HTMLElement>(FOCUSABLE)].filter((element) => element.getClientRects().length > 0 && !element.closest("[inert]"));
}

/** 背景用 inert 同时限制指针、键盘和辅助技术，而不只画一层遮罩。 */
function syncModalBackground() {
  const top = stack[stack.length - 1]?.overlay;
  const shell = document.querySelector<HTMLElement>(".app-shell");
  if (shell) shell.inert = Boolean(top);
  document.querySelectorAll<HTMLElement>(".modal-overlay").forEach((overlay) => { overlay.inert = Boolean(top && top !== overlay); });
}

export function activateModal(overlay: HTMLElement, initial: HTMLElement) {
  if (!stack.some((entry) => entry.overlay === overlay)) {
    stack.push({ overlay, initial, previous: document.activeElement instanceof HTMLElement ? document.activeElement : null });
  }
  syncModalBackground();
  initial.focus();
}

/** 上层关闭后回到它的触发控件；不把焦点交给已经隐藏或卸载的元素。 */
export function deactivateModal(overlay: HTMLElement) {
  const index = stack.findIndex((entry) => entry.overlay === overlay);
  if (index < 0) return;
  const wasTop = index === stack.length - 1;
  const [entry] = stack.splice(index, 1);
  syncModalBackground();
  if (!wasTop) return;
  const previous = entry.previous;
  if (previous?.isConnected && previous.getClientRects().length && !previous.closest("[inert]")) previous.focus();
  else stack[stack.length - 1]?.initial.focus();
}

document.addEventListener("keydown", (event) => {
  const top = stack[stack.length - 1];
  if (!top || event.key !== "Tab") return;
  const elements = candidates(top.overlay);
  const first = elements[0];
  const last = elements[elements.length - 1];
  if (!first || !last) { event.preventDefault(); return; }
  if (event.shiftKey && (document.activeElement === first || !top.overlay.contains(document.activeElement))) {
    event.preventDefault(); last.focus();
  } else if (!event.shiftKey && (document.activeElement === last || !top.overlay.contains(document.activeElement))) {
    event.preventDefault(); first.focus();
  }
}, true);
