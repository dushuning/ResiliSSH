import test from 'node:test';
import assert from 'node:assert/strict';
import { loadModule } from './helpers.mjs';
const { reduceTask } = loadModule('src/app/taskState.ts', {});

test('cancel remains latched through late verification and commit progress', () => {
  let task = reduceTask({ kind: 'idle' }, { type: 'start' });
  task = reduceTask(task, { type: 'cancel', requested: true });
  for (const phase of ['reconnecting', 'transferring', 'verifying', 'committing']) {
    task = reduceTask(task, { type: 'phase', phase });
    assert.equal(task.cancelRequested, true);
  }
  task = reduceTask(task, { type: 'stop' });
  assert.equal(reduceTask(task, { type: 'phase', phase: 'transferring' }).kind, 'idle');
});

test('completion animation and post-command are mutually exclusive busy states', () => {
  let task = reduceTask({ kind: 'idle' }, { type: 'start' });
  task = reduceTask(task, { type: 'stop', finishing: true });
  assert.equal(task.kind, 'finishing');
  task = reduceTask(task, { type: 'command' });
  assert.equal(task.kind, 'command');
  task = reduceTask(task, { type: 'stop', finishing: true });
  assert.equal(task.kind, 'finishing');
  assert.equal(reduceTask(task, { type: 'settle' }).kind, 'idle');
});

test('settling old presentation cannot stop a new transfer', () => {
  const task = reduceTask({ kind: 'idle' }, { type: 'start' });
  assert.equal(reduceTask(task, { type: 'settle' }), task);
});

// ---- 占用状态（锁与批量） ----

const { reduceOccupancy, freeOccupancy, isOccupied } = loadModule('src/app/taskState.ts', {});

test('a batch cancel without a batch leaves nothing behind', () => {
  // 回归：单文件任务下关闭失败曾留下一个只有批量才会复位的取消标记，之后「开始」永久失效。
  const free = freeOccupancy();
  assert.equal(reduceOccupancy(free, { type: 'batchCancel' }), free);
  assert.equal(isOccupied(free), false);
});

test('the cancel intent lives and dies with its batch', () => {
  let occupancy = reduceOccupancy(freeOccupancy(), { type: 'batchStart', queue: 'first' });
  occupancy = reduceOccupancy(occupancy, { type: 'batchCancel' });
  assert.equal(occupancy.batch.cancelRequested, true);
  occupancy = reduceOccupancy(occupancy, { type: 'batchEnd' });
  assert.equal(isOccupied(occupancy), false);
  occupancy = reduceOccupancy(occupancy, { type: 'batchStart', queue: 'second' });
  assert.equal(occupancy.batch.cancelRequested, false, 'a new batch never inherits an old cancel');
});

test('locks overlap independently and unlocking twice is harmless', () => {
  let occupancy = reduceOccupancy(freeOccupancy(), { type: 'lock', name: 'starting' });
  occupancy = reduceOccupancy(occupancy, { type: 'lock', name: 'closing' });
  assert.equal(reduceOccupancy(occupancy, { type: 'lock', name: 'closing' }), occupancy);
  occupancy = reduceOccupancy(occupancy, { type: 'unlock', name: 'starting' });
  assert.equal(JSON.stringify(occupancy.locks), JSON.stringify(['closing']));
  occupancy = reduceOccupancy(occupancy, { type: 'unlock', name: 'closing' });
  assert.equal(reduceOccupancy(occupancy, { type: 'unlock', name: 'closing' }), occupancy);
  assert.equal(isOccupied(occupancy), false);
});
