import test from 'node:test';
import assert from 'node:assert/strict';
import { loadModule, realState } from './helpers.mjs';

const t = (key) => key;
const settle = () => new Promise((resolve) => setImmediate(resolve));

function button() {
  return { disabled: false, textContent: '' };
}

// ---- 关闭窗口 ----

function closeFlow({ busy = false, queue = null, confirm = async () => true, draft = async () => true, invoke = async () => {} } = {}) {
  const real = realState();
  const { state } = real;
  if (busy) real.transitionTask({ type: 'start' });
  if (queue) real.occupy({ type: 'batchStart', queue });
  const log = { confirms: 0, invoked: [], closed: 0, statuses: [], locks: 0 };
  const module = loadModule('src/app/closeFlow.ts', {
    '@tauri-apps/api/core': { invoke: async (command) => { log.invoked.push(command); return invoke(command); } },
    '@tauri-apps/api/window': { getCurrentWindow: () => ({ close: async () => { log.closed++; } }) },
    '../i18n': { t },
    './dialogs': { showConfirm: async () => { log.confirms++; return confirm(); } },
    './format': { describeError: (error) => String(error?.message ?? error) },
    './progress': { showTransferStatus: (message, kind) => log.statuses.push([message, kind]) },
    './serverDraft': { resolveServerDraft: draft },
    './state': real,
    './transferView': { syncBusyLock: () => { log.locks++; } },
  });
  return { module, state, log };
}

test('a close that fails while a single transfer is stopping leaves Start usable', async () => {
  // 回归：以前这里无条件置了批量取消标记，而它只由批量队列复位——单文件任务下关闭失败后，
  // 之后每次点「开始」都被静默拒绝，只能重启应用。
  const { module, state, log } = closeFlow({
    busy: true,
    invoke: async () => { throw new Error('Tasks are still stopping'); },
  });
  await module.handleCloseRequest();
  assert.equal(state.appClosing, false);
  assert.equal(state.queueCancelRequested, false, 'the batch flag must never be set without a batch');
  assert.equal(log.closed, 0);
  assert.deepEqual(log.statuses, [['Tasks are still stopping', 'error']]);
});

test('closing during a batch stops the batch before the next file', async () => {
  const { module, state, log } = closeFlow({ busy: true, queue: { items: [] } });
  await module.handleCloseRequest();
  assert.equal(state.queueCancelRequested, true);
  assert.deepEqual(log.invoked, ['prepare_app_close']);
  assert.equal(log.closed, 1);
});

test('an idle app closes without asking; declining the confirmation or the draft prompt changes nothing', async () => {
  const idle = closeFlow();
  await idle.module.handleCloseRequest();
  assert.equal(idle.log.confirms, 0);
  assert.equal(idle.log.closed, 1);

  const declined = closeFlow({ busy: true, confirm: async () => false });
  await declined.module.handleCloseRequest();
  assert.deepEqual(declined.log.invoked, []);
  assert.equal(declined.state.appClosing, false);

  const unsavedDraft = closeFlow({ draft: async () => false });
  await unsavedDraft.module.handleCloseRequest();
  assert.deepEqual(unsavedDraft.log.invoked, []);
  assert.equal(unsavedDraft.log.closed, 0);
});

test('repeated close requests share one confirmation', async () => {
  let release;
  const { module, log } = closeFlow({ busy: true, confirm: () => new Promise((resolve) => { release = resolve; }) });
  const first = module.handleCloseRequest();
  await module.handleCloseRequest();
  release(true);
  await first;
  assert.equal(log.confirms, 1);
  assert.equal(log.closed, 1);
});

// ---- 取消 ----

function cancelFlow({ invoke = async () => {}, ...initial } = {}) {
  const real = realState();
  const { state } = real;
  const { isTransferring = false, commandRunning = false, activeQueue = null, runDirection = 'upload' } = initial;
  state.run.direction = runDirection;
  if (commandRunning) real.transitionTask({ type: 'command' });
  else if (isTransferring) real.transitionTask({ type: 'start' });
  if (activeQueue) real.occupy({ type: 'batchStart', queue: activeQueue });
  const cancelBtn = button();
  const log = { invoked: [], statuses: [], transitions: [] };
  const module = loadModule('src/app/cancelFlow.ts', {
    '@tauri-apps/api/core': { invoke: async (command) => { log.invoked.push(command); return invoke(command); } },
    '../i18n': { t },
    './dom': { cancelBtn },
    './format': { describeError: (error) => String(error?.message ?? error) },
    './progress': { setBadge() {}, setStatus: (message, kind) => log.statuses.push([message, kind ?? 'normal']) },
    './state': { ...real, state, transitionTask: (action) => { log.transitions.push(action); real.transitionTask(action); } },
  }, { console: { warn() {} } });
  return { module, state, cancelBtn, log };
}

test('a rejected cancel does not withdraw the intent to stop a batch', async () => {
  // 回归：当前文件刚好传完时后端会拒绝取消。以前这里清掉了批量的取消标记，
  // 拒绝若先于「完成」事件到达，批量就会接着传下一个文件。
  const { module, state, cancelBtn, log } = cancelFlow({
    isTransferring: true,
    activeQueue: { items: [] },
    invoke: async () => { throw new Error('No upload in progress'); },
  });
  module.requestCancel();
  await settle();
  assert.equal(state.queueCancelRequested, true);
  assert.equal(cancelBtn.disabled, false, 'the button is handed back while the file is still running');
  assert.equal(log.statuses.some(([, kind]) => kind === 'error'), false, 'no error is shown for a batch that will stop anyway');
});

test('a rejected cancel of a single transfer is reported and can be retried', async () => {
  const { module, cancelBtn, log } = cancelFlow({
    isTransferring: true,
    invoke: async () => { throw new Error('No upload in progress'); },
  });
  module.requestCancel();
  await settle();
  assert.deepEqual(log.invoked, ['cancel_upload']);
  assert.deepEqual(log.statuses.at(-1), ['No upload in progress', 'error']);
  assert.equal(cancelBtn.disabled, false);
  // 对象来自被测模块所在的沙箱，原型不同，按内容比较。
  assert.equal(JSON.stringify(log.transitions), JSON.stringify([{ type: 'cancel', requested: true }, { type: 'cancel', requested: false }]));
});

test('between two files of a batch there is nothing to cancel on the backend', async () => {
  const { module, state, log } = cancelFlow({ activeQueue: { items: [] } });
  module.requestCancel();
  await settle();
  assert.equal(state.queueCancelRequested, true);
  assert.deepEqual(log.invoked, []);
});

test('the direction decides which transfer is cancelled; a running command is stopped instead', async () => {
  const download = cancelFlow({ isTransferring: true, runDirection: 'download' });
  download.module.requestCancel();
  await settle();
  assert.deepEqual(download.log.invoked, ['cancel_download']);

  const command = cancelFlow({ commandRunning: true, isTransferring: true });
  command.module.requestCancel();
  await settle();
  assert.deepEqual(command.log.invoked, ['cancel_remote_command']);

  const idle = cancelFlow();
  idle.module.requestCancel();
  await settle();
  assert.deepEqual(idle.log.invoked, []);
});
