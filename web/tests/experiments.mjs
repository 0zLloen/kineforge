import { execFileSync } from 'node:child_process';
import { once } from 'node:events';
import { readFile, readlink } from 'node:fs/promises';
import { createServer } from 'node:http';
import { launch } from './harness.mjs';

const virtual = process.argv.includes('--virtual-x');
let display;
if (virtual) {
  display = process.env.DISPLAY;
  const number = /^:([0-9]+)$/.exec(display)?.[1];
  if (!number || !process.env.XAUTHORITY) throw new Error('use an authenticated local xvfb-run display');
  const pid = (await readFile(`/tmp/.X${number}-lock`, 'utf8')).trim();
  if (!/^\d+$/.test(pid) || !(await readlink(`/proc/${pid}/exe`)).endsWith('/Xvfb')) {
    throw new Error('refusing to synthesize browser Escape outside Xvfb');
  }
}

function sendVirtualEscape() {
  // XTest here is scoped to the Xvfb instance verified above. Protocol-level
  // keyboard events cannot exercise the browser UI's native Escape handler.
  execFileSync('python3', ['-c', `
import ctypes as C
import sys
x11 = C.CDLL('libX11.so.6')
xtst = C.CDLL('libXtst.so.6')
x11.XOpenDisplay.argtypes = [C.c_char_p]
x11.XOpenDisplay.restype = C.c_void_p
x11.XKeysymToKeycode.argtypes = [C.c_void_p, C.c_ulong]
x11.XSync.argtypes = [C.c_void_p, C.c_int]
x11.XCloseDisplay.argtypes = [C.c_void_p]
xtst.XTestFakeKeyEvent.argtypes = [C.c_void_p, C.c_uint, C.c_int, C.c_ulong]
display = x11.XOpenDisplay(sys.argv[1].encode())
if not display:
    raise SystemExit('cannot open the isolated Xvfb display')
key = x11.XKeysymToKeycode(display, 0xff1b)  # XK_Escape
if not key:
    raise SystemExit('virtual display has no Escape keycode')
for pressed in (1, 0):
    if not xtst.XTestFakeKeyEvent(display, key, pressed, 0):
        raise SystemExit('XTest rejected Escape on the isolated display')
x11.XSync(display, 0)
x11.XCloseDisplay(display)
`, display]);
}

// Probe only a new loopback document in a clean browser context. Automation
// sends browser events directly; it neither moves nor captures an OS pointer.
const server = createServer((request, response) => {
  response.setHeader('content-type', 'text/html; charset=utf-8');
  if (request.url === '/isolated') {
    response.setHeader('cross-origin-opener-policy', 'same-origin');
    response.setHeader('cross-origin-embedder-policy', 'require-corp');
  }
  response.end('<!doctype html><meta charset=utf-8><title>KineForge clock probe</title>'
    + '<button id=target>Request pointer lock for this synthetic probe</button>');
});
server.listen(0, '127.0.0.1');
await once(server, 'listening');
const origin = `http://127.0.0.1:${server.address().port}`;

async function installPointerProbe(page) {
  await page.evaluate(() => {
    const target = document.querySelector('#target');
    window.pointerProbe = { trials: [], raw: true };
    target.addEventListener('click', event => {
      const trial = {
        startMs: performance.now(),
        trusted: event.isTrusted,
        activation: navigator.userActivation.isActive,
        unadjusted: window.pointerProbe.raw,
        error: null,
        event: null,
        done: false,
      };
      window.pointerProbe.trials.push(trial);
      function finish(result) {
        trial.result = result;
        trial.done = true;
        document.removeEventListener('pointerlockchange', changed);
        document.removeEventListener('pointerlockerror', failed);
      }
      function changed() {
        trial.event = 'pointerlockchange';
        finish(document.pointerLockElement === target ? 'locked' : 'released');
      }
      function failed() {
        trial.event = 'pointerlockerror';
        finish('error');
      }
      document.addEventListener('pointerlockchange', changed);
      document.addEventListener('pointerlockerror', failed);
      try {
        const pending = target.requestPointerLock({ unadjustedMovement: trial.unadjusted });
        trial.promise = Boolean(pending?.then);
        pending?.catch(error => {
          trial.error = error.name;
          finish('error');
        });
      } catch (error) {
        trial.error = error.name;
        finish('error');
      }
    });
  });
}

async function requestLock(page, unadjusted) {
  const count = await page.evaluate(raw => {
    window.pointerProbe.raw = raw;
    return window.pointerProbe.trials.length;
  }, unadjusted);
  await page.locator('#target').click();
  await page.waitForFunction(count => window.pointerProbe.trials[count]?.done, count, { timeout: 3000 });
  return page.evaluate(count => window.pointerProbe.trials[count], count);
}

async function release(page) {
  await page.evaluate(() => document.exitPointerLock());
  await page.waitForFunction(() => document.pointerLockElement === null);
}

async function pointerProbe(page) {
  await page.goto(`${origin}/isolated`);
  await installPointerProbe(page);
  const raw = await requestLock(page, true);
  if (raw.result === 'locked') await release(page);
  const adjusted = await requestLock(page, false);
  if (adjusted.result !== 'locked') {
    return { raw, adjusted, relock: { escapeReleased: false, burst: [] } };
  }
  if (virtual) {
    await page.bringToFront();
    sendVirtualEscape();
  } else {
    await page.keyboard.press('Escape');
  }
  const escapeReleased = await page.waitForFunction(
    () => document.pointerLockElement === null, null, { timeout: 1000 },
  ).then(() => true, () => false);
  const afterEscape = escapeReleased ? await requestLock(page, false) : null;
  let afterCooldown = null;
  if (afterEscape?.result === 'error') {
    await page.waitForTimeout(1300);
    afterCooldown = await requestLock(page, false);
  }
  if (!escapeReleased || afterEscape?.result === 'locked' || afterCooldown?.result === 'locked') {
    await release(page);
  }
  const burst = [];
  for (let attempt = 0; attempt < 12; attempt++) {
    const trial = await requestLock(page, false);
    burst.push(trial);
    if (trial.result === 'locked') await release(page);
  }
  return { raw, adjusted, relock: { escapeReleased, afterEscape, afterCooldown, burst } };
}

async function clockProbe(page, iso) {
  await page.goto(`${origin}/${iso ? 'isolated' : 'plain'}`);
  // Capture a trusted event clock grid from browser-driven movement, then also
  // measure the lower bound without Playwright's scheduling delay.
  await page.evaluate(() => {
    window.pointerTimes = [];
    document.addEventListener('pointermove', event => {
      if (event.isTrusted) window.pointerTimes.push(event.timeStamp);
    });
  });
  for (let i = 0; i < 160; i++) await page.mouse.move(10 + i % 30, 30 + i % 5);
  return page.evaluate(() => {
    function steps(values) {
      const common = new Map();
      let min = Infinity;
      for (let i = 1; i < values.length; i++) {
        const step = Math.round((values[i] - values[i - 1]) * 10_000) / 10;
        if (step <= 0) continue;
        min = Math.min(min, step);
        common.set(step, (common.get(step) || 0) + 1);
      }
      return {
        samples: values.length,
        minStepUs: Number.isFinite(min) ? min : null,
        frequentStepsUs: [...common].sort((a, b) => b[1] - a[1]).slice(0, 5),
      };
    }
    const now = [];
    const event = [];
    // Bound the CPU-only probe even for coarse clocks.
    const end = performance.now() + 80;
    for (let i = 0; i < 200_000 && performance.now() < end; i++) {
      now.push(performance.now());
      event.push(new Event('kineforge-clock-probe').timeStamp);
    }
    return {
      isolated: crossOriginIsolated,
      timing: steps(now),
      eventTimeStamp: steps(event),
      trustedPointer: steps(window.pointerTimes),
    };
  });
}

try {
  for (const engine of ['chromium', 'firefox']) {
    const browser = await launch(engine, 'webgl2', { headed: virtual });
    try {
      const page = await browser.newPage();
      const pointer = await pointerProbe(page);
      const browserVersion = browser.version();
      console.log(JSON.stringify({ experiment: 'X-B1', engine, browserVersion,
        raw: pointer.raw, adjusted: pointer.adjusted }));
      console.log(JSON.stringify({ experiment: 'X-B7', engine, browserVersion, virtual, ...pointer.relock }));
      for (const iso of [false, true]) {
        const result = await clockProbe(page, iso);
        console.log(JSON.stringify({ experiment: 'X-B5', engine, browserVersion, ...result }));
      }
    } finally {
      await browser.close();
    }
  }
} finally {
  server.close();
}
