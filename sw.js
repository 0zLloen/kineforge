const cacheName = "kineforge-" + "0a94eb3af5cb64c2";
const shell = new URL("./", self.location.href);
const indexPath = new URL("./index.html", shell).pathname;
const assets = new Set(["./assets/0a94eb3af5cb64c2/app.js","./assets/0a94eb3af5cb64c2/demo.js","./assets/0a94eb3af5cb64c2/fonts/barlow-bold.ttf","./assets/0a94eb3af5cb64c2/fonts/barlow-medium.ttf","./assets/0a94eb3af5cb64c2/fonts/barlow-semibold.ttf","./assets/0a94eb3af5cb64c2/fonts/pt-mono.ttf","./assets/0a94eb3af5cb64c2/licenses.txt","./assets/0a94eb3af5cb64c2/odd.js","./assets/0a94eb3af5cb64c2/offline.js","./assets/0a94eb3af5cb64c2/pkg/kf_web.js","./assets/0a94eb3af5cb64c2/pkg/kf_web_bg.wasm","./assets/0a94eb3af5cb64c2/pointer.js","./assets/0a94eb3af5cb64c2/results.js","./assets/0a94eb3af5cb64c2/room.js","./assets/0a94eb3af5cb64c2/signal-tokens.css","./assets/0a94eb3af5cb64c2/storage-worker.js","./assets/0a94eb3af5cb64c2/storage.js","./assets/0a94eb3af5cb64c2/styles.css"].map((asset) => new URL(asset, shell).href));

self.addEventListener("install", (event) => {
  event.waitUntil((async () => {
    const cache = await caches.open(cacheName);
    // Cloudflare Pages serves the root directly and may redirect index.html.
    await cache.addAll([shell.href, ...assets].map((url) => new Request(url, { cache: "reload" })));
  })());
});

self.addEventListener("activate", (event) => {
  event.waitUntil((async () => {
    for (const name of await caches.keys()) {
      if (name.startsWith("kineforge-") && name !== cacheName) await caches.delete(name);
    }
    await self.clients.claim();
  })());
});

self.addEventListener("fetch", (event) => {
  const { request } = event;
  if (request.method !== "GET") return;
  const url = new URL(request.url);
  if (url.origin !== self.location.origin) return;
  if (request.mode === "navigate" && (url.pathname === shell.pathname || url.pathname === indexPath)) {
    // Keep this worker's precached shell paired with its own immutable assets.
    // A newer network response installs its own cache with the next worker.
    event.respondWith(fetch(request).catch(async () => (await caches.open(cacheName)).match(shell.href)));
  } else if (assets.has(url.href)) {
    event.respondWith((async () => (await (await caches.open(cacheName)).match(request)) || fetch(request))());
  }
});
