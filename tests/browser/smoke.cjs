const { chromium } = require('playwright-core');
const assert = require('node:assert/strict');
const path = require('node:path');

function installFixtures() {
  const saved = location.search === '?saved';
  const profile = { id: 'web', name: 'Production', host: '10.20.3.15', port: 22, username: 'deploy',
    auth_kind: 'private_key', key_path: '~/.ssh/id_ed25519', bookmarks: [], post_commands: [], remember_secrets: false };
  const hosts = ['production', 'staging', 'docs', 'internal-reports', 'backups', 'test'].map(alias => ({ alias }));
  const files = ['/tmp/notes.md', '/tmp/a/config.json', '/tmp/b/config.json'];
  const responses = { list_hosts: hosts, list_saved_profiles: saved ? [profile] : [], list_upload_history: [],
    list_saved_checkpoints: { uploads: [], downloads: [], newest: null }, get_transfer_running: {},
    list_activity_log: [], 'plugin:app|version': '2.1.0', 'plugin:path|resolve_directory': '/Users/demo/Downloads',
    'plugin:dialog|open': files,
    expand_local_paths: { entries: files.map(path => ({ path, rel_dir: '', size: 1024 })),
      unreadable_dirs: [], skipped: [], truncated: false },
    get_host: { hostname: 'app.example.com', user: 'deploy', proxy_jump: 'gateway' } };
  window.__TAURI_INTERNALS__ = {
    invoke: async command => {
      if (command === 'delete_connection_profile') responses.list_saved_profiles = [];
      if (command === 'check_host_key') return new Promise(() => {});
      return responses[command] ?? null;
    },
    transformCallback: () => 1,
    metadata: { currentWindow: { label: 'main' }, currentWebview: { label: 'main' } },
  };
}

async function exercise(browser, width, height, locale, colorScheme) {
  const page = await browser.newPage({ viewport: { width, height }, locale, colorScheme, deviceScaleFactor: 2 });
  const id = [locale, colorScheme, width].join('-');
  const errors = [];
  page.setDefaultTimeout(8000);
  page.on('pageerror', error => errors.push(error.message));
  await page.route('**/*', route => {
    const { pathname } = new URL(route.request().url());
    if (pathname === '/') return route.fulfill({ path: 'dist/index.html' });
    if (/^\/(assets\/[\w.-]+|app-logo\.png)$/.test(pathname)) return route.fulfill({ path: 'dist' + pathname });
    return route.abort();
  });
  await page.addInitScript(installFixtures);
  const check = async name => {
    assert.deepEqual(errors, [], id + ' ' + errors.join(', '));
    const overflow = await page.evaluate(() => [...document.querySelectorAll('.page:not(.hidden),.page-body,.page-header,.server-editor,.page-footer')]
      .filter(el => el.clientWidth && el.scrollWidth > el.clientWidth + 1).map(el => el.className));
    assert.deepEqual(overflow, [], id + ' ' + name + ' ' + overflow);
    if (process.env.SCREENSHOTS) await page.screenshot({ path: path.join(process.env.SCREENSHOTS, id + '-' + name + '.png') });
  };
  const el = selector => page.locator(selector);
  const go = name => el('.nav-item[data-page=' + name + ']').click();
  await page.goto('http://localhost/');
  await el('#onboardingActions button').first().waitFor();
  assert(await el('#serverPicker').isHidden());
  assert(await el('#transferBtn').isDisabled());
  const colors = await page.evaluate(() => {
    const style = getComputedStyle(document.documentElement);
    return ['--action-fill', '--danger-fill', '--badge-warning'].map(name => style.getPropertyValue(name).trim());
  });
  for (const color of colors) {
    const rgb = color.slice(1).match(/../g).map(hex => parseInt(hex, 16) / 255);
    const [r, g, b] = rgb.map(v => v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4);
    const luminance = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    assert(1.05 / (luminance + 0.05) >= 4.5, 'Low contrast against white: ' + color);
  }
  await check('welcome');
  await el('#onboardingActions button').first().click();
  await el('#connectionStatus.error').waitFor();
  assert.match(await el('#connectionStatus').textContent(), /gateway/);
  await check('import');
  const save = await el('#saveProfileBtn').boundingBox();
  assert(save.y + save.height <= height, 'Save must stay visible');
  await page.goto('http://localhost/?saved');
  await el('#serverPicker').waitFor();
  assert(await el('#onboarding').isHidden());
  await check('compose');
  await el('#profileSelect').selectOption('');
  assert(await el('#transferBtn').isDisabled());
  assert(await el('#browseRemoteBtn').isDisabled());
  assert(await el('#serverPicker').isVisible());
  await el('#profileSelect').selectOption('web');
  await el('#transferBtn:enabled').waitFor();
  await el('#pickFileBtn').click();
  await el('#selectionReviewTitle.has-conflicts').click();
  await el('#selectionSearch').fill('notes');
  assert.equal(await el('.selection-conflict').count(), 0);
  await el('#remotePath').fill('/srv/');
  await el('#transferBtn').click();
  await el('.selection-conflict').first().waitFor();
  assert.equal(await el('#selectionSearch').inputValue(), '');
  assert.equal(await el('.selection-conflict').count(), 2);
  await check('conflicts');
  await el('.selection-remove').first().click();
  assert.equal(await el('.selection-conflict').count(), 0);
  assert(await el('#selectionConflict').isHidden());
  await page.reload();
  await el('#serverPicker').waitFor();
  for (const name of ['servers','history','logs','settings']) { await go(name); await check(name); }
  await go('transfer');
  const local = el('#localPath');
  const remote = el('#remotePath');
  await local.pressSequentially('/tmp/release.tar');
  assert.equal(await local.inputValue(), '/tmp/release.tar');
  await remote.fill('/srv/site/');
  const direction = name => el('input[name=transferDirection][value=' + name + '] + span').click();
  await direction('download');
  assert.notEqual(await local.inputValue(), '/tmp/release.tar');
  assert.equal(await remote.inputValue(), '');
  await remote.fill('/tmp/snapshot.tar');
  await direction('upload');
  assert.equal(await local.inputValue(), '/tmp/release.tar');
  assert.equal(await remote.inputValue(), '/srv/site/');
  await el('#editLocalPathBtn').click();
  await local.fill('/tmp/app-2.4.1.jar');
  await el('.transfer-options summary').click();
  await el('#postCommand').fill('sudo systemctl restart app');
  await el('.transfer-options summary').click();
  await el('#transferOptionsSummary.has-side-effects').waitFor();
  await check('options');
  await direction('download');
  await direction('upload');
  await el('#serverPicker').scrollIntoViewIfNeeded();
  await check('selected');
  await el('#transferBtn').click();
  assert.equal(await el('input[name=transferDirection]:disabled').count(), 2);
  await page.reload();
  await el('#serverPicker').waitFor();
  await el('.transfer-options summary').click();
  assert.equal(await el('#postCommand').inputValue(), 'sudo systemctl restart app');
  await go('servers');
  await el('#deleteProfileBtn').click();
  await el('#confirmOk').click();
  await page.waitForFunction(() => !document.querySelector('#host').value);
  await el('#deleteProfileBtn:disabled').waitFor();
  assert.equal(await el('#host').inputValue(), '');
  assert.equal(await el('#keyPath').inputValue(), '');
  assert.equal(await el('#postCommand').inputValue(), '');
  await go('transfer');
  assert(await el('#transferBtn').isDisabled());
  await check('deleted');
  await page.close();
  console.log('OK', id);
}

(async () => {
  const browser = await chromium.launch({ channel: 'chrome' });
  try {
    for (const [width, height] of [[780, 630], [920, 680]]) {
      for (const locale of ['zh-CN', 'en-US']) {
        for (const scheme of ['light', 'dark']) await exercise(browser, width, height, locale, scheme);
      }
    }
  } finally { await browser.close(); }
})();
