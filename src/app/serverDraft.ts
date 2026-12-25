// 编辑草稿只有保存或明确放弃后才能离开，避免表单里的临时地址悄悄变成传输目标。
import { t } from "../i18n";
import { showConfirmChoice } from "./dialogs";
import { authTypeSelect, hostInput, jumpProfileSelect, keyPassphraseInput, keyPathInput, passwordInput, portInput, profileNameInput, profileSelect, rememberSecretsInput, usernameInput } from "./dom";
import { updateAuthFields } from "./connection";
import { clearLastProbe } from "./probe";

const fields = [profileNameInput, hostInput, portInput, usernameInput, authTypeSelect, jumpProfileSelect, keyPathInput, passwordInput, keyPassphraseInput];
let baseline: { values: string[]; remember: boolean; id: string } | null = null;
let saveDraft: () => Promise<boolean> = async () => false;
let pending: Promise<boolean> | null = null;

/** 主入口注入保存动作，让导航守卫不依赖 main.ts 的事件注册副作用。 */
export function configureServerDraftSave(save: () => Promise<boolean>) { saveDraft = save; }

/** 仅在加载配置/保存成功后更新基线，不把用户输入自动当成已保存。 */
export function rememberServerDraft() {
  baseline = { values: fields.map((field) => field.value), remember: rememberSecretsInput.checked, id: profileSelect.value };
  updateDraftIndicator();
}

export function serverDraftProfileId(): string { return baseline?.id ?? ""; }

export function hasServerDraft(): boolean {
  return baseline !== null && (fields.some((field, index) => field.value !== baseline!.values[index]) || rememberSecretsInput.checked !== baseline.remember);
}

/** 可见标记解释为何稍后需要保存，避免误把未保存的名称/地址看成既有配置。 */
export function updateDraftIndicator() {
  const indicator = document.querySelector<HTMLElement>("#serverDraftStatus");
  if (indicator) {
    indicator.classList.toggle("hidden", !hasServerDraft());
    indicator.textContent = t("有未保存的修改");
  }
}

/** 只恢复本次编辑的基线，不读钥匙串或触发网络连接。 */
function discardDraft() {
  if (!baseline) return;
  fields.forEach((field, index) => { field.value = baseline!.values[index]; });
  rememberSecretsInput.checked = baseline.remember;
  profileSelect.value = baseline.id;
  clearLastProbe();
  updateAuthFields();
  updateDraftIndicator();
}

/** 多次点击导航共用同一次确认，Esc 保持原页，明确“放弃”才丢草稿。 */
export function resolveServerDraft(): Promise<boolean> {
  if (!hasServerDraft()) return Promise.resolve(true);
  if (pending) return pending;
  pending = (async () => {
    const choice = await showConfirmChoice(t("有未保存的修改"), t("保存服务器修改后继续，或放弃本次修改。按 Esc 可留在当前页面。"), {
      ok: t("保存并继续"), cancel: t("放弃修改"),
    });
    if (choice === "dismissed") return false;
    if (choice === "cancel") { discardDraft(); return true; }
    return saveDraft();
  })().finally(() => { pending = null; });
  return pending;
}
