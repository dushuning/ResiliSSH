import test from 'node:test';
import assert from 'node:assert/strict';
import { inert, input, loadModule, loose, realState } from './helpers.mjs';

const t = (key, params) => (params ? `${key} ${JSON.stringify(params)}` : key);
const plain = (value) => JSON.parse(JSON.stringify(value));
const globals = { document: inert(), window: inert(), setTimeout, clearTimeout, console: { info() {}, warn() {}, error() {} } };

// ---- 启动单个文件（transfer.ts） ----

function startPath({ probe, invoke = async () => {}, duringProbe = () => {}, force = false } = {}) {
  const real = realState();
  const dom = loose({
    localPathInput: input('/local/app.tar'),
    remotePathInput: input('/srv/app.tar'),
    forceOverwriteInput: input('', force),
    postCommandInput: input('  systemctl restart app '),
  });
  const log = { invoked: [], probed: [], confirms: [], retired: [] };
  const module = loadModule('src/app/transfer.ts', {
    './transferView': loose({ isDownloadMode: () => false, isReliableMode: () => true }),
    './result': loose(), './selectionRequest': loose(), '../i18n': { t }, '../ui/icons': loose(),
    '@tauri-apps/api/path': loose(), './backendText': loose(), './command': loose(), './constants': loose(),
    './format': loose(), './history': loose(), './paths': loose(), './progress': loose(), './dock': loose(),
    './remoteBrowse': loose(), './savedBatch': loose(), './dom': dom,
    '@tauri-apps/api/core': { invoke: async (command, args) => { log.invoked.push([command, plain(args)]); return invoke(command); } },
    './connection': loose({ connectionPayload: () => ({ host: 'h' }) }),
    './settings': { readParallelConnections: () => 4 },
    './state': real,
    './taskEvents': { beginTransferAttempt: () => 'task-1', taskEvents: { retire: (id) => log.retired.push(id ?? 'current') } },
    './probe': loose({
      probeRemoteUpload: async (local, remote) => { log.probed.push([local, remote]); await duringProbe({ real, dom }); return probe; },
      confirmUploadAction: async (_probe, forced) => { log.confirms.push(forced); return true; },
    }),
  }, globals);
  return { module, real, dom, log };
}

const newFile = { action: 'new', resolved_remote_path: '/srv/app.tar', message: '' };

test('the start request carries what was probed, not what the form says afterwards', async () => {
  // 预检要等网络；这期间输入框即使被改了（批量里会被换成下一个文件），发给后端的仍是检查过的那一组。
  const { module, real, log } = startPath({
    probe: newFile,
    duringProbe: ({ dom }) => { dom.localPathInput.value = '/local/other.tar'; dom.remotePathInput.value = '/srv/other.tar'; dom.forceOverwriteInput.checked = true; },
  });
  assert.equal(await module.startOneUpload(), 'started');
  assert.deepEqual(log.probed, [['/local/app.tar', '/srv/app.tar']]);
  assert.deepEqual(log.invoked, [['start_upload', { request: {
    host: 'h', local_path: '/local/app.tar', remote_path: '/srv/app.tar', strict_chunk_verify: true,
    force_overwrite: false, connections: 4, in_batch: false, task_id: 'task-1',
  } }]]);
  assert.equal(real.state.run.localPath, '/local/app.tar');
  assert.equal(real.state.run.postCommand, 'systemctl restart app');
  assert.equal(real.state.isTransferring, true);
});

test('an identical file is skipped unless the user asked to start over', async () => {
  const identical = { ...newFile, action: 'identical' };
  const skipped = startPath({ probe: identical });
  assert.equal(await skipped.module.startOneUpload(), 'identical');
  assert.deepEqual(skipped.log.invoked, []);
  assert.equal(skipped.real.isBusy(), false);

  const forced = startPath({ probe: identical, force: true });
  assert.equal(await forced.module.startOneUpload(), 'started');
  assert.equal(forced.log.invoked[0][1].request.force_overwrite, true);
  assert.deepEqual(forced.log.confirms, [true]);
});

test('a batch cancelled or an app closed during the probe starts nothing', async () => {
  const cancelled = startPath({ probe: newFile, duringProbe: ({ real }) => real.occupy({ type: 'batchCancel' }) });
  cancelled.real.occupy({ type: 'batchStart', queue: { items: [] } });
  assert.equal(await cancelled.module.startOneUpload(), 'declined');

  const closing = startPath({ probe: newFile, duringProbe: ({ real }) => real.occupy({ type: 'lock', name: 'closing' }) });
  assert.equal(await closing.module.startOneUpload(), 'declined');
  assert.deepEqual([...cancelled.log.invoked, ...closing.log.invoked], []);
});

test('a probe that rules the transfer out, or a backend that refuses to start, surfaces as an error', async () => {
  const full = startPath({ probe: { ...newFile, action: 'insufficient_space', message: 'disk full' } });
  await assert.rejects(full.module.startOneUpload(), /disk full/);
  assert.deepEqual(full.log.invoked, []);

  const refused = startPath({ probe: newFile, invoke: async () => { throw new Error('already running'); } });
  await assert.rejects(refused.module.startOneUpload(), /already running/);
  assert.deepEqual(refused.log.retired, ['task-1'], 'events of the attempt that never started must be ignored');
});

// ---- 批量调度（queue.ts） ----

function batch({ files, relDirs = {}, startOne, confirm = true, targetsExist = false }) {
  const real = realState();
  real.state.selection.upload.paths = files;
  real.state.selection.upload.relDirs = new Map(Object.entries(relDirs));
  const dom = loose({
    localPathInput: input(files[0]), remotePathInput: input('/srv/www'), forceOverwriteInput: input(),
    postCommandInput: input(''), hostInput: input('h'), portInput: input('22'), usernameInput: input('u'),
  });
  const log = { specs: [], saved: [], invoked: [], finished: 0 };
  const step = (result) => queueMicrotask(() => real.state.run.resolveQueueStep(result));
  const module = loadModule('src/app/queue.ts', {
    './transferView': loose({ currentProfile: () => ({ id: 'p1' }), isReliableMode: () => true }),
    './selectionModel': loadModule('src/app/selectionModel.ts', {
      '../i18n': { t }, './state': real, './format': { fileNameOf: (path) => path.split('/').pop() },
    }),
    './ipcErrors': { commandFailureOf: () => null }, '../i18n': { t },
    '@tauri-apps/api/core': { invoke: async (command, args) => { log.invoked.push([command, args]); return command.endsWith('_paths_exist') ? args.request.paths.map(() => targetsExist) : null; } },
    './backendText': { clarifyTransferError: (message) => message },
    './command': loose(), './constants': loose(), './nav': loose(), './paths': loose(), './dock': loose(), './probe': loose(),
    './history': loose({ loadHistory: async () => {}, refreshCheckpointFromDisk: async () => {} }),
    './progress': loose(), './servers': loose(),
    './connection': loose({ prepareConnection: async () => {}, connectionPayload: () => ({ host: 'h', port: 22, username: 'u' }) }),
    './dialogs': { showConfirm: async () => confirm, showConfirmChoice: async () => 'cancel' },
    './dom': dom,
    './format': { asDir: (path) => (path.endsWith('/') ? path : `${path}/`), COMMA_SEPARATOR: ', ', describeError: (e) => String(e?.message ?? e), fileNameOf: (path) => path.split('/').pop() },
    './savedBatch': loose({
      loadSavedBatch: async () => null, clearSavedBatch: async () => {},
      saveBatch: async () => true,
      saveBatchStatuses: async (statuses) => { log.saved.push(plain(statuses)); return true; },
    }),
    './state': real,
    './transfer': loose({
      readRunSpec: () => ({ localPath: dom.localPathInput.value, remotePath: dom.remotePathInput.value, forceOverwrite: false, reliable: true, postCommand: '' }),
      startOneUpload: async (spec) => { log.specs.push(plain(spec)); return startOne({ spec, real, step, index: log.specs.length - 1 }); },
    }),
    './result': loose({
      finishSuccessfulRun: async (...args) => { log.finished++; log.receipt = plain(args[4]); },
    }),
  }, globals);
  return { module, real, dom, log };
}

const completed = { status: 'completed', stats: { elapsedMs: 1, movedBytes: 1, retries: 0 } };

test('each file of a batch is started with its own paths; one failure does not stop the rest', async () => {
  const { module, real, dom, log } = batch({
    files: ['/site/index.html', '/site/js/app.js', '/site/js/vendor.js'],
    relDirs: { '/site/index.html': 'site', '/site/js/app.js': 'site/js', '/site/js/vendor.js': 'site/js' },
    startOne: ({ index, step }) => {
      assert.equal(real.state.activeQueue.index, index);
      if (index === 1) throw new Error('permission denied');
      step(completed);
      return 'started';
    },
  });
  await module.startQueueFlow();
  assert.deepEqual(log.specs.map((spec) => [spec.localPath, spec.remotePath]), [
    ['/site/index.html', '/srv/www/site/'],
    ['/site/js/app.js', '/srv/www/site/js/'],
    ['/site/js/vendor.js', '/srv/www/site/js/'],
  ]);
  assert.deepEqual(log.saved.at(-1), ['done', 'failed', 'done']);
  // 表单全程保持用户填的目标目录：队列里的文件各用各的路径，不借输入框传话。
  assert.equal(dom.remotePathInput.value, '/srv/www/');
  assert.equal(dom.localPathInput.value, '/site/index.html');
  assert.equal(real.state.activeQueue, null);
  assert.equal(real.isBusy(), false);
});

test('a cancel between two files stops the batch before the next one and leaves no flag behind', async () => {
  const { module, real, log } = batch({
    files: ['/a', '/b', '/c'],
    startOne: ({ step, real }) => {
      // 第一个文件传完的同时用户点了取消：后面的文件一个都不能开始。
      real.occupy({ type: 'batchCancel' });
      step(completed);
      return 'started';
    },
  });
  await module.startQueueFlow();
  assert.equal(log.specs.length, 1);
  assert.deepEqual(log.saved.at(-1), ['done', 'pending', 'pending']);
  assert.equal(real.state.queueCancelRequested, false);
  assert.equal(real.isBusy(), false);
});

test('cancelling the file in progress keeps its checkpoint and skips the rest; declining the confirmation starts nothing', async () => {
  const cancelled = batch({
    files: ['/a', '/b'],
    startOne: ({ step }) => { step({ status: 'cancelled', stats: completed.stats }); return 'started'; },
  });
  await cancelled.module.startQueueFlow();
  assert.equal(cancelled.log.specs.length, 1);
  assert.deepEqual(cancelled.log.saved.at(-1), ['pending', 'pending']);

  // 远端已有同名文件时才会弹确认框；在那里放弃，一个文件都不该开始，也不该留下占用。
  const declined = batch({ files: ['/a', '/b'], confirm: false, targetsExist: true, startOne: () => 'started' });
  await declined.module.startQueueFlow();
  assert.equal(declined.log.specs.length, 0);
  assert.equal(declined.real.isBusy(), false);
});

for (const direction of ['upload', 'download']) {
  test(direction + ' rejects two sources with one destination before querying the server', async () => {
    const files = ['/a/config.json', '/b/config.json'];
    const { module, real, log } = batch({ files });
    real.state.transferDirection = direction;
    real.state.selection[direction].paths = files;
    await assert.rejects(module.startQueueFlow(), /目标路径冲突/);
    assert.equal(log.invoked.length, 0);
    assert.equal(log.saved.length, 0);
    assert.equal(log.specs.length, 0);
    assert.equal(real.isBusy(), false);
  });
}

test('batch receipt retains each verification result and the skipped file digest', async () => {
  const { module, log } = batch({
    files: ['/one/a', '/two/a', '/three/b'],
    relDirs: { '/one/a': 'one', '/two/a': 'two' },
    startOne: ({ index, step, real, spec }) => {
      real.state.run.localPath = spec.localPath;
      real.state.run.remotePath = spec.remotePath + spec.localPath.split('/').pop();
      if (index === 2) {
        real.state.probe.last = { local_size: 13, verified_sha256: 'bb' };
        return 'identical';
      }
      step({ ...completed, proof: index === 0
        ? { size: 0, sha256: 'aa', verification: 'whole' }
        : { size: 10, verification: 'chunks' } });
      return 'started';
    },
  });
  await module.startQueueFlow();
  assert.deepEqual(log.receipt.map(file => [file.remote, file.size, file.sha256, file.verification]), [
    ['/srv/www/one/a', 0, 'aa', 'whole'],
    ['/srv/www/two/a', 10, undefined, 'chunks'],
    ['/srv/www/b', 13, 'bb', '远端 SHA-256 与本地一致'],
  ]);
  assert.equal(log.receipt[2].skipped, true);
});
