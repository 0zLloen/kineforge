# KineForge on the web

Build with the Rust `wasm32-unknown-unknown` target, Python 3.11+, Node, and the
`wasm-bindgen` executable version pinned in `Cargo.lock`. The build accepts an
explicit `--wasm-bindgen` path and an optional `--wasm-opt` path.

```sh
python3 web/build.py --wasm-bindgen /path/to/wasm-bindgen
python3 web/serve.py
```

Open `http://127.0.0.1:8000/`. The loopback server uses the same isolation and
content-security headers as the static build. `--no-isolation` omits COOP and
COEP for timing comparisons. `--port 0` binds an available port and prints its URL.

`web/dist` is the Cloudflare Pages static output directory. Its `_headers` applies
the required policies without a server-side function. The build hashes the asset
directory, including the Wasm and generated bindings. The service worker caches
that version for offline use and lets an update wait while the previous version
has open tabs.

### GitHub Pages demo

The public demo is served from `codex/m8-pages`. That branch contains the
built HTML, service worker, versioned assets, and `.nojekyll`. GitHub Pages
uses its own response headers, so the trainer reports reduced timing
precision. [Live demo](https://0zlloen.github.io/kineforge/) · [Pages publishing source](https://docs.github.com/en/pages/getting-started-with-github-pages/configuring-a-publishing-source-for-your-github-pages-site)

The default build supports WebGPU and WebGL2. Use `--backend webgpu` or
`--backend webgl2` with a separate `--output` directory to compare their transfer
sizes in `build-info.json`.

Run a **scripted trial** to exercise recording and exact replay. **Practice with
mouse** requires explicit Pointer Lock and keeps practice off the recording
path. The app reports an adjusted lock and offers an explicit fallback when
unadjusted movement is refused.

Session logs are stored in the browser's origin-private filesystem. Use the
trainer's export action to keep a `.kfz` archive outside browser storage. The
trainer can report missing unexported logs while its separate local index is
available. Clearing all site data removes that index along with the logs. The
native CLI can unpack an archive and replay its log. The browser archive
bridge currently accepts files up to 64 MiB.

```sh
cargo run --locked -p kf-cli -- unpack session.kfz /path/to/local/data
cargo run --locked -p kf-cli -- replay /path/to/local/data/sessions/<session-id>/raw.kflog
```
