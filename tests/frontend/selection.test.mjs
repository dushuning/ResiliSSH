import { test } from 'node:test';
import assert from 'node:assert/strict';
import { loadModule } from './helpers.mjs';

const model = () => loadModule('src/app/selectionModel.ts', { './format': { fileNameOf: (path) => path.split('/').at(-1) } });
const review = () => loadModule('src/app/selectionReview.ts', {
  '../i18n': {}, './state': {}, './dom': {}, './selectionModel': model(),
  './format': { fileNameOf: (path) => path.split('/').at(-1) },
});

test('search matches multiple words across server fields without case sensitivity', () => {
  const { matchesSearch } = review();
  assert.equal(matchesSearch(' PROD deploy ', ['Production', 'prod.example.com', 'deploy']), true);
  assert.equal(matchesSearch('prod staging', ['Production', 'prod.example.com']), false);
  assert.equal(matchesSearch('   ', ['服务器']), true);
  assert.equal(matchesSearch('文件 js', ['/本地/文件/app.js']), true);
});

test('selection review distinguishes identical names in separate folders from destination collisions', () => {
  const { selectionRows } = model();
  const paths = ['/a/config.json', '/b/config.json', '/c/config.json'];
  const rows = selectionRows(paths, new Map([[paths[2], 'nested']]), new Map([[paths[0], 0]]));
  assert.equal(rows[0].conflict, true);
  assert.equal(rows[1].conflict, true);
  assert.equal(rows[2].conflict, false);
  assert.equal(rows[2].relative, 'nested/config.json');
  assert.equal(rows[0].size, 0);
  assert.equal(rows[1].size, undefined);
});

test('new selection and manual edits invalidate late directory results', () => {
  const { beginSelectionRequest, invalidateSelectionRequest } = loadModule('src/app/selectionRequest.ts', {});
  const first = beginSelectionRequest();
  const second = beginSelectionRequest();
  assert.equal(first(), false);
  assert.equal(second(), true);
  invalidateSelectionRequest();
  assert.equal(second(), false);
  assert.equal(beginSelectionRequest()(), true);
});

test('removing a file preserves remaining directory structure, order and unknown sizes', () => {
  const { withoutSelectionPath } = model();
  const paths = ['/root/dist/a.js', '/root/dist/nested/b.js', '/else/a.js'];
  const dirs = new Map([[paths[0], 'dist'], [paths[1], 'dist/nested']]);
  const sizes = new Map([[paths[0], 100], [paths[1], 0]]);
  const result = withoutSelectionPath(paths, dirs, sizes, new Set(), paths[0]);
  assert.deepEqual([...result.paths], paths.slice(1));
  assert.equal(result.directories.get(paths[1]), 'dist/nested');
  assert.equal(result.sizes.get(paths[1]), 0);
  assert.equal(result.sizes.has(paths[2]), false);
  assert.equal(result.sizes.has(paths[0]), false);
  assert.deepEqual([...result.excluded], [paths[0]]);
  assert.equal(paths.length, 3);
  assert.equal(dirs.has(paths[0]), true);
  assert.equal(withoutSelectionPath(paths, dirs, sizes, new Set(), '/missing'), null);
});

test('history rescans preserve exclusions by full path while including newly added files', () => {
  const { excludeSelectionEntries } = model();
  const entries = [
    { path: '/root/a.js', rel_dir: 'root', size: 1 },
    { path: '/root/nested/a.js', rel_dir: 'root/nested', size: 2 },
    { path: '/root/new.js', rel_dir: 'root', size: 3 },
  ];
  const filtered = excludeSelectionEntries(entries, ['/root/a.js']);
  assert.deepEqual([...filtered], entries.slice(1));
  assert.equal(filtered[0].rel_dir, 'root/nested');
  assert.equal(excludeSelectionEntries(entries, entries.map((entry) => entry.path)).length, 0);
});

test('a file cannot be a parent folder, even when the child appears first', () => {
  const paths = ['/a/img', '/b/dist', '/c/distant', '/d/dist'];
  const rows = model().selectionRows(paths, new Map([['/a/img', 'dist/assets']]), new Map());
  assert.deepEqual(Array.from(rows, (row) => row.conflict), [true, true, false, true]);
});

test('local comparison respects the volume and never changes the original spelling', () => {
  const files = ['/a/Report', '/b/report', '/a/café', '/b/cafe\u0301'];
  const conflicts = policy => {
    const rows = model().selectionRows(files, new Map(), new Map(), policy);
    assert.equal(rows[3].relative, 'cafe\u0301');
    return Array.from(rows, row => row.conflict);
  };
  assert.deepEqual(conflicts('remote'), [false, false, false, false]);
  assert.deepEqual(conflicts('sensitive'), [false, false, true, true]);
  assert.deepEqual(conflicts('insensitive'), [true, true, true, true]);
});

test('a checkpoint in the same folder needs the requested source name', () => {
  const { pathCompatible } = loadModule('src/app/format.ts', {
    './ipcErrors': {}, '../i18n': { t: key => key },
  });
  assert.equal(pathCompatible('/srv/a.jar', '/srv/', '/tmp/a.jar'), true);
  assert.equal(pathCompatible('/srv/b.jar', '/srv/', '/tmp/a.jar'), false);
  assert.equal(pathCompatible('/srv', '/srv/', '/tmp/a.jar'), false);
  assert.equal(pathCompatible('/srv/renamed', '/srv/renamed', '/tmp/a.jar'), true);
});
