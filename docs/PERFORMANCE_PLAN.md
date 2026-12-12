# PERFORMANCE_PLAN — KineForge

Status: research-phase plan, 2026-11-14 (revised after independent review).
Sections 2 and 3 set the performance targets. Section 7 records measurements
on H1. Targets apply to the named hardware class and procedure.
Identifier conventions: **H1–H5** hardware classes,
**N1–N12** native targets, **W1–W10** web targets (experiment IDs elsewhere
use the `X-` prefix).

## 1. Hardware classes

| Class | Definition | Reference machine |
|---|---|---|
| **H1 Desktop, discrete GPU** | ≥6-core x86-64 (2020+), discrete GPU, 144–240 Hz display | **Available**: Ryzen 7 5700G, RTX 3070 Ti (NVIDIA 580.196.07 on 2026-12-11; 580.178.04 on 2026-12-03), 2560×1440 @ 165 Hz, Linux Mint 22.3 X11 (Cinnamon). Windows install: unknown. Mouse: Glorious Series One PRO Wireless via a USB full-speed receiver (≤1 kHz) |
| **H2 Esports rig** | high-clock x86-64, high-end GPU, 360 Hz+ display, 4–8 kHz mouse | not available — needed for 360 Hz targets |
| **H3 Integrated GPU** | iGPU-only laptop/desktop (Intel Xe / AMD iGPU), 60–144 Hz | approximation: the 5700G's Vega iGPU (RADV) on H1 |
| **H4 Apple Silicon** | M-series Mac, ProMotion or external 144 Hz+ | not available — required for macOS/Safari targets |
| **H5 ARM64 Windows/Linux** | Snapdragon X / ARM64 Linux | not available — CI runners only |

Browser measurements are written "Web @ Hn (browser, OS/session)". A target is met only when measured on the named class with the procedure in §4.

## 2. Native targets

Frame budgets: 144 Hz = 6.94 ms, 240 Hz = 4.17 ms, 360 Hz = 2.78 ms, 500 Hz = 2.00 ms.

| ID | Metric | Target | Class | Procedure |
|---|---|---|---|---|
| N1 | CPU time per frame (input take + sim + record hand-off + render encode + UI), default scene | p99 ≤ 25 % of the frame budget at the display refresh; the egui pass's share reported separately | H1, H2, H3 | §4.1 |
| N2 | Frame-start interval stability, **Fifo only**, GPU not saturated | p99 interval ≤ 1.10 × refresh period; ≤ 0.1 % intervals > 1.5 × period over 5 min (CPU frame-start timestamps; cross-checked with PresentMon on Windows and the photodiode rig) | H1, H2 | §4.2 |
| N3 | Uncapped throughput, benchmark scene, minimal quality | ≥ 1000 fps at 1440p on H1 — a sanity check that the thin renderer is not the bottleneck at 360 Hz. **No engine comparison is planned**: the renderer decision rests on control, ordering, churn and size, not on speed | H1 | §4.2 |
| N4a | CPU cost per input event (decode → ring push → recorder encode → sim apply), single-threaded microbenchmark | median ≤ 2 µs/event on H1; regression-tracked by instruction count | H1 | §4.3 |
| N4b | Capture-to-sim handoff latency (receipt `t_ns` → applied), multithreaded, on hardware | p99 ≤ 1 ms outside frame waits; reported as a distribution | H1 | §4.3 |
| N5 | Steady-state heap allocations in **input take + sim step + telemetry encode** (headless loop) | **0** per frame after warm-up | all | counting allocator, §4.4 |
| N6 | Renderer + UI allocations per frame | tracked metric with a ceiling set after the first measurement (egui and wgpu-core allocate per frame by design) | H1 | §4.4 |
| N7 | Application heap (excl. GPU driver mappings), default scenario | ≤ 64 MB steady state | all | §4.4 |
| N8 | Cold start to first interactive frame | ≤ 1.5 s H1, ≤ 3 s H3 | H1, H3 | §4.5 |
| N9a | Telemetry throughput, research configuration | 3 sources × 8000 events/s + 1000 frames/s + 1000 `sim_camera`/s, **zero drops**, ≤ 1 % of one core (recorder + writer) | H1, H3 | §4.6 |
| N9b | Data loss on process kill | ≤ `chunk_flush_ms` (100 ms) + writer backlog at kill time (backlog normally ≤ one group; maximum reported in `session_end`) | all | SIGKILL test, §4.6 |
| N9c | Data loss on power loss | ≤ `fsync_ms` (1000 ms) + `chunk_flush_ms` + backlog | H1 | VM hard reset / dm-log-writes replay, §4.6 |
| N10 | Replay / re-simulation | ≥ 100× real time, headless, single core | H1 | §4.7 |
| N11 | Input-to-photon latency | **no target until a baseline exists** (EXPERIMENT_PLAN E5); then regression budget ≤ +0.5 ms median between releases | H1, H2 | E5 |
| N12 | High-polling-rate robustness (Windows) | with an 8 kHz source: N1/N2 still met; Σcounts conserved vs ground truth | H1 (Windows) + 8 kHz device | §4.8 |

## 3. Browser targets

| ID | Metric | Target | Procedure |
|---|---|---|---|
| W1 | Compressed transfer size (wasm + JS + required assets) for the trainer | ≤ 3 MB goal, ≤ 6 MB hard ceiling (Brotli where the host serves it, else gzip) — measured, then single vs dual artifact decided | CI size check every build |
| W2 | Time to interactive, first visit, 50 Mbit/s simulated, H1 | ≤ 4 s | Playwright + throttling, §4.9 |
| W3 | Time to interactive, cached (service worker) | ≤ 1.5 s | §4.9 |
| W4 | rAF cadence, foreground | equals display refresh ± 1 % where the browser runs rAF at native refresh; otherwise the browser's cap is reported as a limitation (Safari default ≈60 Hz documented for older versions; current default unverified) | §4.2 |
| W5 | Frame CPU time (rAF callback start → submit) | same 25 % budget rule as N1, egui share reported | §4.1 |
| W6 | Peak JS + wasm memory, 30-min session | ≤ 512 MB; recording streams to OPFS (no in-memory accumulation) | §4.4 (`performance.measureUserAgentSpecificMemory` where available, else wasm memory size) |
| W7 | Export throughput, 30-min session | ≥ 20 MB/s to a file stream | §4.6 |
| W8 | Background behaviour | gap annotation durable in OPFS ≤ 50 ms after the `visibilitychange`/`pagehide` event's timestamp (verified by reading OPFS back); no samples fabricated while hidden | §4.2 |
| W9 | Device/context loss | interactive again (or a clear message) within 2 s; trial aborted and marked; session data preserved | fault injection, §4.10 |
| W10 | Storage exhaustion | with the quota forced low (CDP `Storage.overrideQuotaForOrigin`), zero corrupt chunks, session ends `storage_error`, recovered session validates | §4.6 |

## 4. Procedures

### 4.1 CPU frame cost
`profiling`-facade spans with Tracy (GUI version pinned to tracy-client's).
The trainer measures host frame work from successful image acquisition
through the recorder handoff and writes it in `frame_timing`. Report
p50/p99/p99.9 and the egui share separately from acquisition and presentation waits.

### 4.2 Frame pacing
Native: CPU frame-start timestamps (session clock) plus GPU timestamp queries where supported; Windows cross-check with PresentMon; external photodiode for ground truth. Browser: rAF timestamps, headed only (headless runs a synthetic ≈60 Hz). 5-minute runs, foreground, then with synthetic background CPU load, then a hide/show cycle.

Run the device-free native trial with
`cargo run --release --locked -p kf-trainer -- --benchmark 300 <output-dir> --foreground`.
The benchmark uses the default static-flick scene and a scripted source at
a nominal 1 kHz through the normal simulation and recorder queues. It excludes
180 warm-up frames, reports focus coverage and timings, and prints the
synthetic KFLOG directory. Confirm the trainer holds focus throughout the
foreground run. `--preview-frames N` measures the settings preview without
a simulation or recorder workload.

### 4.3 Microbenchmarks and handoff
Pure-CPU paths (sensitivity transform, gain step, event decode/encode, analytics kernels) with criterion (wall time) natively and gungraun (instruction counts, Linux CI) for regression detection; wasm microbenchmarks under Node for relative comparison only. Handoff latency (N4b) is measured on hardware from the receipt time `t_ns` to the apply time recorded in a debug build.

### 4.4 Memory
A counting `#[global_allocator]` asserts zero allocations across N steady-state iterations of the headless input→sim→encode loop (N5); renderer/UI allocations are counted per frame and tracked (N6). Heap profiles with dhat. RSS reported but not targeted (drivers dominate).

### 4.5 Startup
Process start (native) / navigation start (web) → first frame presented with input enabled; 20 runs; median and max; cold and warm.

### 4.6 Telemetry durability and throughput
Synthetic generator at the N9a rates for 30 minutes (sequence-gap check for drops, CPU and bytes/event); SIGKILL at random times → recovery validates, loss ≤ N9b; power-loss simulation in a VM (hard reset) or with `dm-log-writes` replay → loss ≤ N9c. Browser: same generator into the OPFS worker; tab closed at random times; quota exhaustion (W10).

### 4.7 Replay
Headless replay of the regression corpus; wall time vs session duration; hash equality (EXPERIMENT_PLAN E2/E10).

### 4.8 High polling rate
A Windows machine with an 8 kHz mouse or a high-speed (480 Mbit/s) programmable HID device (e.g. Teensy 4.x — full-speed RP2040/nRF52840 devices are limited to 1 kHz); trial with the cursor captured (`RIDEV_NOLEGACY` active) and in menus; N1/N2 plus Σcounts vs a USB capture.

### 4.9 Web load
Playwright drives Chromium and Firefox (WebKit via Playwright and manual Safari on H4); DevTools-protocol throttling where supported; `PerformanceNavigationTiming` + an app mark at the first interactive frame.

### 4.10 Fault injection
Browser: `GPUDevice.destroy()`, `WEBGL_lose_context`. Native: surface lost/outdated on resize, minimise, monitor change.

## 5. Benchmark matrix

✓ = must measure before 1.0; ○ = when hardware is available; — = not applicable.

| Configuration | H1 Linux X11 | H1 Linux Wayland | H1 Windows | H2 Windows | H3 | H4 macOS | Web @ H1 Linux (Chromium) | Web @ H1 Linux (Firefox) | Web @ H1 Windows (Chrome, Firefox) | Web @ H4 (Safari) |
|---|---|---|---|---|---|---|---|---|---|---|
| Vulkan Fifo | ✓ | ✓ | ✓ | ○ | ✓ | — | — | — | — | — |
| Vulkan Mailbox / Immediate | ✓ | ✓ | ✓ | ○ | ✓ | — | — | — | — | — |
| DX12 | — | — | ✓ | ○ | ○ | — | — | — | — | — |
| Metal | — | — | — | — | — | ○ | — | — | — | — |
| WebGPU | — | — | — | — | — | — | ✓ **Wayland session only** (NVIDIA ≥535.183.01); X11 = fallback | — (not shipped on Linux) | ○ (if Windows is installed) | ○ |
| WebGL2 fallback | — | — | — | — | — | — | ✓ | ✓ | ○ | ○ |
| 1 kHz mouse | ✓ | ✓ | ✓ | ○ | ✓ | ○ | ✓ | ✓ | ○ | ○ |
| 8 kHz source (N12) | ○ | ○ | ✓ (needs an 8 kHz device) | ○ | — | ○ | ○ | ○ | ○ | ○ |

## 6. Regression policy

- Size (W1), allocations (N5, N6 ceiling), instruction counts (N4a), replay determinism and render–sim consistency (EXPERIMENT_PLAN E11) are enforced in CI.
- Frame pacing, latency and high-polling robustness are measured on the bench rig per release and committed as fixtures; regressions block release, not merges.

## 7. M7 timing on H1 (2026-12-11)

Release builds on the H1 X11 session used Vulkan, FIFO, desired maximum
frame latency 1, and a 164.999 Hz display. For this refresh rate, N1 limits
CPU p99 to 1.515 ms. N2 limits frame-start interval p99 to 6.667 ms and the
fraction of intervals longer than 9.091 ms to 0.1% over five minutes.

| Workload | Surface | Sample | CPU p99 (ms) | HUD p99 (ms) | Frame interval p99 (ms) | Over 9.091 ms |
|---|---|---|---:|---:|---:|---:|
| Original settings preview | 1080 × 680 | 2 × 2 400 frames, unfocused | 2.432–3.126 | 1.697–2.210 | 8.317–8.541 | — |
| Cached HUD, before merging the scene and HUD passes | 1080 × 680 | 300 s, 32 252 of 49 489 frames focused | 1.618 | 0.580 | 8.141 | 0.2849% |
| Final synthetic trial | 1080 × 680 | 2 × 12 s, unfocused | 0.759–1.921 | 0.343–0.530 | 7.234–8.231 | 0–0.2525% |
| Clear-only control, same simulation and recorder | 1080 × 680 | 2 × 12 s, unfocused | 0.598–1.004 | — | 7.479–7.925 | 0.0505–0.3535% |
| Final synthetic trial, borderless fullscreen | 2560 × 1440 | 30 s, all 4 950 frames focused | 1.335 | 0.418 | 7.877 | 0.1010% |

The fullscreen sample met the N1 number. The windowed samples varied, and
the five-minute sample mixed focused and unfocused frames. Formal N1 and N2
acceptance remains open. The clear-only trial still exceeded the N2 interval
budget. During the five-minute run, sampled whole-GPU utilisation ranged
from 21% to 45%. In the fullscreen trial, acquisition p99 was 6.916 ms and
the gap from present return to the next redraw had a p99 of 0.162 ms. These
are host timings. The follow-up below measures where the host waits.

The five-minute and fullscreen synthetic sessions validated with zero errors
and warnings and replayed bit-identically. The cache refreshes displayed
performance metrics and scores at 4 Hz, with immediate updates for changes
in trial state, interaction, or window size.

### 7.1 H1 FIFO pacing diagnosis

A standalone release probe on the same Cinnamon X11 session (RTX 3070 Ti,
NVIDIA 580.196.07) used wgpu 30.0.2, winit and a 1080 × 680 inactive window.
Each redraw acquired a surface image, cleared it, submitted and presented.
The probe omitted the HUD, simulation, recorder and input sources. It kept
FIFO and requested `desired_maximum_frame_latency = 1`. A scratch build
timed the backend calls and buffered the samples in memory. Four runs each
measured 2 400 frames after a 180-frame warm-up.

| Run | X11 Present observer | Frame interval p99 (ms) | Over 9.091 ms |
|---|---|---:|---:|
| 1 | On | 7.275 | 8 / 2 399 (0.333%) |
| 2 | Off | 7.409 | 7 / 2 399 (0.292%) |
| 3 | Off | 11.898 | 26 / 2 399 (1.084%) |
| 4 | On | 7.403 | 0 / 2 399 (0%) |

- **Typical misses came from wgpu's submission-fence wait.** The wait had a
  p99 of 7.002–7.153 ms across runs. For 829 of 836 intervals between the
  6.667 ms and 9.091 ms thresholds, it had the largest increase over its
  on-budget median among the measured phases. This wait occurs inside
  `get_current_texture()` before `vkAcquireNextImageKHR`, whose own p99 was
  at most 0.019 ms. wgpu waits for an earlier submission before reusing its
  acquire semaphore. [wgpu Vulkan acquisition code](https://github.com/gfx-rs/wgpu/blob/v30.0.2/wgpu-hal/src/vulkan/swapchain/native.rs#L442-L479)
- **The longest stalls were in `vkQueuePresentKHR`.** It had the largest
  increase in 40 of the 41 intervals over 9.091 ms. Encode and submit p99
  was at most 0.312 ms, and request-to-redraw p99 at most 0.080 ms. The
  phases span consecutive redraw starts, so each interval is attributed to
  work and waits within that interval.
- **Most late starts recovered within two intervals.** In the original
  clear-only trainer runs, 78–83% of over-budget intervals could be paired
  with a distinct shorter neighbour whose two-interval total was within
  0.1 refresh periods of two refresh periods. The probe showed the same
  pattern in 785 of 877 misses. This measures host timing. Both X11 observer
  runs received the `NotifyMSC` control event and zero `Pixmap` completion
  events. The timing of scanout and the relative contributions of the
  driver, compositor and scheduler remain unverified.

A separate process-local `strace` run corroborated the acquisition wait.
Across 40 misses between the two N2 thresholds, acquisition took a median
6.102 ms, including 5.807 ms in `poll` on an NVIDIA device descriptor, with
0.107 ms of render-thread CPU time. Tracing adds overhead. These timings
cannot distinguish late signalling from delay in resuming the render thread.

The surface minimum clamped wgpu's internal latency value to 2. Vulkan
received `minImageCount = 3` and returned three swapchain images. The
application still requests 1, and the image count alone cannot establish
presentation latency or explain the jitter. [wgpu surface configuration](https://github.com/gfx-rs/wgpu/blob/v30.0.2/wgpu-core/src/device/resource.rs#L5307-L5315), [Vulkan image count mapping](https://github.com/gfx-rs/wgpu/blob/v30.0.2/wgpu-hal/src/vulkan/swapchain/native.rs#L157-L215)

The short inactive-window probes isolate the host-side N2 misses. The
five-minute foreground result with paced redraws is in §7.3.

### 7.2 H1 presentation cadence cross-check

Scratch release builds attached sequential IDs to Vulkan FIFO presents and
waited for those IDs on a separate thread. Both the clear-only probe and the
synthetic trainer used an inactive 1080 × 680 window and requested maximum
frame latency 1. The trainer ran its normal HUD, simulation and recorder with
scripted input. Two tag-only clear runs and one tag-only trainer run also
missed the host p99 budget with the observer disabled.

| Workload | Paired intervals | Host interval p99 (ms) | Completion interval p99 (ms) | Host intervals between 6.667 and 9.091 ms with one-refresh completion spacing |
|---|---:|---:|---:|---:|
| Clear-only A | 6 599 | 7.989 | 6.600 | 417 / 419 |
| Clear-only B | 6 599 | 8.219 | 6.742 | 867 / 871 |
| Synthetic trainer A | 6 922 | 6.998 | 6.189 | 244 / 244 |
| Synthetic trainer B | 6 931 | 7.014 | 6.523 | 343 / 343 |

After discarding 180 warm-up frames, the analysis matched consecutive
frame-start and completion intervals by the same pair of present IDs. A
completion interval within 0.15 refresh periods of 6.061 ms counted as one
refresh. Almost all moderate host misses retained that cadence. This is
consistent with host timing jitter from the submission wait in §7.1.

The first observer received IDs when `vkQueuePresentKHR` returned. All eight
apparent two-refresh gaps in the clear runs ended in an immediate wait, only
after a stalled present supplied the ID. The observer had no pending wait
through those gaps. The synthetic run A also recorded a burst with three
46–53 ms completion gaps while an ID was already pending. These were
observed gaps in presentation feedback. The corresponding panel updates
remain unverified. [Vulkan present-wait semantics](https://docs.vulkan.org/refpages/latest/refpages/source/vkWaitForPresentKHR.html)

Two later clear runs armed the observer before entering the Vulkan present
call. In 7 of 38 calls longer than 9.091 ms, Vulkan reported the same ID
complete at least 4.7 ms before `vkQueuePresentKHR` returned. One early wait
also observed a 25.528 ms completion gap, so presentation feedback can
stall even with an observer already waiting. Wait returns time the driver
notification and observer wakeup together.

The two clear runs' X11 `NotifyMSC` counters advanced at about 165 Hz, with
zero server timestamps and zero pixmap completions. They establish the
refresh rate without identifying the app image on each refresh. The NVIDIA
device exposed `VK_KHR_present_wait` and neither `VK_GOOGLE_display_timing`
nor `VK_EXT_present_timing`. Its DRM controller returned no usable vblank
timestamps in the active X11 session. Cinnamon's compositor sent 2 581
matched frame-timing messages for the probe window, all without a usable
presentation offset. Confirming which refreshes repeated an image requires
the optical measurement in §4.2. [Muffin frame feedback implementation](https://github.com/linuxmint/muffin/blob/master/src/compositor/meta-window-actor-x11.c#L172-L215)

### 7.3 Refresh-paced redraws on H1

The trainer uses absolute refresh-period redraw deadlines on Linux Vulkan
X11 when the effective mode is FIFO and the monitor reports a refresh rate.
It resumes from the actual start after overrunning a slot and keeps the
frame-start timestamp immediately before acquisition. FIFO and the
application's requested maximum frame latency of 1 still govern the surface.

Two nine-second inactive-window runs per variant used the full synthetic
trainer workload. All runs delivered 164.98–165.00 fps.

| Redraw scheduling | Frame-start p99 (ms) | Post-acquire interval p99 (ms) | Acquisition p99 (ms) |
|---|---:|---:|---:|
| Immediately after present | 6.448–6.812 | 6.438–6.809 | 6.110–6.490 |
| Bounded hold up to 1 ms | 6.096–6.099 | 6.462–6.502 | 5.207–5.208 |
| Absolute deadline at the refresh period | 6.079–6.083 | 6.089–6.095 | 0.033–0.034 |

The absolute deadlines improved both frame-start and post-acquire cadence
in the short runs. The event loop waits for the scheduled redraw and
acquisition usually returns promptly.

The five-minute foreground rerun used the release trainer at 1080 × 680 and
164.999 Hz. Cinnamon initially left focus elsewhere, so that attempt was
stopped. The replacement run began after explicit activation and recorded
focus on all 49 500 measured frames. It sustained 165.00 fps for 300.00 s.
Sixteen whole-GPU utilisation samples ranged from 27% to 42%.

| Foreground metric | Measured | H1 budget |
|---|---:|---:|
| CPU p99 (N1) | 0.462 ms | ≤ 1.515 ms |
| Frame-start p99 (N2) | 6.105 ms | ≤ 6.667 ms |
| Frame intervals over 9.091 ms (N2) | 0 / 49 500 (0%) | ≤ 0.1% |
| Post-acquire interval p99 | 6.137 ms | — |
| Acquisition p99 | 0.060 ms | — |
| HUD p99 | 0.215 ms | — |

This run passed the H1 foreground N1 and N2 budgets. Its synthetic KFLOG
validated with zero errors and warnings and replayed bit-identically.
The background-load and hide/show results follow in §7.4 and §7.5.

### 7.4 H1 benchmark with background CPU load

The same release trainer ran the five-minute synthetic benchmark at
1080 × 680 and 164.999 Hz with FIFO and requested maximum frame latency 1.
Eight unpinned integer-arithmetic workers used 2 407.05 CPU-seconds over
301.81 s, equivalent to 7.98 logical CPUs on average. Sixteen GPU samples
ranged from 25% to 46%. The trainer delivered 164.97 fps.

| Loaded metric | Measured | H1 budget |
|---|---:|---:|
| CPU p99 (N1) | 0.877 ms | ≤ 1.515 ms |
| Frame-start p99 (N2) | 6.929 ms | ≤ 6.667 ms |
| Frame intervals over 9.091 ms (N2) | 28 / 49 492 (0.057%) | ≤ 0.1% |
| Post-acquire interval p99 | 6.939 ms | — |
| Acquisition p99 | 0.040 ms | — |

An initial run logged focus on 22 241 of 49 487 measured frames. In the
repeat, X11's active-window property stayed on the trainer and the trainer
reported focus on 49 390 of 49 492 frames (99.79%). Of the 879 intervals over
6.667 ms, at least 675 remain even after allowing for two intervals next to
each unfocused sample. The focus gaps therefore cannot explain the missed
p99 budget. The long-interval rate met budget. The repeat validated with
zero errors and warnings and replayed bit-identically.

### 7.5 H1 pacing after hide and restore

After the CPU workers stopped, a scratch build logged host timestamps for a
25 s synthetic trainer run with FIFO and requested maximum frame latency 1.
Cinnamon confirmed the same window as Iconic and hidden for 2.000 s on
each of two cycles, then viewable and active after restore. The X11 window
stayed mapped while minimized, winit reported no occlusion, and the trainer
rendered 330 frames during each confirmed hidden period.

| Visible phase | Consecutive frame intervals | Frame-start p99 (ms) | Over 9.091 ms |
|---|---:|---:|---:|
| Before first hide, after warm-up | 645 | 6.080 | 0 |
| After first restore | 824 | 6.079 | 0 |
| After second restore | 2 019 | 6.080 | 0 |

The first focused redraw began 21.891 ms and 23.954 ms after the respective
restore requests. One 9.460 ms interval occurred during the second
minimize, before restore. The short post-restore samples reproduced the
pre-hide host cadence. The synthetic session validated with zero errors and
warnings and replayed bit-identically.

### 7.6 H1 benchmark with realtime render scheduling

Under the eight-worker load, scratch runs without spinning showed up to
0.94 ms p99 delay before winit received the timer wakeup. Dispatch after
that wake took at most 0.019 ms p99 in those samples. Early busy-wait guards and shorter fair
scheduler slices gave inconsistent results. Two short tests with
RealtimeKit's `SCHED_RR` priority 1 on the render thread reached
6.084–6.099 ms frame-start p99 at 165 fps, with zero long intervals.

The trainer queues paced X11 redraws when the event loop wakes so pending
window events are handled before the same iteration's draw. The benchmark
also supports an opt-in render-thread scheduling mode:

```bash
cargo run --release --locked -p kf-trainer -- \
  --benchmark 300 <output-dir> --foreground --realtime-render
```

The option requires a known refresh rate on Linux X11 with Vulkan FIFO.
It asks the installed RealtimeKit service for `SCHED_RR` priority 1 for the
render thread, with a 100 ms limit on continuous realtime CPU use. It
records the scheduling request in the synthetic session header after the
service grants it. RealtimeKit resets the scheduling policy for child
threads. The option keeps FIFO and the requested maximum frame latency of
1 throughout the benchmark. [RealtimeKit scheduling implementation](https://github.com/heftig/rtkit/blob/master/rtkit-daemon.c)

The five-minute rerun used the same eight unpinned workers as §7.4. They
consumed 2 396.67 CPU-seconds over 301.79 s, equivalent to 7.94 logical
CPUs on average. Sixteen GPU samples ranged from 28% to 40%. The kernel
readback showed a single realtime thread at priority 1 and a 100 ms
continuous CPU-time limit. The trainer sustained 165.00 fps at 164.999 Hz
and recorded focus on all 49 500 measured frames.

| Loaded realtime-render metric | Measured | H1 budget |
|---|---:|---:|
| CPU p99 (N1) | 0.400 ms | ≤ 1.515 ms |
| Frame-start p99 (N2) | 6.075 ms | ≤ 6.667 ms |
| Frame intervals over 9.091 ms (N2) | 0 / 49 500 (0%) | ≤ 0.1% |
| Post-acquire interval p99 | 6.086 ms | — |

The synthetic KFLOG agreed with the benchmark timing, validated with zero
errors and warnings, and replayed bit-identically.

### 7.7 H1 steady-state allocations (N5)

The headless check uses the capture ring, input intake, trainer frame
drain and simulation, fixed-record codec, and periodic KFLOG group encoder.
It reuses the frame records, encoder storage and output buffer. Allocation
counting starts after 360 warm-up frames, once the source, shot/target
records and periodic flush buffers have been exercised.

```bash
cargo test --release --locked -p kf-trainer --features alloc-probe \
  n5_steady_state_allocations -- --nocapture
```

| H1 workload at 165 simulated fps | Measured frames | Allocations | Requested bytes |
|---|---:|---:|---:|
| 1 kHz synthetic input, 1 active target | 4 950 | 0 | 0 |
| 8 kHz synthetic input, 3 active targets | 4 950 | 0 | 0 |

Both runs exercised shots, hits and target replacement. At each input rate
the fixture encoded 312 groups across warm-up and measurement. The test
also checks that the allocator counts a deliberate allocation and runs
as an Ubuntu CI guard. N5 covers headless encode into a reused output
buffer. Setup, trial teardown, error paths and storage-worker ownership or
I/O are outside the measured interval. [Allocation counter API](https://docs.rs/allocation-counter/0.8.1/allocation_counter/)

### 7.8 H1 renderer and HUD allocations (N6)

An opt-in `alloc-probe` release build ran a 60-second synthetic trial on H1
at 1080 × 680 and 164.999 Hz with FIFO and requested maximum frame latency
1. The inactive window sustained 165 fps, with 9 900 sampled frames after
the 180-frame warm-up. The probe counts Rust allocator requests and bytes
on the window thread while it runs renderer and HUD calls, including
acquisition, submit and present. Recorder, simulation, window-event input
handling and native driver allocations are outside the scope.

| Scope | Frames | Requests/frame p50 / p99 / max | Requested bytes/frame p50 / p99 / max |
|---|---:|---:|---:|
| Renderer and HUD | 9 900 | 103 / 204 / 335 | 18 477 / 68 973 / 115 878 |
| Renderer | 9 900 | 101 / 101 / 101 | 15 789 / 15 789 / 16 497 |
| HUD | 9 900 | 2 / 104 / 234 | 2 688 / 53 612 / 99 381 |
| Cached HUD | 9 626 | 2 / 2 / 2 | 2 688 / 2 688 / 2 688 |
| Rebuilt HUD | 274 | 104 / 218 / 234 | 53 612 / 84 876 / 99 381 |

The initial H1 ceiling for this workload is 256 requests and 80 KiB
combined per frame at p99. The allocation probe changes the allocator and
is used for N6. The ordinary release runs in §7.3–§7.6 provide the timing
baseline. The synthetic recording validated and replayed bit-identically.

```bash
cargo run --release --locked -p kf-trainer --features alloc-probe -- \
  --benchmark 60 <output-dir>
```

### 7.9 M7 optical cross-check exception

On 2026-12-11 the user confirmed that H1 has no optical equipment available
and accepted the optical panel-cadence cross-check as a documented M7
hardware exception. The five-minute runs in §7.3 and §7.6 establish the H1
host-side N2 result. The timing of physical scanout and whether individual
stalls repeated a frame remain unmeasured. This exception applies to M7.

## 8. M8 browser checks on H1 (2026-12-11)

### 8.1 W1 transfer size and artifact selection

Release Wasm built with the pinned Rust and wasm-bindgen, with size measured
across the static shell, service worker, JavaScript and Wasm. Brotli uses
quality 6. The dual build meets the 3 MB goal and 6 MB ceiling with both
compressions. The WebGL2-only build saves about 50 kB Brotli. Keep the dual
artifact so adapter selection can fall back without another download.

| Artifact | Brotli (bytes) | gzip (bytes) | Uncompressed (bytes) |
|---|---:|---:|---:|
| WebGPU and WebGL2 | 1,293,377 | 1,603,375 | 5,499,573 |
| WebGPU only | 406,553 | 475,850 | 1,582,376 |
| WebGL2 only | 1,244,007 | 1,534,756 | 5,199,948 |

### 8.2 W2 and W3 startup

Playwright drives 20 fresh Chromium 158 contexts on H1, using SwiftShader
and CDP set to 50 Mbit/s for the cold visit. The second navigation in each
context runs offline through the installed service worker. Timing ends at
the first rendered frame with the scripted trial control enabled. Use
`node web/tests/browser.mjs benchmark` to rerun. A two-version offline
check also confirmed the service-worker update waited for the open recording
tab, then served the updated build offline in a new tab.

| Check | Median | Maximum | Budget |
|---|---:|---:|---:|
| W2 cold at 50 Mbit/s | 332 ms | 340 ms | 4000 ms |
| W3 offline service-worker cache | 128 ms | 135 ms | 1500 ms |

### 8.3 E11, replay and W10

The WebGPU runner uses Chromium's software Vulkan settings. [Chromium pixel tests](https://chromium.googlesource.com/chromium/src/%2B/master/content/test/gpu/gpu_tests/pixel_test_pages.py)

Chromium WebGPU SwiftShader and WebGL2 ANGLE SwiftShader matched the E11
reference projection in all eight size cases at each DPR. Readback hashes
were `b8db43025e4b73ea` at DPR 1 and `f343866cdcd6e98d` at DPR 1.25 on both.
Chromium and Firefox exports matched their OPFS source bytes after native
unpack and replayed bit-identically. The browser import independently ran
the same replay check.

W10 forced Chromium's origin quota to 5,587,936 bytes in an incognito
context. The export preserved 59 frames over 11 valid committed groups and
reported nine dropped chunks and terminal `storage_error`. Native validation
reported zero corrupt chunks.

The CI snapshot passed Chromium 151 WebGPU and WebGL2 E11 and replay,
Firefox 153 WebGL2 replay under Mesa on virtual X11, and the W10 check
with 60 frames over 12 valid groups.
[GitHub Actions run 48821944763](https://github.com/0zLloen/kineforge/actions/runs/48821944763)

The frame cadence shown in the headless smoke is browser-scheduled. H1's
physical refresh and the headed W4 budget require a separate measurement.
For W9 fault-injection smoke, destroying the WebGPU device or losing the
WebGL2 context during recording preserved the OPFS log in 29 ms and 128 ms,
respectively, from the injected fault to readback. The graphics retry restored
the trainer in both cases. W8 page-close durability has a separate procedure.

## 9. M10 maximum-concurrency foreground run on H1 (2026-12-12)

The release trainer ran the switching preset with 64 concurrent targets,
8,192 scheduled targets, and zero delay before replacements. Scripted 1 kHz
input went through the normal simulation and recorder. The 1080 × 680 Vulkan
surface used FIFO with requested maximum frame latency 1 and standard render
scheduling. After 180 warm-up frames, the trainer sustained 165.00 fps for
300.00 s at 164.999 Hz. All 49,500 measured frames were focused. The log shows
64 live targets on 49,439 frames and 63 on 61 frames where a replacement
spawned on the next simulation tick. Fifteen whole-GPU utilisation samples
after warm-up ranged from 29% to 52%.

| Metric | Measured | H1 budget |
|---|---:|---:|
| CPU p99 (N1) | 0.275 ms | ≤ 1.515 ms |
| Host frame-start interval p99 (N2) | 6.071 ms | ≤ 6.667 ms |
| Host intervals over 9.091 ms (N2) | 0 / 49,500 (0%) | ≤ 0.1% |
| HUD p99 | 0.162 ms | — |

N1 and both N2 limits passed. The KFLOG agreed with the host measurements,
validated with zero errors and warnings, and replayed all 49,681 logged frames
bit-identically. The replay frame count includes warm-up and shutdown.
