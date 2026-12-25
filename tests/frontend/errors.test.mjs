import { test } from 'node:test';
import assert from 'node:assert/strict';
import { loadModule } from './helpers.mjs';

const clarify = () => loadModule('src/app/backendText.ts', {
  '../i18n': { t: (key, vars = {}) => key.replace(/\{([^}]+)\}/g, (_, name) => vars[name] ?? '') },
  './dom': { authTypeSelect: { value: 'password' }, passwordInput: { value: '' }, remotePathInput: { value: '/remote/auth/file' } },
}).clarifyTransferError;

test('typed local/source/network failures are not reclassified by words inside paths or messages', () => {
  const describe = clarify();
  for (const code of ['local_io', 'source_changed', 'connection_interrupted', 'legacy_sftp_failure', 'future_code']) {
    for (const message of ['SFTP error: no such file /auth', '认证失败: 本地文件被修改', 'Remote path error in a filename']) {
      assert.equal(describe(message, { code, retryable: false, action: 'inspect_error' }), message);
    }
  }
});

test('typed authentication rejection is not mistaken for an empty password form', () => {
  const describe = clarify();
  const result = describe('server diagnostic', { code: 'authentication_rejected', retryable: false, action: 'check_credentials' });
  assert.match(result, /SSH 认证失败/);
  assert.doesNotMatch(result, /未填写密码/);
});

test('protocol error code determines guidance independently of server wording', () => {
  const describe = clarify();
  const message = 'untranslated server diagnostic';
  assert.match(describe(message, { code: 'remote_not_found', retryable: false, action: 'check_remote_path' }), /上级目录是否存在/);
  assert.match(describe(message, { code: 'remote_permission_denied', retryable: false, action: 'check_remote_path' }), /写入权限/);
  assert.match(describe(message, { code: 'remote_storage_full', retryable: false, action: 'check_remote_space' }), /磁盘空间/);
  assert.match(describe('Please enter a password'), /未填写密码/);
});
