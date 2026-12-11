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
  return {
    frames: replay.frames,
    shots: replay.compared.sim_shot,
    stateHash: replay.state_hash,
    rafHz: inspection.session_end.raf_hz_measured,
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
    await page.locator('#start-session').click();
    await recordState(page, 'recording');
    await page.waitForTimeout(1400); // Full live scripted frames including shots.
    await page.locator('#stop-session').click();
    await recordState(page, 'complete');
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
    await reader.locator('#import-session').setInputFiles(archive);
    await reader.waitForFunction(
      () => document.querySelector('#import-result')?.dataset.state === 'complete',
    );
    assert.match(await reader.locator('#import-result').textContent(), /bit-identical replay/);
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
    await page.locator('#start-session').click();
    await recordState(page, 'recording');
    await recordingSize(page, 8192);
    const cdp = await context.newCDPSession(page);
    const { usage } = await cdp.send('Storage.getUsageAndQuota', { origin });
    // Give the file less than a group of headroom while preserving the recorder's reserve.
    await cdp.send('Storage.overrideQuotaForOrigin', { origin, quotaSize: Math.ceil(usage) + 32 });
    await recordState(page, 'storage_error');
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
    await practice.locator('#start-session').click();
    await practice.waitForFunction(() => Number(document.querySelector('#shots')?.textContent?.split('/')[1]) > 0);
    assert.equal(await practice.locator('#export-session').isDisabled(), true);
    await practice.locator('#stop-session').click();
    await practice.waitForFunction(() => document.querySelector('#record-status')?.textContent.includes('Practice ended'));
    await noStorage.close();

    await page.goto(testURL(origin, 'none'));
    await page.waitForFunction(() => document.querySelector('#render-status')?.dataset.backend === 'none');
    assert.equal(await page.locator('#start-session').isDisabled(), true);
    assert.equal(await page.locator('#import-session').isEnabled(), true);
    assert.match(await page.locator('#distance').textContent(), /cm\/360°/);
    console.log(JSON.stringify({ name: 'degradation', gpuFallback: fallback.backend, practice: true, noGpuTools: true }));
  } finally {
    await browser.close();
  }
}

async function pointerPractice(origin) {
  const browser = await launch('chromium', 'webgl2');
  try {
    const { context, page } = await createContext(browser);
    await ready(page, origin, 'webgl2');
    const practice = page.locator('#practice-pointer');
    await practice.click();
    await page.waitForFunction(
      () => document.querySelector('#pointer-capability')?.textContent.includes('Unadjusted movement refused'),
    );
    assert.equal(await page.evaluate(() => document.pointerLockElement === null), true);
    // A separate trusted automation click supplies a fresh activation for adjusted lock.
    await practice.click();
    await recordState(page, 'practice');
    assert.match(await page.locator('#pointer-capability').textContent(), /Adjusted movement/);
    assert.equal(await page.evaluate(() => document.pointerLockElement?.tagName), 'CANVAS');
    const cdp = await context.newCDPSession(page);
    const { width, height } = page.viewportSize();
    const x = width / 2;
    const y = height / 2;
    await cdp.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: x + 20, y });
    await cdp.send('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'left', buttons: 1, clickCount: 1 });
    await cdp.send('Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button: 'left', buttons: 0, clickCount: 1 });
    await page.waitForFunction(() => Number(document.querySelector('#shots')?.textContent?.split('/')[1]) > 0);
    await page.evaluate(() => document.exitPointerLock());
    await recordState(page, 'idle');
    assert.match(await page.locator('#record-status').textContent(), /Mouse practice ended/);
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
    console.log(JSON.stringify({ name: 'pointer-practice', adjusted: true, shots: await page.locator('#shots').textContent(), sessionCount }));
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
    } else {
      await benchmark(server.origin);
    }
  } finally {
    await server.stop();
    await rm(scratch, { recursive: true, force: true });
  }
}
