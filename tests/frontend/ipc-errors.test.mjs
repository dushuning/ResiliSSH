import { test } from 'node:test';
import assert from 'node:assert/strict';
import { loadModule } from './helpers.mjs';

const errors = () => loadModule('src/app/ipcErrors.ts', {});

test('structured IPC rejections display the server message and retain semantic fields', () => {
  const { commandErrorMessage, commandFailureOf } = errors();
  const error = { message: 'Cannot open remote file', code: 'remote_permission_denied', retryable: false, action: 'check_remote_path' };
  assert.equal(commandErrorMessage(error), error.message);
  const failure = commandFailureOf(error);
  assert.equal(failure.code, error.code);
  assert.equal(failure.retryable, false);
  assert.equal(failure.action, error.action);
});

test('legacy strings and native errors remain readable without inventing structured classifications', () => {
  const { commandErrorMessage, commandFailureOf } = errors();
  for (const value of ['Legacy server error', new Error('Native error')]) {
    assert.equal(commandErrorMessage(value), typeof value === 'string' ? value : value.message);
    assert.equal(commandFailureOf(value), undefined);
  }
});

test('malformed IPC metadata never drives recovery guidance', () => {
  const { commandFailureOf } = errors();
  for (const value of [null, undefined, 42, { message: 'x' }, { message: 'x', code: 'auth', retryable: 'false', action: 'retry' }]) {
    assert.equal(commandFailureOf(value), undefined);
  }
});
