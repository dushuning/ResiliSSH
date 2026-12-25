import { test } from 'node:test';
import assert from 'node:assert/strict';
import { loadModule } from './helpers.mjs';

const module = () => loadModule('src/app/taskEvents.ts', {});
const event = (id, sequence, status = 'uploading') => ({ task_id: id, sequence, status });

test('cancel then retry isolates late progress, retries and terminal events for the same file', () => {
  const { TaskEventGate } = module();
  const gate = new TaskEventGate();
  gate.activate('attempt-1', 'upload');
  assert.equal(gate.accept(event('attempt-1', 1), 'upload'), true);
  assert.equal(gate.accept(event('attempt-1', 2, 'cancelled'), 'upload', true), true);
  gate.activate('attempt-2', 'upload');
  for (const status of ['uploading', 'retrying', 'completed', 'failed', 'cancelled']) {
    assert.equal(gate.accept(event('attempt-1', 999, status), 'upload', status === 'completed'), false);
  }
  assert.equal(gate.accept(event('attempt-2', 1), 'upload'), true);
});

test('queue file switch cannot be resolved by duplicate completion from the preceding file', () => {
  const { taskEvents, acceptTransferEvent } = module();
  const results = [];
  taskEvents.activate('file-a', 'download');
  const deliver = (payload) => { if (acceptTransferEvent(payload, 'download')) results.push(payload.task_id); };
  deliver(event('file-a', 1, 'completed'));
  deliver(event('file-a', 2, 'completed'));
  taskEvents.activate('file-b', 'download');
  deliver(event('file-a', 3, 'completed'));
  deliver(event('file-b', 1, 'completed'));
  assert.deepEqual(results, ['file-a', 'file-b']);
});

test('progress and retry share ordering, and malformed identities never change the accepted sequence', () => {
  const { TaskEventGate } = module();
  const gate = new TaskEventGate();
  gate.activate('active', 'upload');
  assert.equal(gate.accept(event('active', 10), 'upload'), true);
  for (const sequence of [10, 9, 0, -1, NaN, Infinity, 11.5, Number.MAX_SAFE_INTEGER + 1]) {
    assert.equal(gate.accept(event('active', sequence), 'upload'), false);
  }
  assert.equal(gate.accept({ sequence: 999 }, 'upload'), false);
  assert.equal(gate.accept(event('active', 999), 'download'), false);
  assert.equal(gate.accept(event('active', 11, 'retrying'), 'upload'), true);
});

test('failed start cleanup cannot retire a newer attempt; startup adoption accepts its first event', () => {
  const { TaskEventGate } = module();
  const gate = new TaskEventGate();
  gate.activate('restored-task', 'download');
  assert.equal(gate.accept(event('restored-task', 50), 'download'), true);
  gate.activate('new-task', 'download');
  gate.retire('restored-task');
  assert.equal(gate.accept(event('new-task', 1), 'download'), true);
  gate.retire('new-task');
  assert.equal(gate.accept(event('new-task', 2), 'download'), false);
});

test('old command output cannot leak into the next command or transfer', () => {
  const { commandEvents, taskEvents } = module();
  commandEvents.activate('command-a', 'command');
  commandEvents.retire('command-a');
  commandEvents.activate('command-b', 'command');
  taskEvents.activate('transfer', 'upload');
  assert.equal(commandEvents.accept(event('command-a', 100), 'command'), false);
  assert.equal(commandEvents.accept(event('command-b', 1), 'command'), true);
  assert.equal(taskEvents.accept(event('command-b', 1), 'upload'), false);
});

test('completion arriving before startup snapshot is replayed only for the restored task', () => {
  const { TaskEventGate, RestoringEventRouter } = module();
  const gate = new TaskEventGate();
  const router = new RestoringEventRouter(gate);
  const received = [];
  router.dispatch(event('previous', 99, 'completed'), 'upload', () => received.push('wrong'));
  router.dispatch(event('restored', 40), 'upload', () => received.push('progress'));
  router.dispatch(event('restored', 41, 'completed'), 'upload', () => received.push('completed'));
  gate.activate('restored', 'upload');
  router.finishRestore();
  assert.deepEqual(received, ['completed']);
  router.dispatch(event('restored', 42, 'completed'), 'upload', () => received.push('duplicate'));
  assert.deepEqual(received, ['completed']);
});
