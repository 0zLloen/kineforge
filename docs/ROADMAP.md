# ROADMAP — KineForge

Date: 2026-11-14. Ordered by dependency. Each milestone is small, measurable
and ends with explicit acceptance criteria; nothing after M0 starts until the
architecture is approved. "H1" etc. refer to hardware classes in
[PERFORMANCE_PLAN.md](PERFORMANCE_PLAN.md); "E*n*" to [EXPERIMENT_PLAN.md](EXPERIMENT_PLAN.md).

## Track map

| Requested track | Milestones |
|---|---|
| Foundational research | M0 |
| Cross-target Rust/WASM CI builds | M1 (and every later milestone) |
| Core libraries | M2, M3 |
| Telemetry | M4 |
| Simulation | M5 |
| Browser input & GPU capability detection | M6b, M8 |
| Minimal prototype | M7 (native slice) + M8 (web slice) |
| Rendering | M7 |
| Web version on static hosting | M8 |
| Browser telemetry export/import & local-first persistence | M4 (format), M8 (OPFS, export/import) |
| Analytics | M9 |
| Aim training | M10 |
| Calibration | M11 |
| Measurement tooling | M12 |
| Release | M13 |
| Future extensions | §F |

---

## M0 — Foundational research ✅ (this deliverable)

Acceptance: the ten documents exist; decisive claims verified against primary sources; open questions listed with verification procedures; **your review and approval of STACK_DECISION.md and ARCHITECTURE.md** (approved 2026-11-22); answers to STACK_DECISION.md §6 — items 2, 4, 5, 7 and 8 still open, each needed only by the milestone that uses it (web accessibility and hosting: M8; name: before any public repo or package; Aimlabs: AL-E experiments only; ODD questions: M2/M11).

## M1 — Toolchain, workspace, cross-target CI ✅

**Status 2026-11-22: ✅ done.** Toolchain installed (rustup, Rust 1.100.0); workspace, lint gates, canary, reproducibility check, cargo-deny policy and CI workflow in place. First CI run on GitHub (`0zLloen/kineforge`, run 45029978914, commit `bc0fd9d`) green on all six runners (`ubuntu-24.04`, `ubuntu-24.04-arm`, `windows-2025`, `windows-11-arm`, `macos-15`, `macos-15-intel`) plus the wasm32/no_std/canary/reproducibility job and cargo-deny.

- With your permission: install rustup and the pinned toolchain (+ `wasm32-unknown-unknown`, `thumbv7em-none-eabihf` targets).
- Git repository, workspace with `kf-core` and `kf-dirgain` only (empty APIs are not created ahead of need).
- CI on `ubuntu-24.04`, `ubuntu-24.04-arm`, `windows-2025`, `windows-11-arm`, `macos-15` (arm64), `macos-15-intel`: fmt, clippy (incl. `disallowed_methods` for non-deterministic float functions in core crates), tests; `cargo check --target wasm32-unknown-unknown` for portable crates; `--target thumbv7em-none-eabihf` for `kf-dirgain`; cargo-deny (licence allow-list + advisories).

**Acceptance:** CI green on all six runners; a deliberate `f64::sin` call in `kf-core` fails clippy; a deliberate `std::fs` use in `kf-core` fails clippy (`disallowed_types`; `cargo check` for wasm32 would not catch it); a reproducibility job builds `kf-core`/`kf-dirgain` (native + wasm) twice in different directories and the SHA-256s match.

## M2 — `kf-dirgain`: bit-exact Open Directional DPI port ✅

**Status 2026-11-22: ✅ done.** All acceptance checks pass locally and in CI (run 45054329233, commit `fa66602`, green on all six native runners, the wasm32/oracle job and cargo-deny). Zero mismatches against the C engine (ODD `c177d23`) across 2592 scale vectors, 18 ported unit tests, 118 generated traces / 3909 steps, and 10⁸ compared fuzz ops + 10⁷ profile buffers; the same fixtures pass on wasm32-wasip1 under Node; `kf-dirgain` is `no_std`, zero-dependency and has no `unsafe`. The oracle lives in a separate native-only crate, `kf-dirgain-oracle` (vendored C, `gen-traces`, fuzzer), rather than a dev feature, so `kf-dirgain` keeps no build script.

- Port engine, profile (de)serialisation, CRC, capabilities (≈350 lines), `#![no_std]`, no allocation.
- Fixtures: all 2592 `scale_vectors.json` cases, the 17 C unit tests, the CRC-16 check value; **new stateful trace vectors** from a C generator (window lengths 0/1/16/31/32/64/128, every flag, 2×2, carry at ±32767/−32768, idle thresholds incl. u32 wrap, DPI switches, HID request/response pairs) — kept in KineForge unless you choose to adopt them in ODD.
- Native-only differential fuzzer against the C engine (`kf-dirgain-oracle` crate, C compiled with the `cc` crate).
- Moved to M11: the JSON ↔ bytes fixtures (OpenMouse tests 11/19) and the QMK raw-HID framing test, since profile JSON export and the `odd-hid` transport live there.

**Acceptance:** 100 % fixture pass on native, wasm32 (Node runner) and thumbv7em build; ≥10⁸ fuzz steps with zero state mismatches; no `unsafe`.

## M3 — `kf-core`: units, provenance, sensitivity mathematics ✅

**Status 2026-11-22: ✅ done.** All acceptance checks pass locally and in CI (run 45064106300, commit `fa4727c`: green on all six native runners, the wasm32/oracle job and cargo-deny; the golden hash is identical on all seven targets). Hand-computed fixtures within 2–4 ulps of 50-digit references (0.022°/count, sens 1, 800 CPI → 51.95 cm/360; Source 90° @ 4:3 → 106.26° @ 16:9; monitor distance 0 %/50 %/100 %; profile conversions such as VALORANT 0.4 → Overwatch 2 = 140/33); seeded round-trip properties; a golden hash of ≈320 000 results is bit-identical natively (debug and release) and on wasm32-wasip1. Deviations: **no `Counts` newtype** — motion values are source units × `value_scale` and are counts only when the source declares `units: counts`, so a counts type on motion fields would mislabel processed movement (`Nanos`, `Radians`, `Degrees`, `Aspect`, `ValueScale` instead); `kf-core` depends on `libm =0.2.16` for `tan`/`atan`; `InputEvent` mirrors the on-disk `input_*`/gap records (the per-event `Stamp` sketch was dropped: clock, resolution and meaning are per-source declaration facts); the other record types (`FrameRecord`, `Sim*`, `SceneView`, …) arrive with M4/M5/M7, which produce them. The profile table carries only what AIMLABS_RESEARCH.md §4 establishes (Source and Quake III VERIFIED from source at pinned commits, four COMMUNITY-ESTABLISHED yaw constants, the rest UNKNOWN) and is pinned to it by a test.

- Newtypes (counts, ns, radians), `InputLevel`/`EvidenceClass` (data provenance)/`ClaimStatus` (labels of constants)/clock-domain enums, `InputEvent`.
- Sensitivity: yaw/pitch per count, cm/360, FOV h↔v, Hor+/Vert− aspect scaling, monitor-distance matching (0 %…100 %), conversion between profiles; a profile table where every constant carries its `claim_status` and source.

**Acceptance:** hand-computed fixtures (e.g. 0.022°/count, sens 1, 800 CPI → 51.95 cm/360; Source 90° @ 4:3 → 106.26° @ 16:9); property tests (round-trip conversions); identical results native vs wasm32.

## M4 — Telemetry (`kf-telemetry`, `kf-store` native, `kf-cli` v0) ✅

**Status 2026-11-23: ✅ done.** All acceptance checks pass locally and in CI (run 45153293362, commit `45fa8eb`: green on all six native runners, the wasm32/oracle/KFLOG-parity job and cargo-deny; the golden logs read identically on all seven targets; the long fuzz with overflow checks and the Python parity run in CI). N9a on H1 (30 min, 3 × 8000 events/s + 1000 frames/s + 1000 `sim_camera`/s): 43.2 M events and 1.8 M frames recorded, zero drops, 0.37 % of one core (recorder + writer + sync threads, from `schedstat`), 35.4 B/event, the log validates. N9b: SIGKILL at a random point of the 100 ms flush cycle loses 0.1–95 ms, within 100 ms + the reported backlog; recovery writes the sidecar and leaves `raw.kflog` untouched. N9c is **modelled, not measured**: crash images cut at the writer's durable length with zero, garbage and partial tails recover with at most 1053 ms lost against the 1101 ms bound (`fsync_ms` + `chunk_flush_ms` + backlog); a VM hard reset or `dm-log-writes` replay needs root or a VM and has not been run. Fuzzing: 10⁶ mutated logs and `.kfz` archives (release, overflow checks on) plus 5000 per test run natively and on wasm32: no panics, memory and CPU stay linear. The golden logs dump byte-identically natively and on wasm32-wasip1, and `tools/read_kflog.py` matches the Rust dumps and sidecar rules. An adversarial review confirmed 44 of 58 findings, all fixed with regression tests (among them CRLF checkouts on Windows, a validator memory blow-up, quadratic gap matching, drain/switch order within a group, 16× reader buffering). Deviations: the space reserve is a 64 KiB file of random bytes, not `fallocate`; `kf-store` is a pure byte sink and the rollback after a writer drop happens in the recorder (`Recorder::writer_lost`); a memory-cap drop ends the session with `storage_error`; non-finite floats are refused when encoding; each `fdatasync` starts early by the previous one's duration so with short, steady syncs a write is durable about `fsync_ms` after it (in general within max(`fsync_ms`, longest sync) + longest sync — corrected in M5 after CI's ARM runner showed ~320 ms syncs; the writer reports the longest as `max_sync_ns`); `.kfz` members have flat names (`<table>.parquet`), `clock_sync` is exported and `trials`/`metrics` arrive with M9; cargo-deny now allows BSD-2-Clause (`zstd-sys`) and CC0-1.0 (`tiny-keccak`); the N9b test runs on Unix only. Open: a "share benchmark" export without `raw.kflog` needs a spec decision.

- KFLOG v1 writer/reader/validator/recovery; session header/end; Parquet export (native); stored-ZIP `.kfz` export/import; `FORMAT.md`; stdlib-only `read_kflog.py`.

**Acceptance:** PERFORMANCE_PLAN N9a (3 sources × 8000 events/s + frames + sim records, zero drops, ≤1 % core), N9b (SIGKILL loss ≤ 100 ms + writer backlog; recovery via sidecar, raw file untouched) and N9c (power-loss simulation ≤ 1.1 s) on H1; untrusted-input fuzzing of the reader/validator (malformed lengths, CRCs, ZIP members) finds no panics; a file written on Linux reads identically on Windows/macOS/wasm (hash); Python reader output equals Rust reader output on golden files.

## M5 — Simulation core (`kf-sim`) ✅

- Fixed-tick clock (1 kHz default), camera from integer count totals, own xoshiro256++ + samplers, analytic target trajectories, ray–sphere/box hit tests, static-flick scenario, scoring model v1, replay driver.

**Acceptance (E2, E10):** replaying a corpus at simulated frame rates 30–1000 Hz gives identical camera state; per-tick state hashes identical on x86-64 Linux, aarch64 macOS (CI) and wasm32; golden RNG vectors stable.

**Status 2026-11-26: ✅ done.** All acceptance checks pass locally and in CI (run 45874766918, commit `47773a5`: green on all six native runners, the wasm32/oracle/KFLOG-parity job and cargo-deny; the E10 corpus hashes and the E2 frame-rate test pass on all seven targets, the release-mode E10 run and N10 in the wasm32 job). E2: three corpus sessions played by a deterministic aiming bot — 1 kHz counts; 8 kHz with a directional-gain profile and pitch-clamp slams; `value_scale` 1024 with three concurrent targets, lifetimes and a time limit; all with absolute packets, wheel notches and right clicks that must not count — replayed at 30, 60, 144, 165, 240, 360, 500 and 1000 Hz and three random batchings (0.3–45 ms): the final camera **and every `sim_camera`/`sim_target`/`sim_shot` record** are bit-identical (stronger than the camera-only criterion: events interleave with ticks at their exact simulation time), and the unit totals equal the per-event camera and, without gain or clamping, the plain sums. E10: seven corpus sessions (including pause, `switch_source`, restart, abort, `next_block` and a 600 ms capped stall) pin the chained per-tick state hash and a record digest; identical in debug and release natively and on wasm32-wasip1; `kf-sim` joins the two-copy reproducible-build check. Golden RNG vectors: xoshiro256++ and splitmix64 equal the published C reference (compiled locally) and rand_xoshiro's published values; the samplers (including the unbiased integer sampler's rejection path) and the first static-flick target are pinned. Replay: `kf-cli replay` re-simulates a log group by group and compares every `sim_control`/`sim_camera`/`sim_target`/`sim_shot` record bit for bit; a live session recorded through kf-telemetry's `Recorder` (input logged before the frame that drains it) validates and replays identically, with and without gain; mismatches of every kind, corrupt and truncated logs and malformed logs are reported, not called identical. N10: a 300 s session (42 858 frames) replays in 0.11 s ≈ 2 700× real time on H1, one core, including log decoding (target ≥ 100×; CI runs it). A five-lens design review produced the second design revision; an adversarial code review confirmed 34 of 40 findings, all fixed with regression tests, and a second pass re-verified every fix and fixed its 11 new findings; every test-gap mutation is now caught. Deviations: no `glam` (explicit `[f64; 3]` helpers); events interleave with the frame's ticks (DATA_SPECIFICATION.md §2.1, §2.3, §9.1 amended), so scores do not depend on frame rate; shots only from the left button while a trial runs; `sim_shot.target` is the reference target (hit, else nearest by angle); `sim_hz` ≤ 10 000 and a frame steps at most `sim_hz` ticks; static flick v1 has spheres only, `concurrent` ≤ 64, a replacement per kill or timeout and no interval spawning; `kf.flick.v1` = ⌊100 × kills/s × accuracy⌋ per complete attempt; directional gain runs with the sensor DPI unknown (0) and one engine call per record that fits `i16`. With M10: on-target ticks, time to acquire, capsule hit tests, interval spawning, the `experiment` module (`next_block` is accepted with no effect). New recorder obligations for M7 (§2.3 item 1, §5.2, §9.1): cut a group before a frame message with `switch_source`, log input before forwarding it, write `sim_queue_overflow` before the next frame message. N5 (zero allocations) is not measured here: a counting allocator needs `unsafe`, which the workspace forbids, so M7 must choose a vetted dev-dependency or a test crate with its own lint exception.

## M6 — Input capture spikes (`kf-input`)

**M6a native:** Linux (evdev with permission; permission-free X11 XI2 raw / Wayland relative-pointer path), Windows Raw Input thread (`GetRawInputBuffer`, QPC), macOS (path chosen per STACK_DECISION §4); capability detection; optional hidraw L1 ground-truth backend (already readable on this machine).

**M6b browser:** Pointer Lock with `unadjustedMovement` (recorded result; a new source per lock acquisition; no silent fallback), exactly one motion event type per session with leaf-only coalesced events, lock-lifecycle annotations, COI detection.

Both: nothing on the capture path blocks — per-source rings with atomic drop accounting, recorder thread, non-blocking sim ring and per-frame record messages (ARCHITECTURE.md §3) — OS-specific thread priorities recorded, `RIDEV_NOLEGACY` only during captured trials on Windows.

**Acceptance (E0, E1):** clock characterisation fixtures for every path on H1; with uinput (available via ACL) and, if acquired, an RP2040 HID count source: Σ counts exact for every `os_raw_counts` path, scaling/acceleration detected and labelled for others; provenance in every session header.

**Status 2026-12-11: implemented; not done.** What is left: an admissible E0 and dual-source ratio test with a real mouse on H1 (a pilot and two formal runs are done, EXPERIMENT_PLAN.md E0/E1: X11 against hidraw `clean` in all three, every event equal apart from hidraw's all-zero reports and the ends of the pilot; E0 accepts the unknown firmware version for this H1 mouse as a documented exception, and each formal run has fewer than E0's 100 000 events per path), evdev (needs the udev rule installed), a browser run, and a CI run (the first on Windows and macOS). `kf-input` has the wait-free rings, intake, capability report, and backends for evdev, hidraw and X11 (Linux), Raw Input (Windows), IOHID (macOS) and Pointer Lock (browser), plus the Wayland decoder; `kf-cli capture caps | record | clock | fidelity` records sessions and computes the E0 and E1 reports; `tools/web-probe` is a plain-JavaScript page for the browser part of E0 (browser E1 has no tool yet). **E1 so far** (X11, uinput test mouse verified detached from the pointer before every pattern, motion only): 5 323 of 5 323 reports exact up to 1 kHz, cumulative error 0 (EXPERIMENT_PLAN.md E1); every session header carries provenance and lists the environment facts nobody supplied, and each X11 source's declaration carries its device's libinput acceleration. **Never run on real input:** evdev, Wayland, Windows, macOS and the browser backend; the last three are compile-checked and linted, with host tests of their decoders. Privacy: no node with a keyboard collection or keyboard key is ever opened; reports and fixtures hold statistics only, and device identity only on request; `record` refuses an output directory that git would see. Deviations: a scoped udev rule instead of group membership (STACK_DECISION.md §6 item 3; the user installs it); the macOS default stays undecided (X-M1), only IOHID is built and it never prompts; no Wayland or winit source (no window before M7); Linux and macOS threads run at normal priority and say so; wheel input is not captured (unit unspecified); no sim ring or per-frame messages yet (M7); `RIDEV_NOLEGACY` is not used (M7); `kf-input` depends on `kf-telemetry` (declarations and records); unsafe code is confined to `windows.rs`, `macos.rs` and one ioctl in `linux/evdev.rs`. A five-lens design review produced the second design revision; a code review's 30 findings (16 of them reproduced by a verifier) were addressed, and a second pass re-verified those fixes and found 9 more (among them two false `clean` verdicts of the ratio test), fixed with regression tests. The ratio test was then reworked (it estimates the lag first) after a third check found more wrong verdicts; three verifiers ran about 120 000 simulated pairs and 66 mutations against the rework and found no high-severity defect; what they did find was fixed or, where the values cannot decide, documented. None of the thresholds is calibrated on recorded streams yet.

## M7 — Native vertical slice (minimal prototype, part 1)

- winit window + thin wgpu renderer (instanced targets, crosshair, environment), egui HUD/settings, present-mode selection, `desired_maximum_frame_latency = 1` default, frame statistics recorded; static-flick scenario end to end with KFLOG recording.

**Acceptance:** N1, N2 (Fifo), N5 (headless input→sim→encode loop) on H1 @ 165 Hz, N6 measured; EXPERIMENT_PLAN E11 (render–sim geometric consistency) passes on Vulkan (and DX12/Metal in CI); session validates and replays bit-identically (drain-faithful) in `kf-cli`.

**Status 2026-12-11. Complete.** `kf-render` draws the arena, instanced
sphere targets and pixel-snapped crosshair from a `kf-core` `SceneView`.
`kf-trainer` opens a winit window with an egui HUD, sensitivity and vertical
FOV controls, and present-mode selection. FIFO with desired maximum frame
latency 1 is the default. The trainer records host CPU frame timing and
leaves hardware presentation timestamps unknown. The wgpu version comparison
is in STACK_DECISION.md §7.

- Preview with `cargo run --locked -p kf-trainer`. The preview opens a window
  without starting input capture.
- Generate a scripted static-flick KFLOG with
  `cargo run --locked -p kf-trainer -- --synthetic <output-directory>`.
  The command prints the session directory for `kf-cli validate` and
  `kf-cli replay`. The scripted session validated without warnings and
  replayed identically across 168 frames and 32 shots.
- The initial live path uses one selected X11 device. On Linux X11, launch
  with `--x11-device ID` and choose **Start recording** in the focused window.
  Esc, focus loss and trial completion end capture. The trainer saves sessions
  under the user's private KineForge data directory. If the standard data
  directory is inside a Git working tree, set `XDG_DATA_HOME` to a private
  location outside that tree. On H1, one selected X11 source produced 9 408
  motion records and 46 shots. The private session validated and replayed all
  3 615 frames bit-identically. Windows, macOS and Wayland live integration
  remain open.

The E11 readback test passed at 16:9, 16:10, 4:3 and 21:9 with even and odd
surface dimensions on H1 Vulkan, Windows DX12 through WARP, and macOS
Metal. [Windows and macOS E11 CI](https://github.com/0zLloen/kineforge/actions/runs/48814974084)
The renderer also passed the
`wasm32-unknown-unknown` compile check. The trainer passed compile checks for
`x86_64-pc-windows-msvc` and `aarch64-apple-darwin`.

The trainer caches HUD meshes and GPU uploads between repaints and draws the
HUD in the scene pass. The synthetic timing command exercises input, sim,
recorder and renderer together. The short H1 fullscreen run met the N1
number at 1.335 ms CPU p99. Its frame-interval p99 was 7.877 ms against the
6.667 ms N2 budget. See PERFORMANCE_PLAN.md §7 for the mixed-focus
five-minute result and the clear-only diagnosis. On H1, the usual N2 misses
come from wgpu's Vulkan submission-fence wait, with occasional longer stalls
in `vkQueuePresentKHR`. In §7.2, 1 871 of 1 877 moderate host misses retained
one-refresh Vulkan completion spacing. The Linux Vulkan/X11 FIFO path now
schedules redraws at the monitor's refresh period. In the five-minute H1
foreground run, CPU p99 was 0.462 ms, frame-start p99 was 6.105 ms, and zero
of 49 500 intervals exceeded 9.091 ms. Both foreground budgets passed and
the recording validated and replayed bit-identically (PERFORMANCE_PLAN.md
§7.3). With eight background CPU workers the frame-start p99 rose to
6.929 ms while the long-interval rate stayed within budget (§7.4). Two
Cinnamon hide/restore cycles returned to roughly 6.080 ms p99, with no
post-restore intervals over 9.091 ms (§7.5). The five-minute eight-worker
rerun with `--realtime-render` passed both N2 limits at 6.075 ms frame-start
p99 and zero long intervals in 49 500 focused frames (§7.6). N5 measured
zero allocations in 4 950 frames each at 1 kHz and 8 kHz, including repeated
KFLOG group encoding (§7.7). N6 measured 204 requests and 68 973 requested
bytes per frame at p99 for the renderer and HUD together (§7.8). H1 has no
optical equipment available. The approved M7 exception covers the panel
cadence cross-check, and physical scanout remains unmeasured (§7.9).
The M6 hardware validation remains open.

## M8 — Web vertical slice on static hosting (minimal prototype, part 2)

- Same scenario in the browser; WebGPU with WebGL2 fallback (retry adapter once); capability report page; COOP/COEP/CSP via `_headers` on the chosen host; OPFS log via a plain JS Worker; `persist()`; export (`showSaveFilePicker` or Blob) and import; achieved-rAF display; service worker for offline (updates between sessions only).

**Acceptance:** W1 size measured (single vs dual artifact decided on data) and ≤ ceiling; W2/W3 load times; Playwright smoke in CI (WebGPU-SwiftShader + WebGL2: render, readback hash, OPFS write/read, export); a session exported from Chromium and Firefox replays bit-identically in native `kf-cli`; EXPERIMENT_PLAN E11 passes on WebGPU-SwiftShader and WebGL2; the degradation matrix (WEB_PLATFORM_RESEARCH.md §2.9) is implemented and W10 (quota exhaustion) passes; browser experiments X-B1, X-B5, X-B7 run and recorded.

**Status 2026-12-11. Complete and deployed.**
The trainer starts with scripted input and records to OPFS. Pointer Lock
practice is explicitly selected and stays outside the session log. The
build output is ready for Cloudflare Pages, with a loopback preview using
the same browser policies. The single dual-backend artifact is 1.29 MB
Brotli. Chromium WebGPU and WebGL2 pass E11. Chromium and Firefox exports
match native replay bit for bit. The isolated verification branch passed the
Chromium and Firefox jobs, including forced quota exhaustion and the
fallback checks. [GitHub Actions run 48821944763](https://github.com/0zLloen/kineforge/actions/runs/48821944763)

The public demo debuted on GitHub Pages from the `codex/m8-pages` build-only
branch at commit `8a7addd`. The host uses the browser's reduced timing
precision. The first live smoke for build `3a73d66233db3915` verified the served
assets, scripted recording and export, bit-identical native replay, and
an offline reload. [Live demo](https://0zlloen.github.io/kineforge/) · [Published build](https://github.com/0zLloen/kineforge/tree/codex/m8-pages)

See PERFORMANCE_PLAN §8 and EXPERIMENT_PLAN §P for timings, quota recovery,
and X-B1/X-B5/X-B7. The M6 hardware validation remains open.

## M9 — Analytics v1 (`kf-analytics`)

Flick segmentation, endpoint error (along/across), overshoot, submovements, reaction time, Fitts throughput (W_e = 4.133·SD), tracking RMS error / time-on-target / lag, directional bias with CIs.

**Acceptance:** hand-computed and synthetic-trajectory fixtures with known answers; identical results native vs wasm (declared tolerance for float kernels); derived Parquet tables carry provenance metadata.

**Status 2026-12-11. M9 software and fixture checks complete locally.** Use
`kf-cli analyze <raw.kflog | session-dir>` for per-shot JSON and a session
summary. The browser can analyze saved recordings and imported sessions.
The report includes accuracy, signed along/across endpoint error, angular
target width, target age in simulation ticks, and KFLOG/input provenance.
Drain-faithful replay supplies the applied aim between target spawn and its
first shot for movement onset, movement time, peak overshoot, and corrective
bursts. A pause or input gap leaves trajectory metrics null for the affected
shot while preserving its recorded endpoint. Hand-computed and scripted
fixtures pass natively and under WASI. A scripted session imported in Chromium
and Firefox matched the native CLI for onset (10.25 ms after spawn), movement
time (40.25 ms), peak overshoot (0.04 rad), and one corrective burst.
The report also gives a descriptive Fitts throughput estimate across the
session's target sizes and distances, plus mean directional endpoint bias
and 95% confidence intervals in eight movement sectors. Scripted recordings
from Chromium (WebGPU and WebGL2) and Firefox (WebGL2) matched their native
CLI reports within `10⁻¹² × max(1, |expected|)` for numeric fields. The smooth
and reactive tracking reports add RMS angular error, time on target, and
cross-correlation lag. Chromium and Firefox scripted sessions matched native
analysis and recovered the scripted delay at the 10 ms lag resolution.
`kf-cli export` writes typed `trials`, `metrics`, `flicks`, `fitts`,
`directional_bias`, and `tracking_error` tables as applicable. Readback tests
verify provenance, missing values, recovery and `.kfz` archive round trips.

The larger arena, fullscreen controls, and all eight scenarios with session
analytics are live on GitHub Pages as build `8572a4d73479fb66`, published from
`codex/m8-pages` at `2aec8f5`. Chromium (WebGPU and WebGL2) and Firefox
(WebGL2) matched the native CLI for scripted session replay and analytics.
All three profiles passed offline reload. [Live demo](https://0zlloen.github.io/kineforge/) · [Published build](https://github.com/0zLloen/kineforge/tree/2aec8f5750ea291b3ff4bb08468def3f31e5c689)

## M10 — Aim trainer v1

Scenario file format; families: static flick, dynamic flick (moving targets), centre-out, switching, reflex, precision, smooth tracking, reactive tracking, with shared pacing parameters (AIMLABS_RESEARCH.md §5 — KineForge's own designs); configurable scoring models over score-eligible metrics only; the `kf-sim` `experiment` module (seeded condition/block schedules, ABBA/Latin-square, warm-up flags, block annotations, one linked session per block, header `experiment` object); egui menus/results; benchmark mode with fixed seeds.

**Acceptance:** every family and every experiment schedule reproducible from seed (hash test); scoring fixtures; usability pass on native and web; N1/N2 hold in the heaviest scenario.

**Status 2026-12-11. Trainer software implemented locally.** The native and
browser trainers expose all eight families. Native accepts versioned JSON
scenarios and scheduled experiment blocks, and both apps offer unrecorded
mouse practice. Hash and scoring fixtures cover all eight modes natively and
under WASI. ABBA, Latin-square, and seeded random order fixtures verify
schedule reproducibility. Recorded native blocks carry the condition,
configuration fingerprint and warm-up markers. Hardware usability remains
open. [Trainer guide](TRAINER.md)

**H1 performance, 2026-12-12.** The five-minute, 64-target switching run
passed N1 and N2 with all 49,500 measured frames focused. CPU p99 was 0.275 ms,
frame-start p99 was 6.071 ms, and zero intervals exceeded 9.091 ms. The
scripted session validated and replayed bit-identically.
[H1 benchmark results](PERFORMANCE_PLAN.md#9-m10-maximum-concurrency-foreground-run-on-h1-2026-12-12)

## M11 — Calibration (Open Directional DPI)

Port the authoritative calibration analysis (frozen with fixtures from real logs first), fitting/validation (E8), profile comparison, export as ODD JSON + 28-byte profile (with the JSON ↔ bytes fixtures from OpenMouse tests 11/19, moved from M2), upload via `kf-input` feature `odd-hid` (hidapi/hidraw natively, WebHID on Chromium; with the QMK raw-HID framing test, moved from M2).

**Acceptance:** analysis output equals the frozen fixtures; exported profiles byte-equal ODD's serializer; held-out validation report generated; **profile export refused for sources outside the calibration-validity rule** (EXPERIMENT_PLAN E8; e.g. accelerated browser streams); E8 step 0 (hidraw vs browser fit comparison) reported; firmware round-trip on the Glorious mouse (with your consent; device writes are irreversible-ish operations).

**Status 2026-12-11. Offline tools and protocol checks implemented.** ODD
JSON and binary profile conversion matches upstream vectors. The calibration
report matches the authoritative analysis on a synthetic fixture and reports
seeded held-out error. Adjusted input is diagnostic only. Imported trajectory
JSON provides declared provenance, so the report is ineligible for fitted
firmware export. Feature-report and QMK framing match upstream C vectors.
The direct Linux and WebHID transports verify volatile writes in mock tests.
Frozen eligible real logs, the E8 dual-source comparison, and a consented
device round trip remain open. A compatible wired ODD mouse is currently
unavailable. [Calibration guide](CALIBRATION.md)

## M12 — Measurement tooling

Photodiode + microcontroller rig firmware and host tool; E5 latency and E6 pacing report generators; programmable HID count source firmware.

**Acceptance:** rig self-test (LED loopback) shows ≤0.1 ms timing error; baseline N11 latency numbers recorded per configuration.

**Status 2026-12-11. Offline reports and portable rig core implemented.**
`kf-cli measure` reads external rig-clock latency samples and KFLOG pacing.
Synthetic checks cover the LED self-test logic, count patterns, and the
distinction between host and present timing. The portable core builds for
Cortex-M4. Board integration, physical loopback, and N11 baselines remain
open. No optical rig is available. [Measurement tools](../tools/measurement/README.md)

## M13 — Packaging and release

cargo-dist release workflow; .app/.dmg (signed + notarised on macOS runners), MSI (signed), deb/AppImage; web deploy; licence notices (cargo-about); SBOM.

**Acceptance:** clean-machine install tests per OS; web deploy passes the smoke suite against production headers; unsigned release artifacts rebuild bit-identically and their SHA-256s are published next to the SBOM.

**Status 2026-12-12. Unsigned 0.1.0 packaging and Pages deployment.** The
project uses MIT OR Apache-2.0 for its own source. The local x86-64 Linux
tarball, Debian package, AppImage, and SBOM matched across two packaging runs.
All nine source jobs and all six unsigned installer jobs passed. The runners
verified checksums and bit-identical scripted replay from every format,
including Debian and MSI installations and macOS apps copied from DMGs. Both
Linux architectures also passed a rendered benchmark on a virtual display.
The run retains the six unsigned artifact sets with checksums and SBOMs.
MSI and DMG byte reproducibility, signing, notarization, and public native
publication remain open.
[Release packaging](RELEASE_PACKAGING.md) · [Source checks](https://github.com/0zLloen/kineforge/actions/runs/48947771053) · [Unsigned installer rehearsal](https://github.com/0zLloen/kineforge/actions/runs/48947771068)

## F — Future extensions (each only when a concrete need exists)

- Standalone sensitivity converter (web + CLI) — `kf-core` only.
- Mouse analyzer without 3D — `kf-input` + `kf-analytics`.
- Latency research tool — rig + minimal renderer.
- Flick/tracking analyzers and a data-visualisation app (Parquet + DuckDB/Polars, or uPlot dashboards on the web).
- Experiment environment app (UI and study management on top of `kf-sim::experiment`; pre-registration workflow).
- DOM accessible web UI (strategy C) if web accessibility becomes a requirement.
- Python bindings or a C ABI only if a consumer needs live calls (data interchange covers most needs).
- Firmware calibration/validation tools; MCU reuse of `kf-dirgain`.
- Wasm threads once stable Rust supports them without nightly.
- Sharable, non-sensitive benchmark exports.
