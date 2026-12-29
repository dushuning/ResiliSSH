import test from 'node:test';
import assert from 'node:assert/strict';
import { loadModule, memoryStorage, banner } from './helpers.mjs';

// Lightweight DOM boundary: exercise actual browser controller and async ownership.
function element() {
  return { ...banner(), value: '', checked: false, children: [], handlers: {}, dataset: {},
    append(...items) { this.children.push(...items); }, appendChild(item) { this.children.push(item); },
    replaceChildren() { this.children = []; }, setAttribute() {}, focus() {},
    addEventListener(name, fn) { this.handlers[name] = fn; },
  };
}
function setup({ expand = async () => ({ entries: [] }), confirm = async () => true, invoke = async () => listing, prepare = async () => {}, isBusy = () => false } = {}) {
  const dom = new Proxy({}, { get(target, name) { return target[name] ??= element(); } });
  const state = { ui: { remoteBrowseGeneration: 0, remoteBrowse: null } };
  const selected = [];
  const module = loadModule('src/app/remoteBrowse.ts', {
    '../ui/modalFocus': { activateModal() {}, deactivateModal() {} },
    './listFilters': { remoteBreadcrumbs: () => [] },
    './dialogs': { showConfirm: confirm }, '../i18n': { t: (s) => s },
    '../ui/icons': { icons: {} }, '@tauri-apps/api/core': { invoke },
    './connection': { prepareConnection: prepare, connectionPayload: () => ({}) },
    './constants': { CONFIRM_ANIM_MS: 0 }, './dom': dom,
    './format': { describeError: String, formatBytes: String },
    './paths': { expandRemotePaths: expand, setSelectedDownloads: (...args) => selected.push(args), reportExpansionWarnings() {} },
    './probe': {}, './progress': {}, './state': { state, isBusy },
    './transferView': { isDownloadMode: () => true },
  }, { localStorage: memoryStorage(), document: { createElement: element, querySelector: () => null }, window: { setTimeout() {} } });
  return { module, dom, state, selected };
}
const listing = { path: '/data', parent: '/', entries: [
  { path: '/data/a', name: 'a', size: 1, is_dir: false },
  { path: '/data/.hidden', name: '.hidden', size: 2, is_dir: false },
  { path: '/data/folder', name: 'folder', size: 0, is_dir: true },
] };

test('refresh and hidden toggle retain picks; disappeared and changed entries are removed', () => {
  const { module: m, dom } = setup();
  m.renderRemoteBrowseListing(listing);
  m.remoteBrowsePicked.set('/data/.hidden', false);
  m.remoteBrowsePicked.set('/data/folder', true);
  dom.remoteBrowseShowHidden.handlers.change();
  assert.equal(m.remoteBrowsePicked.size, 2);
  m.renderRemoteBrowseListing({ ...listing, entries: [listing.entries[1], { ...listing.entries[2], is_dir: false }] });
  assert.deepEqual([...m.remoteBrowsePicked.keys()], ['/data/.hidden']);
  m.renderRemoteBrowseListing({ path: '/other', entries: [] });
  assert.equal(m.remoteBrowsePicked.size, 0);
});

test('declining navigation preserves directory and selection without requesting listing', async () => {
  let calls = 0;
  const { module: m, state } = setup({ confirm: async () => false, invoke: async () => { calls++; } });
  m.renderRemoteBrowseListing(listing);
  m.remoteBrowsePicked.set('/data/a', false);
  await m.loadRemoteBrowseDir('/other');
  assert.equal(calls, 0);
  assert.equal(state.ui.remoteBrowse.path, '/data');
  assert.equal(m.remoteBrowsePicked.size, 1);
});

test('closing during recursive expansion ignores late results and restores controls', async () => {
  let resolve;
  const { module: m, dom, selected } = setup({ expand: () => new Promise((r) => { resolve = r; }) });
  m.renderRemoteBrowseListing(listing);
  m.remoteBrowsePicked.set('/data/folder', true);
  const pending = m.applyRemoteDownloadPicks(['/data/folder']);
  assert.equal(dom.remoteBrowseRefreshBtn.disabled, true);
  assert.equal(dom.remoteBrowseList.inert, true);
  m.closeRemoteBrowseOverlay();
  resolve({ entries: [{ path: '/data/folder/file', rel_dir: 'folder', size: 1 }] });
  await pending;
  assert.equal(selected.length, 0);
  assert.equal(dom.remoteBrowseRefreshBtn.disabled, false);
  assert.equal(dom.remoteBrowseList.inert, false);
});

test('late expansion cannot unlock a newer listing request', async () => {
  let finishExpand, finishList;
  const { module: m, dom } = setup({
    expand: () => new Promise((r) => { finishExpand = r; }),
    invoke: () => new Promise((r) => { finishList = r; }),
  });
  m.renderRemoteBrowseListing(listing);
  m.remoteBrowsePicked.set('/data/folder', true);
  const expansion = m.applyRemoteDownloadPicks(['/data/folder']);
  m.closeRemoteBrowseOverlay();
  const loading = m.loadRemoteBrowseDir('/data');
  await Promise.resolve();
  finishExpand({ entries: [] });
  await expansion;
  assert.equal(dom.remoteBrowseRefreshBtn.disabled, true);
  finishList(listing);
  await loading;
  assert.equal(dom.remoteBrowseRefreshBtn.disabled, false);
});

test('dialog does not open over a transfer that started while the connection was being prepared', async () => {
  let busy = false;
  let listings = 0;
  const { module: m } = setup({
    isBusy: () => busy,
    // 准备连接（钥匙串、主机指纹）期间用户按了开始。
    prepare: async () => { busy = true; },
    invoke: async () => { listings++; return listing; },
  });
  await m.openRemoteBrowseDialog();
  assert.equal(listings, 0);
});

test('a second click while the dialog is still opening does not prepare the connection twice', async () => {
  let prepares = 0;
  let busy = false;
  let release;
  const { module: m } = setup({
    isBusy: () => busy,
    prepare: () => { prepares++; return new Promise((resolve) => { release = resolve; }); },
  });
  const first = m.openRemoteBrowseDialog();
  await m.openRemoteBrowseDialog();
  // 只验证重入闸门：放行后让它在打开对话框之前返回，不必模拟整套对话框 DOM。
  busy = true;
  release();
  await first;
  assert.equal(prepares, 1);
});
