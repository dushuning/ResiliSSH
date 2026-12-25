import { t } from '../i18n';
import { activateModal, deactivateModal } from './modalFocus';

const pending = new Map<string, Promise<string | null>>();
/** 临时凭据只返回给发起连接的调用者，不写入钥匙串、磁盘或日志。并发请求共用一个输入框。 */
export function requestTemporaryPassword(endpoint: string): Promise<string | null> {
  const existing = pending.get(endpoint);
  if (existing) return existing;
  const promise = new Promise<string | null>((resolve) => {
    const overlay = document.createElement("div");
    overlay.className = 'modal-overlay is-visible temporary-secret';
    const dialog = document.createElement("form");
    dialog.className = 'modal';
    dialog.setAttribute('role', 'dialog');
    dialog.setAttribute('aria-modal', 'true');
    dialog.setAttribute('aria-labelledby', 'temporarySecretTitle');
    const title = document.createElement("h2");
    title.id = 'temporarySecretTitle';
    title.className = 'modal-title';
    title.textContent = t("临时连接凭据");
    const description = document.createElement("p");
    description.className = 'modal-body';
    description.textContent = t("为 {endpoint} 输入密码，仅用于本次运行，不会自动保存。", { endpoint });
    const input = document.createElement("input");
    input.type = 'password';
    input.autocomplete = 'off';
    input.required = true;
    input.setAttribute('aria-label', t("密码"));
    const actions = document.createElement("div");
    actions.className = 'modal-actions';
    const cancel = document.createElement("button");
    cancel.type = 'button'; cancel.className = 'btn btn-secondary'; cancel.textContent = t("取消");
    const submit = document.createElement("button");
    submit.type = 'submit'; submit.className = 'btn btn-primary'; submit.textContent = t("继续");
    const finish = (value: string | null) => {
      input.value = '';
      deactivateModal(overlay);
      overlay.remove();
      resolve(value);
    };
    cancel.addEventListener('click', () => finish(null));
    dialog.addEventListener('submit', (event) => { event.preventDefault(); if (input.value) finish(input.value); });
    overlay.addEventListener('keydown', (event) => {
      if (event.key === 'Escape') { event.preventDefault(); event.stopPropagation(); finish(null); }
    });
    actions.append(cancel, submit); dialog.append(title, description, input, actions); overlay.append(dialog);
    document.body.append(overlay); activateModal(overlay, input);
  });
  pending.set(endpoint, promise);
  void promise.finally(() => pending.delete(endpoint));
  return promise;
}
