import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { cli, dist, launch, startServer, testURL } from './harness.mjs';

const profiles = [
  { name: 'chromium-webgpu', engine: 'chromium', backend: 'webgpu' },
  { name: 'chromium-webgl2', engine: 'chromium', backend: 'webgl2' },
  { name: 'firefox-webgl2', engine: 'firefox', backend: 'webgl2' },
];

async function ready(page, origin, backend) {
  await page.goto(testURL(origin, backend), { waitUntil: 'domcontentloaded' });
  return page.waitForFunction(() => {
    const status = document.querySelector('#render-status');
    const backend = status?.dataset.backend;
    if (backend === 'none' || backend === 'lost') return { backend, error: status.textContent };
    const mark = performance.getEntriesByName('kf-first-interactive', 'mark')[0];
    return backend && mark && { backend, interactiveMs: mark.startTime };
  }).then(value => value.jsonValue());
}

async function recordState(page, state) {
  await page.waitForFunction(
    state => document.querySelector('#record-status')?.dataset.state === state, state,
  );
}

async function openScreen(page, screen) {
  const view = page.locator(`#screen-${screen}`);
  if (!await view.isVisible()) await page.locator(`nav [data-screen="${screen}"]`).click();
  await view.waitFor();
}

async function startScripted(page) {
  await openScreen(page, 'system');
  await page.locator('#start-session').click();
  await page.locator('#training').waitFor();
}

async function stopRecording(page) {
  await page.locator('#stop-session').click();
  await recordState(page, 'complete');
  await page.locator('#screen-results').waitFor();
}

async function selectScenario(page, id) {
  await openScreen(page, 'home');
  const card = page.locator(`[data-scenario="${id}"]`);
  await card.click();
  assert.equal(await card.getAttribute('aria-pressed'), 'true');
  assert.equal(await page.locator('#scenario').inputValue(), id);
}

async function recordingSize(page, minimum) {
  const deadline = Date.now() + 10_000;
  while (Date.now() < deadline) {
    const bytes = await page.evaluate(async () => {
      try {
        if (!window.kineforge.recordingId()) return 0;
        return (await window.kineforge.readRecording()).byteLength;
      } catch (error) {
        if (!['NotFoundError', 'NoModificationAllowedError'].includes(error.name)) throw error;
        return 0;
      }
    });
    if (bytes >= minimum) return;
    await delay(50);
  }
  throw new Error(`OPFS recording did not reach ${minimum} bytes`);
}

async function save(page, scratch, name) {
  const [download] = await Promise.all([
    page.waitForEvent('download'),
    page.locator('#export-session').click(),
  ]);
  assert.match(download.suggestedFilename(), /\.kfz$/);
  const archive = join(scratch, `${name}.kfz`);
  await download.saveAs(archive);
  return archive;
}

function runCli(...args) {
  return execFileSync(cli, args, { encoding: 'utf8' }).trim();
}

function assertJsonClose(actual, expected, path = 'summary') {
  if (typeof expected === 'number') {
    const tolerance = 1e-12 * Math.max(1, Math.abs(expected));
    assert.ok(Number.isFinite(actual) && Math.abs(actual - expected) <= tolerance,
      `${path}: expected ${expected}, got ${actual}`);
  } else if (Array.isArray(expected)) {
    assert.ok(Array.isArray(actual), `${path} must be an array`);
    assert.equal(actual.length, expected.length, path);
    expected.forEach((value, index) => assertJsonClose(actual[index], value, `${path}[${index}]`));
  } else if (expected !== null && typeof expected === 'object') {
    assert.ok(actual !== null && typeof actual === 'object' && !Array.isArray(actual),
      `${path} must be an object`);
    assert.deepEqual(Object.keys(actual).sort(), Object.keys(expected).sort(), path);
    for (const [key, value] of Object.entries(expected)) {
      assertJsonClose(actual[key], value, `${path}.${key}`);
    }
  } else {
    assert.equal(actual, expected, path);
  }
}

async function verifyExport(archive, scratch, endReason, opfsHash) {
  const directory = runCli('unpack', archive, `${scratch}/native`);
  const log = join(directory, 'raw.kflog');
  const raw = await readFile(log);
  assert.equal(createHash('sha256').update(raw).digest('hex'), opfsHash);
  runCli('validate', log);
  const inspection = JSON.parse(runCli('inspect', log));
  assert.equal(inspection.errors, 0);
  assert.equal(inspection.session_end.end_reason, endReason);
  if (endReason === 'storage_error') {
    assert.ok(inspection.session_end.dropped_chunks > 0);
    assert.ok(inspection.groups >= 2);
    assert.ok(inspection.counts.frame > 0, 'quota test retained no frames');
    return {
      groups: inspection.groups,
      frames: inspection.counts.frame,
      droppedChunks: inspection.session_end.dropped_chunks,
    };
  }
  const replay = JSON.parse(runCli('replay', log));
  assert.equal(replay.identical, true);
  assert.equal(replay.error, null);
  assert.equal(replay.undrained_events, 0);
  assert.ok(replay.frames >= 30, `only ${replay.frames} frames were recorded`);
  assert.ok(replay.compared.sim_shot > 0, 'script produced no shots');
  assert.ok(inspection.session_end.raf_hz_measured > 0, 'recording lacks measured rAF cadence');
  const analysis = JSON.parse(runCli('analyze', log));
  assert.equal(analysis.session_identity_sha256, opfsHash);
  assert.equal(analysis.summary.shots, replay.compared.sim_shot);
  assert.equal(analysis.trajectory_status, 'verified_replay');
  assert.ok(analysis.summary.shots_with_trajectory > 0);
  const { fitts_throughput: fitts, directional_bias: bias } = analysis.summary;
  assert.ok(fitts.samples >= 3, 'script produced too few Fitts samples');
  assert.ok(Number.isFinite(fitts.bits_per_second) && fitts.bits_per_second > 0,
    'script produced no finite positive Fitts throughput');
  assert.ok(fitts.effective_width_rad > 0 && fitts.mean_movement_time_ns > 0);
  assert.equal(bias.length, 8);
  let intervalCount = 0;
  for (const sector of bias) {
    for (const axis of ['along', 'across']) {
      const interval = sector[`${axis}_ci95_rad`];
      if (sector.samples < 2) {
        assert.equal(interval, null);
        continue;
      }
      const mean = sector[`mean_${axis}_rad`];
      assert.ok(Array.isArray(interval) && interval.length === 2, `${sector.direction} ${axis} CI is missing`);
      assert.ok(interval.every(Number.isFinite) && interval[0] <= mean && mean <= interval[1],
        `${sector.direction} ${axis} CI does not contain its mean`);
      intervalCount++;
    }
  }
  assert.ok(intervalCount > 0, 'script produced no directional bias confidence interval');
  return {
    frames: replay.frames,
    shots: replay.compared.sim_shot,
    stateHash: replay.state_hash,
    rafHz: inspection.session_end.raf_hz_measured,
    analytics: analysis.summary,
  };
}

async function readOpfsHash(page) {
  return page.evaluate(async () => {
    const bytes = await window.kineforge.readRecording();
    const hash = new Uint8Array(await crypto.subtle.digest('SHA-256', bytes));
    return Array.from(hash, byte => byte.toString(16).padStart(2, '0')).join('');
  });
}

async function createContext(browser) {
  const context = await browser.newContext({ acceptDownloads: true });
  // Exercise the real Blob download path without operating a native save dialog.
  await context.addInitScript(() => { window.showSaveFilePicker = undefined; });
  const page = await context.newPage();
  page.on('pageerror', error => console.error(`Browser error: ${error.message}`));
  page.on('console', message => {
    if (['warning', 'error'].includes(message.type())) console.error(`Browser console: ${message.text()}`);
  });
  return { context, page };
}

async function smoke(profile, origin, scratch) {
  const { name, engine, backend } = profile;
  const browser = await launch(engine, backend);
  try {
    const { context, page } = await createContext(browser);
    if (backend === 'webgpu') {
      // Inspect the adapter used by the trainer's actual requestDevice call.
      await context.addInitScript(() => {
        const requestDevice = GPUAdapter.prototype.requestDevice;
        GPUAdapter.prototype.requestDevice = function (...args) {
          const { architecture, isFallbackAdapter } = this.info;
          window.trainerAdapter = { architecture, isFallbackAdapter };
          return requestDevice.apply(this, args);
        };
      });
    }
    const timing = await ready(page, origin, backend);
    assert.equal(timing.backend, backend, timing.error);
    assert.equal(await page.evaluate(() => crossOriginIsolated), true);
    if (backend === 'webgpu') {
      const adapter = await page.evaluate(() => window.trainerAdapter);
      assert.deepEqual(adapter, { architecture: 'swiftshader', isFallbackAdapter: true });
    }
    const hashes = {};
    if (engine === 'chromium') {
      for (const dpr of [1, 1.25]) {
        const hash = await page.evaluate(dpr => window.kineforge.e11(dpr), dpr);
        assert.match(hash, /^(?:0x)?[a-f0-9]{16,64}$/i);
        const repeated = await page.evaluate(dpr => window.kineforge.e11(dpr), dpr);
        assert.equal(repeated, hash);
        hashes[dpr] = hash;
      }
    }
    await startScripted(page);
    await recordState(page, 'recording');
    // Let more shots finish than there are direction sectors so the report
    // exercises repeated observations as well as export and replay.
    await page.waitForFunction(() => Number(document.querySelector('#shots')?.textContent?.split('/')[1]) >= 10);
    await stopRecording(page);
    await page.locator('#flick-analysis').waitFor();
    await page.locator('#analyze-session').click();
    await page.locator('#flick-analysis').waitFor();
    const opfsHash = await readOpfsHash(page);
    const archive = await save(page, scratch, name);
    const exported = await verifyExport(archive, scratch, 'completed', opfsHash);
    // A fresh tab with the same origin must observe the session independently of the recorder.
    const id = await page.evaluate(() => window.kineforge.recordingId());
    const reader = await context.newPage();
    await ready(reader, origin, backend);
    const persistedHash = await reader.evaluate(async id => {
      const root = await navigator.storage.getDirectory();
      const records = await root.getDirectoryHandle('kineforge-recordings');
      const directory = await records.getDirectoryHandle(id);
      const handle = await directory.getFileHandle('raw.kflog');
      const buffer = await (await handle.getFile()).arrayBuffer();
      const hash = new Uint8Array(await crypto.subtle.digest('SHA-256', buffer));
      return Array.from(hash, byte => byte.toString(16).padStart(2, '0')).join('');
    }, id);
    assert.equal(persistedHash, opfsHash);
    await openScreen(reader, 'results');
    await reader.locator('#import-session').setInputFiles(archive);
    await reader.waitForFunction(
      () => document.querySelector('#import-result')?.dataset.state === 'complete',
    );
    await reader.locator('#flick-analysis').waitFor();
    const derived = await reader.evaluate(async () => {
      const entry = document.querySelector('script[type="module"]').src;
      const bindings = await import(new URL('./pkg/kf_web.js', entry));
      const bytes = await document.querySelector('#import-session').files[0].arrayBuffer();
      return JSON.parse(bindings.inspect_session(new Uint8Array(bytes))).static_flick;
    });
    assert.equal(derived.session_identity_sha256, opfsHash);
    assert.equal(derived.trajectory_status, 'verified_replay');
    assertJsonClose(derived.summary, exported.analytics);
    assert.match(await reader.locator('#import-result').textContent(), /bit-identical replay/);
    assert.ok(await reader.getByRole('heading', { name: 'Fitts throughput', exact: true }).isVisible());
    const fitts = exported.analytics.fitts_throughput;
    const formatted = `${fitts.bits_per_second.toFixed(2)} bits/s (${fitts.samples} shots)`;
    assert.ok(await reader.locator('#flick-metrics').getByText(formatted, { exact: true }).isVisible());
    await reader.setViewportSize({ width: 390, height: 844 });
    for (const id of ['bias-chart', 'endpoint-chart', 'fitts-chart']) {
      assert.ok(await reader.locator(`#${id}`).getByRole('img').isVisible());
    }
    const bias = reader.locator('#directional-bias');
    assert.equal(await bias.locator('tbody tr:visible').count(), 8);
    assert.ok(await bias.locator('tbody td small:visible').count() > 0);
    assert.equal(await reader.locator('#endpoint-data tr:visible').count(), exported.shots);
    assert.equal(await reader.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
    console.log(JSON.stringify({ name, browser: browser.version(), ...timing, hashes, ...exported }));
    await context.close();
  } finally {
    await browser.close();
  }
}

async function quota(origin, scratch) {
  const browser = await launch('chromium', 'webgpu');
  try {
    const { context, page } = await createContext(browser);
    await ready(page, origin, 'webgpu');
    // Let update cache writes complete so the subsequent quota delta is the recorder's.
    await page.evaluate(() => navigator.serviceWorker.ready.then(() => undefined));
    await startScripted(page);
    await recordState(page, 'recording');
    await recordingSize(page, 8192);
    const cdp = await context.newCDPSession(page);
    const { usage } = await cdp.send('Storage.getUsageAndQuota', { origin });
    // Give the file less than a group of headroom while preserving the recorder's reserve.
    await cdp.send('Storage.overrideQuotaForOrigin', { origin, quotaSize: Math.ceil(usage) + 32 });
    await recordState(page, 'storage_error');
    await page.locator('#screen-results').waitFor();
    const opfsHash = await readOpfsHash(page);
    const archive = await save(page, scratch, 'quota');
    const result = await verifyExport(archive, scratch, 'storage_error', opfsHash);
    console.log(JSON.stringify({ name: 'W10', quota: Math.ceil(usage) + 32, ...result }));
  } finally {
    await browser.close();
  }
}

async function degradation(origin) {
  const browser = await launch('chromium', 'webgl2');
  try {
    const { page } = await createContext(browser);
    const fallback = await ready(page, origin, 'auto');
    assert.equal(fallback.backend, 'webgl2');

    const noStorage = await browser.newContext({ serviceWorkers: 'block' });
    await noStorage.route('**/storage-worker.js', async route => {
      const response = await route.fetch();
      const headers = response.headers();
      delete headers['content-encoding'];
      delete headers['content-length'];
      await route.fulfill({
        response,
        headers,
        body: `FileSystemFileHandle.prototype.createSyncAccessHandle = undefined;\n${await response.text()}`,
      });
    });
    const practice = await noStorage.newPage();
    await ready(practice, origin, 'webgl2');
    await recordState(practice, 'unavailable');
    await startScripted(practice);
    await practice.waitForFunction(() => Number(document.querySelector('#shots')?.textContent?.split('/')[1]) > 0);
    assert.equal(await practice.locator('#export-session').isDisabled(), true);
    await practice.locator('#stop-session').click();
    await practice.waitForFunction(() => document.querySelector('#record-status')?.textContent.includes('Practice ended'));
    await practice.locator('#screen-results').waitFor();
    await noStorage.close();

    await page.goto(testURL(origin, 'none'));
    await page.waitForFunction(() => document.querySelector('#render-status')?.dataset.backend === 'none');
    await page.locator('[data-section="system-storage"]').press('Enter');
    const storage = page.locator('#system-storage');
    await storage.waitFor();
    assert.ok(await storage.evaluate(element => element === document.activeElement));
    assert.equal(await page.locator('#start-session').isDisabled(), true);
    await openScreen(page, 'results');
    assert.equal(await page.locator('#import-session').isEnabled(), true);
    await openScreen(page, 'settings');
    assert.match(await page.locator('#distance').textContent(), /cm\/360°/);
    console.log(JSON.stringify({ name: 'degradation', gpuFallback: fallback.backend, practice: true, noGpuTools: true }));
  } finally {
    await browser.close();
  }
}

async function pointerPractice(origin) {
  const browser = await launch('chromium', 'webgl2', { headed: true });
  try {
    const { page } = await createContext(browser);
    await page.addInitScript(() => {
      // Exercise the refusal path regardless of the virtual mouse's capabilities.
      const requestPointerLock = Element.prototype.requestPointerLock;
      Element.prototype.requestPointerLock = function (options) {
        if (options?.unadjustedMovement) {
          return Promise.reject(new DOMException('Unadjusted movement unavailable', 'NotSupportedError'));
        }
        return requestPointerLock.call(this);
      };
    });
    await ready(page, origin, 'webgl2');
    await page.locator('#screen-home').waitFor();
    const practice = page.locator('#practice-pointer');
    assert.equal(await practice.textContent(), 'Play');
    await practice.click();
    await page.waitForFunction(
      () => document.querySelector('#pointer-capability')?.textContent.includes('Unadjusted movement refused'),
    );
    assert.equal(await page.evaluate(() => document.pointerLockElement === null), true);
    await page.locator('#screen-home').waitFor();
    // A separate trusted automation click supplies a fresh activation for adjusted lock.
    await practice.click();
    await recordState(page, 'practice');
    await page.locator('#training').waitFor();
    assert.match(await page.locator('#pointer-capability').textContent(), /Adjusted movement/);
    assert.equal(await page.evaluate(() => document.pointerLockElement?.tagName), 'CANVAS');
    // Let the lock-acquiring click finish and the practice renderer advance before firing.
    await page.waitForFunction(() => new Promise(resolve => {
      requestAnimationFrame(() => requestAnimationFrame(() => resolve(true)));
    }));
    const { width, height } = page.viewportSize();
    await page.mouse.move(width / 2 + 20, height / 2);
    await page.mouse.down();
    await page.mouse.up();
    await page.waitForFunction(() => Number(document.querySelector('#shots')?.textContent?.split('/')[1]) > 0);
    await page.evaluate(() => document.exitPointerLock());
    await recordState(page, 'idle');
    await page.locator('#screen-results').waitFor();
    assert.match(await page.locator('#record-status').textContent(), /Mouse practice ended/);
    const shots = await page.locator('#shots').textContent();
    assert.match(shots, /\/ 1$/);
    assert.equal(await page.evaluate(() => window.kineforge.recordingId()), null);
    const sessionCount = await page.evaluate(async () => {
      const opfs = await navigator.storage.getDirectory();
      try {
        const recordings = await opfs.getDirectoryHandle('kineforge-recordings');
        let count = 0;
        for await (const entry of recordings.values()) if (entry.kind === 'directory') count++;
        return count;
      } catch (error) {
        if (error.name === 'NotFoundError') return 0;
        throw error;
      }
    });
    assert.equal(sessionCount, 0);
    console.log(JSON.stringify({ name: 'pointer-practice', adjusted: true, shots, sessionCount }));
  } finally {
    await browser.close();
  }
}

async function fullscreenLayout(origin) {
  const browser = await launch('chromium', 'webgl2');
  try {
    const { context, page } = await createContext(browser);
    await ready(page, origin, 'webgl2');
    await startScripted(page);
    await recordState(page, 'recording');
    const normal = await page.locator('#arena').boundingBox();
    assert.ok(normal.width > 1200, 'desktop arena should use the available width');
    const toggle = page.locator('#toggle-fullscreen');
    await toggle.click();
    await page.waitForFunction(() => document.fullscreenElement?.id === 'training');
    assert.equal(await toggle.textContent(), 'Exit fullscreen');
    assert.equal(await page.locator('#shots').isVisible(), true);
    assert.equal(await page.locator('#stop-session').isEnabled(), true);
    await toggle.click();
    await page.waitForFunction(() => !document.fullscreenElement);
    await recordState(page, 'recording');
    await stopRecording(page);
    await context.close();

    const embedded = await browser.newContext({ viewport: { width: 390, height: 844 } });
    await embedded.addInitScript(() => {
      Element.prototype.requestFullscreen = () => Promise.reject(new Error('Fullscreen disallowed'));
    });
    const narrow = await embedded.newPage();
    await ready(narrow, origin, 'webgl2');
    await startScripted(narrow);
    await recordState(narrow, 'recording');
    const mobile = await narrow.locator('#arena').boundingBox();
    assert.ok(mobile.height >= 280, 'mobile arena should have a usable height');
    await stopRecording(narrow);
    await narrow.locator('#analyze-session').click();
    await narrow.locator('#flick-analysis').waitFor();
    assert.ok(await narrow.locator('#saved-sessions').evaluate(menu =>
      menu.getBoundingClientRect().right <= menu.closest('.panel').getBoundingClientRect().right));
    assert.equal(await narrow.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
    await openScreen(narrow, 'settings');
    await narrow.getByRole('tab', { name: 'Mouse' }).press('ArrowRight');
    const video = narrow.getByRole('tab', { name: 'Video' });
    assert.equal(await video.getAttribute('aria-selected'), 'true');
    assert.ok(await video.evaluate(element => element === document.activeElement));
    const preview = narrow.locator('#video-fullscreen');
    await preview.click();
    await narrow.locator('#training.training-expanded').waitFor();
    assert.equal(await narrow.locator('#trainer-panels').evaluate(panel => panel.inert), true);
    await narrow.locator('#toggle-fullscreen').press('Escape');
    await narrow.locator('#screen-settings').waitFor();
    assert.equal(await narrow.locator('#trainer-panels').evaluate(panel => panel.inert), false);
    await preview.click();
    await narrow.locator('#training.training-expanded').waitFor();
    await narrow.locator('#game-back').click();
    await narrow.locator('#screen-settings').waitFor();
    assert.equal(await narrow.locator('#training').isVisible(), false);
    console.log(JSON.stringify({ name: 'fullscreen', width: normal.width, mobileHeight: mobile.height, embeddedFallback: true }));
  } finally {
    await browser.close();
  }
}

async function tracking(origin, scratch) {
  for (const [engine, backend, id] of [
    ['chromium', 'webgpu', 'tracking.smooth'],
    ['firefox', 'webgl2', 'tracking.reactive'],
  ]) {
    const browser = await launch(engine, backend);
    try {
      const { context, page } = await createContext(browser);
      const status = await ready(page, origin, backend);
      assert.equal(status.backend, backend, status.error);
      await selectScenario(page, id);
      await startScripted(page);
      await recordState(page, 'recording');
      assert.ok(await page.locator('#tracking-hud').isVisible());
      await page.waitForFunction(() => document.querySelector('#tracking-time').textContent !== '—');
      await delay(2400);
      await stopRecording(page);
      await page.locator('#analyze-session').click();
      await page.locator('#tracking-analysis').waitFor();
      const archive = await save(page, scratch, id);
      const directory = runCli('unpack', archive, `${scratch}/native`);
      const native = JSON.parse(runCli('analyze', directory));
      assert.ok(native.summary.samples > 1000);
      assert.ok(native.summary.time_on_target > 0);
      assert.ok(native.summary.lag_ns >= 60e6 && native.summary.lag_ns <= 120e6, 'expected the scripted delay');
      assert.ok(native.summary.lag_correlation > 0.9);
      const reader = await context.newPage({ viewport: { width: 390, height: 844 } });
      await ready(reader, origin, backend);
      await openScreen(reader, 'results');
      await reader.locator('#import-session').setInputFiles(archive);
      await reader.locator('#import-result[data-state=complete]').waitFor();
      assert.match(await reader.locator('#import-result').textContent(), /bit-identical replay/);
      await reader.locator('#tracking-analysis').waitFor();
      assert.ok(await reader.locator('#lag-chart').getByRole('img').isVisible());
      const report = await reader.evaluate(async () => {
        const entry = document.querySelector('script[type="module"]').src;
        const bindings = await import(new URL('./pkg/kf_web.js', entry));
        const bytes = await document.querySelector('#import-session').files[0].arrayBuffer();
        return JSON.parse(bindings.inspect_session(new Uint8Array(bytes))).tracking;
      });
      assertJsonClose(report, native, 'tracking');
      assert.equal(await reader.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
      console.log(JSON.stringify({ engine, backend, id, summary: report.summary }));
      await context.close();
    } finally {
      await browser.close();
    }
  }
}

async function scenarioRendering(origin) {
  const browser = await launch('chromium', 'webgl2');
  try {
    const { context, page } = await createContext(browser);
    const status = await ready(page, origin, 'webgl2');
    assert.equal(status.backend, 'webgl2', status.error);
    const scenario = page.locator('#scenario');
    const ids = await scenario.locator('option').evaluateAll(options => options.map(option => option.value));
    assert.equal(ids.length, 8);
    const time = page.locator('#demo-time');
    const toggle = page.locator('#demo-toggle');
    const guide = page.locator('#demo-guide');
    const waitForDemo = () => page.waitForFunction(() => document.querySelector('#demo-time').valueAsNumber > 0);
    await waitForDemo();
    await toggle.click();
    assert.equal(await toggle.getAttribute('aria-label'), 'Resume demo');
    await time.fill('4');
    const hits = await page.locator('#demo-stats').textContent();
    assert.match(hits, /^[1-9]\d* hits$/);
    await time.fill('0');
    assert.equal(await page.locator('#demo-stats').textContent(), '0 hits');
    await time.fill('4');
    assert.equal(await page.locator('#demo-stats').textContent(), hits);
    await guide.click();
    assert.equal(await page.locator('#demo-diagram').isVisible(), true);
    assert.equal(await toggle.isDisabled(), true);
    await guide.click();
    assert.equal(await time.inputValue(), '4');
    await time.fill('12');
    assert.equal(await toggle.getAttribute('aria-label'), 'Replay demo');
    await toggle.click();
    await waitForDemo();
    assert.ok(Number(await time.inputValue()) < 4);
    await page.locator('#demo-restart').click();
    assert.equal(await page.evaluate(() => window.kineforge.recordingId()), null);
    assert.equal(await page.evaluate(() => document.pointerLockElement), null);
    await recordState(page, 'idle');
    for (const id of ids) {
      await selectScenario(page, id);
      await waitForDemo();
      assert.equal(await toggle.getAttribute('aria-label'), 'Pause demo');
      assert.equal(await page.locator('#demo-diagram').isVisible(), false);
      assert.equal(await page.locator('#home-scenario').textContent(), await scenario.locator('option:checked').textContent());
      await startScripted(page);
      await recordState(page, 'recording');
      await page.waitForFunction(tracks => tracks
        ? document.querySelector('#tracking-time').textContent !== '—'
        : Number(document.querySelector('#shots').textContent.split('/')[1]) > 0,
      id.startsWith('tracking.'));
      await stopRecording(page);
      assert.equal(await page.locator('#render-status').getAttribute('data-backend'), 'webgl2', id);
    }
    console.log(JSON.stringify({ name: 'scenarios', ids }));
    await context.close();
  } finally {
    await browser.close();
  }
}

async function size() {
  const { backend, raw_bytes, brotli_bytes, gzip_bytes, files } = JSON.parse(
    await readFile(join(dist, 'build-info.json'), 'utf8'),
  );
  assert.ok(Object.keys(files).some(path => path.endsWith('.wasm')), 'built site is missing Wasm');
  console.log(JSON.stringify({ name: 'W1', backend, raw_bytes, brotli_bytes, gzip_bytes }));
  assert.ok(brotli_bytes <= 6_000_000, 'Brotli transfer exceeds W1 hard ceiling');
  assert.ok(gzip_bytes <= 6_000_000, 'gzip transfer exceeds W1 hard ceiling');
}

function summary(values) {
  const sorted = values.slice().sort((left, right) => left - right);
  const middle = Math.floor(sorted.length / 2);
  return {
    medianMs: sorted.length % 2 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2,
    maxMs: sorted.at(-1),
  };
}

async function benchmark(origin) {
  const runs = Number(process.env.KF_WEB_RUNS || 20);
  assert.ok(Number.isInteger(runs) && runs > 0);
  const browser = await launch('chromium', 'webgpu', { headed: process.env.KF_WEB_HEADED === '1' });
  const cold = [];
  const cached = [];
  try {
    for (let run = 0; run < runs; run++) {
      const { context, page } = await createContext(browser);
      try {
        const cdp = await context.newCDPSession(page);
        await cdp.send('Network.enable');
        await cdp.send('Network.emulateNetworkConditions', {
          offline: false,
          latency: 0,
          downloadThroughput: 50_000_000 / 8,
          uploadThroughput: 50_000_000 / 8,
        });
        const first = await ready(page, origin, 'webgpu');
        assert.equal(first.backend, 'webgpu');
        cold.push(first.interactiveMs);
        await page.evaluate(() => navigator.serviceWorker.ready.then(() => undefined));
        // Force the repeat visit to use the service-worker cache; there is no server fallback.
        await context.setOffline(true);
        const second = await ready(page, origin, 'webgpu');
        assert.equal(second.backend, 'webgpu');
        assert.equal(await page.evaluate(() => Boolean(navigator.serviceWorker.controller)), true);
        cached.push(second.interactiveMs);
      } finally {
        await context.close();
      }
    }
    const w2 = summary(cold);
    const w3 = summary(cached);
    console.log(JSON.stringify({ name: 'W2', runs, ...w2 }));
    console.log(JSON.stringify({ name: 'W3', runs, ...w3 }));
    assert.ok(w2.maxMs <= 4000, 'cold startup exceeds W2 ceiling');
    assert.ok(w3.maxMs <= 1500, 'cached startup exceeds W3 ceiling');
  } finally {
    await browser.close();
  }
}

const mode = process.argv[2];
if (!['smoke', 'benchmark', 'size'].includes(mode)) throw new Error('use smoke, benchmark, or size');
if (mode === 'size') {
  await size();
} else {
  const server = await startServer();
  const scratch = await mkdtemp(join(tmpdir(), 'kf-web-check-'));
  try {
    if (mode === 'smoke') {
      const requested = process.argv.slice(3);
      for (const profile of profiles) {
        if (requested.length === 0 || requested.includes(profile.name)) {
          await smoke(profile, server.origin, scratch);
        }
      }
      if (requested.length === 0 || requested.includes('quota')) await quota(server.origin, scratch);
      if (requested.length === 0 || requested.includes('degradation')) await degradation(server.origin);
      if (requested.length === 0 || requested.includes('pointer-practice')) await pointerPractice(server.origin);
      if (requested.length === 0 || requested.includes('fullscreen')) await fullscreenLayout(server.origin);
      if (requested.length === 0 || requested.includes('scenarios')) await scenarioRendering(server.origin);
      if (requested.length === 0 || requested.includes('tracking')) await tracking(server.origin, scratch);
    } else {
      await benchmark(server.origin);
    }
  } finally {
    await server.stop();
    await rm(scratch, { recursive: true, force: true });
  }
}
