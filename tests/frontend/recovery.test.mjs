import test from "node:test";
import assert from "node:assert/strict";
import { loadModule, memoryStorage, banner } from "./helpers.mjs";

const batch = { version: 1, direction: "upload", server: { profileId: "one", host: "localhost", port: 22, username: "test" }, baseDir: "/data/", roots: ["/tmp/a"], postCommand: "", reliable: true, files: [{ path: "/tmp/a", rel_dir: "", size: 1 }], completedBefore: 0 };

function fixture(legacy = {}) {
  const localStorage = memoryStorage(legacy);
  const status = banner();
  const backend = { record: null, failSave: false, failClear: false, writes: [] };
  const invoke = async (command, args) => {
    if (command === "load_batch") return backend.record;
    if (command === "save_batch") {
      if (backend.failSave) throw new Error("disk full");
      backend.record = JSON.parse(JSON.stringify(args.batch));
      backend.writes.push(backend.record);
    }
    if (command === "clear_batch") {
      if (backend.failClear) throw new Error("permission denied");
      backend.record = null;
    }
  };
  const api = loadModule("src/app/savedBatch.ts", { "@tauri-apps/api/core": { invoke }, "../i18n": { t: (s) => s } }, { localStorage, document: { querySelector: () => status } });
  return { api, backend, localStorage, status };
}

test("batch descriptions and statuses are saved together and recover after restart", async () => {
  const { api, backend, status } = fixture();
  assert.equal(await api.saveBatch(batch, ["pending"]), true);
  assert.equal(await api.saveBatchStatuses(["done"]), true);
  assert.equal(backend.writes.length, 2);
  for (const record of backend.writes) assert.equal(record.files.length, record.statuses.length);
  assert.equal((await api.loadSavedBatch()).statuses[0], "done");
  assert.equal(status.classList.contains("recovery-warning"), false);
});

test("failed progress persistence is visible and cannot leave an old batch presented as current", async () => {
  const { api, backend, status } = fixture();
  await api.saveBatch(batch, ["pending"]);
  backend.failSave = true;
  assert.equal(await api.saveBatchStatuses(["done"]), false);
  assert.equal(backend.record, null);
  assert.equal(status.classList.contains("recovery-warning"), true);
  assert.equal(status.classList.contains("hidden"), false);
});

test("legacy recovery is removed only after an atomic migration succeeds", async () => {
  const { api, backend, localStorage } = fixture({ "resiliss-batch": JSON.stringify(batch), "resiliss-batch-status": "p" });
  backend.failSave = true;
  await assert.rejects(api.loadSavedBatch(), /disk full/);
  assert.ok(localStorage.getItem("resiliss-batch"));
  backend.failSave = false;
  assert.equal((await api.loadSavedBatch()).statuses[0], "pending");
  assert.equal(localStorage.getItem("resiliss-batch"), null);
});

test("failure to remove a stale batch remains visible", async () => {
  const { api, backend, status } = fixture();
  await api.saveBatch(batch, ["pending"]);
  backend.failClear = true;
  assert.equal(await api.clearSavedBatch(), false);
  assert.ok(backend.record);
  assert.equal(status.classList.contains("recovery-warning"), true);
});

test("batch progress updates and reload preserve removed-file exclusions", async () => {
  const { api, backend } = fixture();
  const edited = { ...batch, roots: ['/tmp/root'], excluded: ['/tmp/root/removed'], files: [{ path: '/tmp/root/kept', rel_dir: 'root', size: 1 }] };
  assert.equal(await api.saveBatch(edited, ['pending']), true);
  assert.equal(await api.saveBatchStatuses(['failed']), true);
  const restored = await api.loadSavedBatch();
  assert.deepEqual(restored.excluded, edited.excluded);
  assert.equal(restored.files[0].rel_dir, 'root');
  assert.equal(backend.record.files.length, 1);
});
