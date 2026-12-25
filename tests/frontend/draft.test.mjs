import test from "node:test";
import assert from "node:assert/strict";
import { loadModule, banner } from "./helpers.mjs";

function fixture(choice) {
  const names = ["profileNameInput", "hostInput", "portInput", "usernameInput", "authTypeSelect", "jumpProfileSelect", "keyPathInput", "passwordInput", "keyPassphraseInput", "profileSelect"];
  const fields = Object.fromEntries(names.map((name) => [name, { value: name }]));
  fields.rememberSecretsInput = { checked: true };
  let confirmations = 0;
  const api = loadModule("src/app/serverDraft.ts", {
    "../i18n": { t: (s) => s }, "./dialogs": { showConfirmChoice: async () => { confirmations++; return choice; } }, "./dom": fields,
    "./connection": { updateAuthFields() {} }, "./probe": { clearLastProbe() {} },
  }, { document: { querySelector: () => banner() } });
  api.rememberServerDraft();
  return { api, fields, confirmations: () => confirmations };
}

test("dismissing a dirty navigation keeps the draft and the current page", async () => {
  const { api, fields } = fixture("dismissed");
  fields.hostInput.value = "changed.example";
  assert.equal(await api.resolveServerDraft(), false);
  assert.equal(fields.hostInput.value, "changed.example");
  assert.equal(api.hasServerDraft(), true);
});

test("discard restores the original target, credentials and profile identity", async () => {
  const { api, fields } = fixture("cancel");
  fields.hostInput.value = "changed.example";
  fields.passwordInput.value = "changed-secret";
  fields.profileSelect.value = "another";
  fields.rememberSecretsInput.checked = false;
  assert.equal(await api.resolveServerDraft(), true);
  assert.equal(fields.hostInput.value, "hostInput");
  assert.equal(fields.passwordInput.value, "passwordInput");
  assert.equal(fields.profileSelect.value, "profileSelect");
  assert.equal(fields.rememberSecretsInput.checked, true);
});

test("failed saves retain edits and repeated navigation shares one prompt", async () => {
  const { api, fields, confirmations } = fixture("ok");
  fields.hostInput.value = "changed.example";
  api.configureServerDraftSave(async () => false);
  const first = api.resolveServerDraft();
  const second = api.resolveServerDraft();
  assert.equal(first, second);
  assert.equal(await first, false);
  assert.equal(confirmations(), 1);
  assert.equal(api.hasServerDraft(), true);
});
