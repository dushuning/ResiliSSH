import test from 'node:test';
import assert from 'node:assert/strict';
import { loadModule } from './helpers.mjs';
const { filterHistory, remoteBreadcrumbs } = loadModule('src/app/listFilters.ts', {});
const { redactDiagnostic } = loadModule('src/ui/diagnostics.ts', {});

test('history filters partial success separately and combines all search words', () => {
  const entries = [{ host:'prod.example', username:'deploy', local_path:'/tmp/App.zip', remote_path:'/srv/App.zip', status:'failed', batch:{done_count:1} },
    { host:'dev.example', username:'deploy', status:'completed', local_path:'/tmp/App.zip' }];
  assert.equal(filterHistory(entries, 'PROD app', 'partial').length, 1);
  assert.equal(filterHistory(entries, 'PROD app', 'failed').length, 0);
  assert.equal(filterHistory(entries, '', '').length, 2);
});

test('breadcrumbs preserve absolute ancestors including root and unusual names', () => {
  assert.deepEqual(Array.from(remoteBreadcrumbs('/srv/a b/c'), (p) => p.path), ['/', '/srv', '/srv/a b', '/srv/a b/c']);
  assert.equal(remoteBreadcrumbs('/')[0].path, '/');
});

test('export strips known hosts/users/secrets, arbitrary paths and all command output', () => {
  const text = redactDiagnostic('deploy@prod.example /srv/private.txt password=foo 10.1.2.3', 'connect', ['deploy','prod.example']);
  for (const value of ['deploy','prod.example','/srv/private.txt','foo','10.1.2.3']) assert.equal(text.includes(value), false);
  assert.equal(redactDiagnostic('unpredictable secret output', 'command', []), '[command/output omitted]');
});
