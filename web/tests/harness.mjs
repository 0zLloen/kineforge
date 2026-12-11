import { once } from 'node:events';
import { spawn } from 'node:child_process';
import { createRequire } from 'node:module';
import { resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';

const require = createRequire(import.meta.url);
const { chromium, firefox } = require(process.env.PLAYWRIGHT_MODULE || 'playwright');

export const root = fileURLToPath(new URL('../..', import.meta.url));
export const dist = resolve(process.env.KF_WEB_DIST || `${root}/web/dist`);
export const cli = resolve(process.env.KF_CLI || `${root}/target/debug/kf-cli`);

export async function launch(engine, backend, { headed = false } = {}) {
  if (engine === 'firefox') {
    return firefox.launch({
      headless: !headed && process.env.KF_WEB_FIREFOX_HEADED !== '1',
      firefoxUserPrefs: { 'webgl.force-enabled': true, 'dom.webgpu.enabled': false },
    });
  }
  const args = ['--use-angle=swiftshader', '--enable-unsafe-swiftshader'];
  if (backend === 'webgpu') {
    // Match Chromium's software Vulkan lane for its WebGPU pixel tests.
    args.push('--enable-unsafe-webgpu', '--enable-features=Vulkan',
      '--use-webgpu-adapter=swiftshader', '--use-vulkan=swiftshader', '--disable-vulkan-surface');
  } else {
    args.push('--disable-webgpu');
  }
  return chromium.launch({
    headless: !headed,
    executablePath: process.env.CHROMIUM_EXECUTABLE || undefined,
    args,
  });
}

export async function startServer() {
  const process = spawn('python3', [`${root}/web/serve.py`, '--port', '0', '--directory', dist], {
    stdio: ['ignore', 'pipe', 'inherit'],
  });
  const closed = once(process, 'close');
  // The promise also rejects on a spawn error. It is awaited below and by stop().
  closed.catch(() => {});
  const lines = createInterface({ input: process.stdout });
  try {
    const origin = await Promise.race([
      once(lines, 'line').then(([line]) => new URL(line.trim()).origin),
      closed.then(([code]) => { throw new Error(`static preview exited with ${code}`); }),
    ]);
    // Keep draining request logs if the preview server writes them on stdout.
    return {
      origin,
      async stop() {
        process.kill();
        await closed;
        lines.close();
      },
    };
  } catch (error) {
    process.kill();
    lines.close();
    throw error;
  }
}

export function testURL(origin, backend) {
  return `${origin}/?test=1&backend=${backend}`;
}
