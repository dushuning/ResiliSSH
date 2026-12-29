import test from 'node:test';
import assert from 'node:assert/strict';
import { loadModule, realState } from './helpers.mjs';

test('receipt uses the completed transfer snapshot even if its source changes', () => {
  const { state } = realState();
  const endpoint = { username: 'user', host: 'original', port: 22 };
  const { recordReceipt, buildReceiptText } = loadModule('src/app/receipt.ts', {
    '../i18n': { t: (key, args) => key.replace(/{([a-zA-Z]+)}/g, (_, k) => args[k]) },
    '../ui/activityLog': {}, '@tauri-apps/plugin-dialog': {},
    '@tauri-apps/api/core': { invoke: () => assert.fail('must not re-read local files') },
    './connection': { connectionPayload: () => endpoint }, './constants': {}, './dom': {},
    './format': { LABEL_SEPARATOR: ': ', formatBytes: String, formatDuration: String },
    './progress': {}, './state': { state },
  });
  const files = [
    { local: '/a', remote: '/dest/a', size: 0, verification: 'whole', sha256: 'a'.repeat(64) },
    { local: '/b', remote: '/dest/b', size: 42, verification: 'chunks' },
  ];
  recordReceipt('upload', files, { elapsedMs: 12, retries: 0 });
  const receipt = state.run.lastReceipt;
  const original = buildReceiptText(receipt);
  files[0].size = 100;
  files[0].sha256 = 'b'.repeat(64);
  endpoint.host = 'changed';
  assert.equal(buildReceiptText(receipt), original);
  assert.match(original, /user@original:22/);
  assert.match(original, /0 B/);
  assert.match(original, /whole\n  SHA-256: a{64}/);
  assert.match(original, /chunks\n  SHA-256: 未记录整文件摘要/);
});
