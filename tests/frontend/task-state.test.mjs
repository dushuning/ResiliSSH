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
