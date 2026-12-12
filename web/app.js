import init, {
  WebRenderer, WebTrial, inspect_session, pack_session, travel_cm,
  odd_encode_request, odd_decode_response, odd_validate_profile,
} from "./pkg/kf_web.js";
import {
  exportRecording, listRecordings, missingRecordings, openRecording, probeRecording,
  readRecording, requestPersistence,
} from "./storage.js";
import { registerOffline } from "./offline.js";
import { PointerPractice, requestPracticeLock } from "./pointer.js";
import { connectOdd } from "./odd.js";

const $ = (id) => document.getElementById(id);
const training = $("training");
const arena = $("arena");
const scenario = $("scenario");
const opts = new URLSearchParams(location.search);
const testing = opts.get("test") === "1";
const gpuChoice = opts.get("backend");
const fileLimit = 64 * 1024 * 1024;
const maxWriteWaitMs = 500;
let canvas = arena.querySelector("canvas");
let renderer = null;
let preview = null;
let run = null;
let rafRequest = 0;
let recordingAvailable = false;
let storageChecked = false;
let starting = false;
let ready = false;
let latestId = null;
let lastHz = null;
let firstFrame = null;
let intervalCount = 0;
let lastHudAt = -Infinity;
let clockResolutionNs = 100_000;
let preferUnadjusted = true;
let relockAfter = 0;
let inspectionId = 0;
let oddDevice = null;
let oddBusy = false;
const oddBindings = { odd_encode_request, odd_decode_response, odd_validate_profile };
const formatPercent = new Intl.NumberFormat(undefined, { style: "percent", maximumFractionDigits: 1 });
const chromeRelockDelayMs = /Chrome\//.test(navigator.userAgent) ? 1250 : 0;

function recordStatus(state, message) {
  const status = $("record-status");
  status.dataset.state = state;
  status.textContent = message;
}

function renderStatus(backend, message, overlay = "") {
  const status = $("render-status");
  status.dataset.backend = backend;
  status.textContent = message;
  $("gpu-capability").textContent = message;
  $("arena-message").textContent = overlay;
  $("arena-message").hidden = !overlay;
}

function updateControls() {
  $("start-session").disabled = !renderer || starting || Boolean(run) || oddBusy || !storageChecked;
  $("practice-pointer").disabled = !renderer || starting || Boolean(run) || oddBusy || !canLockPointer() || performance.now() < relockAfter;
  $("stop-session").disabled = !run || run.stopping;
  scenario.disabled = !renderer || starting || Boolean(run);
  $("retry-render").hidden = Boolean(renderer) || !ready || Boolean(run);
  const hasSavedSession = Boolean($("saved-sessions").value) && !run;
  $("export-session").disabled = !ready || !hasSavedSession;
  $("analyze-session").disabled = !ready || !hasSavedSession;
  $("saved-sessions").disabled = !hasSavedSession;
  $("persist-storage").disabled = !recordingAvailable;
  $("import-session").disabled = !ready;
  const canUseOdd = ready && Boolean(navigator.hid) && !run && !starting && !oddBusy;
  $("odd-connect").disabled = !canUseOdd || Boolean(oddDevice);
  $("odd-disconnect").disabled = !canUseOdd || !oddDevice;
  $("odd-read").disabled = !canUseOdd || !oddDevice;
  $("odd-file").disabled = !canUseOdd || !oddDevice;
  $("odd-apply").disabled = !canUseOdd || !oddDevice || $("odd-file").files.length === 0;
  if (renderer && ready && storageChecked && !performance.getEntriesByName("kf-first-interactive").length) {
    performance.mark("kf-first-interactive");
  }
}

async function oddOperation(operation) {
  if (oddBusy || starting || run) return;
  oddBusy = true;
  updateControls();
  try {
    $("odd-status").textContent = await operation();
  } catch (error) {
    $("odd-status").textContent = error.message || String(error);
  } finally {
    oddBusy = false;
    updateControls();
  }
}

$("odd-status").textContent = navigator.hid ? "Choose a compatible device to start." : "WebHID is unavailable in this browser.";
navigator.hid?.addEventListener("disconnect", (event) => {
  if (!oddDevice?.matchesDevice(event.device)) return;
  oddDevice = null;
  $("odd-file").value = "";
  $("odd-status").textContent = "Device disconnected.";
  updateControls();
});
$("odd-connect").addEventListener("click", () => void oddOperation(async () => {
  oddDevice = await connectOdd(navigator.hid, oddBindings);
  return oddDevice ? "Connected to compatible ODD firmware." : "No device selected.";
}));
$("odd-disconnect").addEventListener("click", () => void oddOperation(async () => {
  const device = oddDevice;
  oddDevice = null;
  $("odd-file").value = "";
  await device?.close();
  return "Device disconnected.";
}));
$("odd-read").addEventListener("click", () => void oddOperation(async () => {
  const bytes = await oddDevice.readProfile();
  const url = URL.createObjectURL(new Blob([bytes], { type: "application/octet-stream" }));
  const anchor = document.createElement("a");
  anchor.href = url;
  anchor.download = "odd-profile.bin";
  anchor.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
  return "Active profile downloaded.";
}));
$("odd-file").addEventListener("change", updateControls);
$("odd-apply").addEventListener("click", () => void oddOperation(async () => {
  const file = $("odd-file").files[0];
  if (!file || file.size !== 28) throw new Error("Choose a 28-byte ODD profile.");
  await oddDevice.uploadVolatile(new Uint8Array(await file.arrayBuffer()));
  return "Volatile profile applied and verified on readback.";
}));

function fullscreenAvailable() {
  return document.fullscreenEnabled && typeof training.requestFullscreen === "function";
}

function updateFullscreenControl() {
  const control = $("toggle-fullscreen");
  control.textContent = document.fullscreenElement === training ? "Exit fullscreen"
    : training.classList.contains("training-expanded") ? "Return to page"
    : fullscreenAvailable() ? "Fullscreen" : "Expand arena";
}

function expandArena(expanded) {
  training.classList.toggle("training-expanded", expanded);
  document.body.classList.toggle("training-expanded", expanded);
  $("trainer-panels").inert = expanded;
  updateFullscreenControl();
}

async function toggleFullscreen() {
  if (document.fullscreenElement === training) {
    try { await document.exitFullscreen(); } catch { updateFullscreenControl(); }
    return;
  }
  if (training.classList.contains("training-expanded")) {
    expandArena(false);
    return;
  }
  if (fullscreenAvailable()) {
    try {
      await training.requestFullscreen({ navigationUI: "hide" });
      return;
    } catch { /* Embedded browsers can refuse a fullscreen request. */ }
  }
  expandArena(true);
}

function newCanvas() {
  const next = canvas.cloneNode(false);
  next.removeAttribute("width");
  next.removeAttribute("height");
  canvas.replaceWith(next);
  canvas = next;
  next.addEventListener("webglcontextlost", (event) => {
    event.preventDefault();
    if (canvas === next) void graphicsLost("WebGL2 context lost");
  });
  return next;
}

function resize() {
  if (!renderer) return;
  const box = arena.getBoundingClientRect();
  const dpr = devicePixelRatio || 1;
  renderer.resize(Math.max(1, Math.round(box.width * dpr)), Math.max(1, Math.round(box.height * dpr)));
}

async function initGraphics() {
  $("retry-render").hidden = true;
  const backends = gpuChoice === "webgl2" ? ["webgl2"] : gpuChoice === "webgpu" ? ["webgpu"]
    : testing && gpuChoice === "none" ? [] : ["webgpu", "webgl2"];
  for (const backend of backends) {
    renderStatus("pending", `Checking ${backend === "webgpu" ? "WebGPU" : "WebGL2"}`, "Connecting to the graphics device…");
    let candidate;
    try {
      candidate = await WebRenderer.init(newCanvas(), backend);
      renderer = candidate;
      preview ??= WebTrial.for_scenario(scenario.value, false);
      resize();
      if (!preview.preview(renderer)) throw new Error("GPU canvas failed to draw");
      const description = backend === "webgpu" ? "WebGPU" : "WebGL2 fallback";
      const extra = candidate.adapter_name();
      renderStatus(backend, description);
      if (extra) $("gpu-capability").textContent = `${description} · ${extra}`;
      updateControls();
      scheduleFrame();
      return;
    } catch (error) {
      renderer = null;
      candidate?.free();
      console.info(`${backend}: ${error.message}`);
    }
  }
  renderStatus("none", "No usable GPU API", "Enable graphics acceleration or try a browser with WebGPU or WebGL2.");
  updateControls();
}

function canLockPointer() {
  return typeof canvas.requestPointerLock === "function" && matchMedia("(any-pointer: fine)").matches;
}

function updateCapabilities() {
  const isolated = self.crossOriginIsolated;
  const ua = navigator.userAgent;
  clockResolutionNs = /Firefox\//.test(ua) ? (isolated ? 20_000 : 1_000_000)
    : /Chrome\//.test(ua) ? (isolated ? 5_000 : 100_000) : 1_000_000;
  $("clock-capability").textContent = isolated ? "Active" : "Timing precision reduced (100 µs–1 ms)";
  $("pointer-capability").textContent = canLockPointer()
    ? "Available for mouse practice" : "Unavailable. Scripted trials remain available.";
}

async function refreshSaved(preferred = $("saved-sessions").value) {
  const select = $("saved-sessions");
  const ids = await listRecordings();
  select.replaceChildren(...ids.map((id) => new Option(id, id)));
  if (!ids.length) select.append(new Option("No saved sessions", ""));
  if (ids.includes(preferred)) select.value = preferred;
  const missing = await missingRecordings();
  $("missing-recordings").hidden = missing.length === 0;
  $("missing-recordings").textContent = missing.length ? `Missing unexported recordings: ${missing.join(", ")}` : "";
  updateControls();
}

async function checkStorage() {
  recordingAvailable = !(testing && opts.get("recording") === "off") && await probeRecording();
  storageChecked = true;
  recordStatus(recordingAvailable ? "idle" : "unavailable", recordingAvailable
    ? "Scripted sessions are stored in this browser."
    : "Recording unavailable in this browser or mode. Practice is available.");
  try { await refreshSaved(); } catch { /* Reading old sessions may be disabled in this browser mode. */ }
  updateControls();
}

function scheduleFrame() {
  if (!rafRequest && renderer && !document.hidden) rafRequest = requestAnimationFrame(frame);
}

function elapsed(current) { return Math.max(0, performance.now() - current.epoch); }

function frame(stamp) {
  rafRequest = 0;
  if (!renderer || document.hidden) return;
  const current = run;
  if (firstFrame === null) firstFrame = stamp;
  else intervalCount += 1;
  if (stamp - firstFrame >= 1000) {
    lastHz = intervalCount * 1000 / (stamp - firstFrame);
    $("cadence").textContent = `${lastHz.toFixed(1)} Hz`;
    $("cadence").title = "Achieved requestAnimationFrame cadence in this browser";
    firstFrame = stamp;
    intervalCount = 0;
  }
  try {
    if (renderer.lost()) throw new Error("Graphics device disconnected");
    if (current && !current.stopping && (!current.pending || performance.now() - current.writeAt < maxWriteWaitMs)) {
      if (current.pointer) current.trial.pointer_frame(renderer, elapsed(current), current.pointer.drain());
      else {
        if (current.lastRaf !== null) {
          current.frameIntervals += 1;
          current.frameSpanMs += stamp - current.lastRaf;
        }
        current.lastRaf = stamp;
        current.trial.frame(renderer, elapsed(current));
      }
      postGroup(current, false);
      if (stamp - lastHudAt >= 150) {
        showScore(current);
        lastHudAt = stamp;
      }
    }
  } catch (error) {
    void graphicsLost(error.message);
    return;
  }
  scheduleFrame();
}

function showScore(current) {
  const stats = JSON.parse(current.trial.score());
  $("shots").textContent = `${stats.hits} / ${stats.shots}`;
  $("score").textContent = stats.score ?? "—";
  $("tracking-time").textContent = stats.time_on_target == null ? "—" : formatPercent.format(stats.time_on_target);
}

async function startSession() {
  if (!renderer || starting || run) return;
  const selectedRenderer = renderer;
  starting = true;
  updateControls();
  try {
    let trial = WebTrial.for_scenario(scenario.value, false);
    let storage = null;
    const id = crypto.randomUUID();
    const epoch = performance.now();
    if (recordingAvailable) {
      try {
        const initial = trial.open(id, self.crossOriginIsolated, clockResolutionNs, selectedRenderer.backend(), epoch);
        storage = await openRecording(id, initial);
        trial.written(storage.committed);
        latestId = id;
      } catch (error) {
        trial.free();
        trial = WebTrial.for_scenario(scenario.value, false);
        recordStatus("unavailable", `Recording unavailable. Practice is active. ${error.message}`);
      }
    }
    if (renderer !== selectedRenderer) {
      try { await storage?.discard(); } finally { trial.free(); }
      return;
    }
    run = {
      trial, storage, id, epoch, pending: null, writeAt: 0, force: false,
      failed: null, stopping: false, lastRaf: null, frameIntervals: 0, frameSpanMs: 0,
    };
    showScore(run);
    if (storage) recordStatus("recording", "Recording scripted input locally.");
    if (document.hidden) visibility(true);
    scheduleFrame();
  } catch (error) {
    recordStatus("error", error.message);
  } finally {
    starting = false;
    updateControls();
  }
}

async function startPointerPractice() {
  if (!renderer || starting || run || performance.now() < relockAfter) return;
  const selectedRenderer = renderer;
  const target = canvas;
  starting = true;
  updateControls();
  try {
    const unadjusted = await requestPracticeLock(target, preferUnadjusted);
    if (renderer !== selectedRenderer || document.hidden) {
      if (document.pointerLockElement === target) document.exitPointerLock();
      return;
    }
    let trial;
    try { trial = WebTrial.for_scenario(scenario.value, true); }
    catch (error) { document.exitPointerLock(); throw error; }
    const pointer = new PointerPractice(target, (message) => {
      $("pointer-capability").textContent = message;
      void stopSession();
    });
    run = { trial, pointer, epoch: performance.now(), stopping: false };
    showScore(run);
    recordStatus("practice", "Mouse practice stays off the session log.");
    $("pointer-capability").textContent = unadjusted
      ? "Unadjusted movement · Escape releases the mouse"
      : "Adjusted movement · acceleration may apply · Escape releases the mouse";
    scheduleFrame();
  } catch (error) {
    if (preferUnadjusted) {
      preferUnadjusted = false;
      $("practice-pointer").textContent = "Try adjusted practice";
      $("pointer-capability").textContent = "Unadjusted movement refused. You can try adjusted practice.";
    } else {
      $("pointer-capability").textContent = `${error.message} Retry or run the scripted trial.`;
      relockAfter = performance.now() + chromeRelockDelayMs;
      setTimeout(updateControls, chromeRelockDelayMs + 10);
    }
  } finally {
    starting = false;
    updateControls();
  }
}

function postGroup(current, force) {
  if (!current.storage || current.failed) return;
  if (current.pending) {
    current.force ||= force;
    return;
  }
  const bytes = current.trial.cut(force);
  if (!bytes.length) return;
  current.writeAt = performance.now();
  current.pending = current.storage.append(bytes).then((length) => {
    current.trial.written(length);
  }).catch((error) => {
    current.failed = error;
  }).finally(() => {
    current.pending = null;
    if (current.stopping) return;
    if (current.failed) void stopSession();
    else if (current.force) {
      current.force = false;
      postGroup(current, true);
    }
  });
}

async function stopSession(contextLost = false) {
  const current = run;
  if (!current || current.stopping) return;
  current.stopping = true;
  updateControls();
  try {
    current.trial.end(elapsed(current), contextLost);
    showScore(current);
    if (current.storage) {
      await current.pending;
      postGroup(current, true);
      await current.pending;
      const error = current.failed;
      const rate = current.frameSpanMs > 0 ? 1000 * current.frameIntervals / current.frameSpanMs : undefined;
      const tail = current.trial.finish(error ? current.storage.committed : undefined, rate, contextLost);
      await current.storage.close(tail);
      recordStatus(error ? "storage_error" : "complete", error
        ? "Storage full or unavailable. The saved part is ready to export."
        : "Session saved in this browser.");
    } else if (current.pointer) {
      recordStatus(recordingAvailable ? "idle" : "unavailable", "Mouse practice ended.");
    } else {
      recordStatus("unavailable", "Practice ended. Recording was unavailable.");
    }
  } catch (error) {
    if (current.storage) {
      try { await current.storage.close(new Uint8Array()); } catch { /* The worker may have closed already. */ }
    }
    recordStatus("storage_error", `Storage interrupted the session. Export the saved part. ${error.message}`);
  } finally {
    if (current.pointer) {
      current.pointer.close();
      relockAfter = performance.now() + chromeRelockDelayMs;
      setTimeout(updateControls, chromeRelockDelayMs + 10);
    }
    current.trial.free();
    run = null;
    try { await refreshSaved(current.id); } catch { /* The storage error status remains visible. */ }
    updateControls();
  }
}

function visibility(hidden) {
  firstFrame = null;
  intervalCount = 0;
  if (hidden && run?.pointer) {
    void stopSession();
    return;
  }
  if (run && !run.stopping) {
    try {
      run.lastRaf = null;
      run.trial.visibility(elapsed(run), hidden);
      postGroup(run, true);
    } catch (error) {
      recordStatus("error", error.message);
      void stopSession();
    }
  }
  if (!hidden) scheduleFrame();
}

async function graphicsLost(message) {
  if (!renderer) return;
  console.warn(`Trainer graphics interrupted: ${message}`);
  const lost = renderer;
  renderer = null;
  lost.free();
  renderStatus("lost", message, "Graphics interrupted. Retry graphics to start another trial.");
  await stopSession(true);
  updateControls();
}

async function exportSelected() {
  const id = $("saved-sessions").value;
  if (!id) return;
  try {
    await exportRecording(id, async (file) => {
      if (file.size >= fileLimit) throw new Error("This recording exceeds the 64 MiB archive limit.");
      return pack_session(new Uint8Array(await file.arrayBuffer()));
    }, { savePicker: !testing });
    if ($("record-status").dataset.state === "complete") recordStatus("complete", "Session exported.");
  } catch (error) {
    if (error.name !== "AbortError") recordStatus("error", `Export failed. ${error.message}`);
  }
}

function showStats(element, stats) {
  element.replaceChildren(...stats.flatMap(([label, value]) => {
    const term = document.createElement("dt");
    const definition = document.createElement("dd");
    term.textContent = label;
    definition.textContent = value;
    return [term, definition];
  }));
}

const degrees = (radians) => radians == null ? "—" : `${(radians * 180 / Math.PI).toFixed(3)}°`;

function showFlickAnalysis(summary) {
  const section = $("flick-analysis");
  section.hidden = !summary;
  if (!summary) return;
  $("trajectory-clock").hidden = !summary.shots_with_trajectory;
  const stats = [
    ["Hits / shots", `${summary.hits} / ${summary.shots}`],
    ["Accuracy", summary.accuracy == null ? "—" : formatPercent.format(summary.accuracy)],
    ["Mean angle to target", degrees(summary.mean_angular_error_rad)],
    ["Mean along-axis error", degrees(summary.mean_endpoint_along_rad)],
    ["Mean across-axis error", degrees(summary.mean_endpoint_across_rad)],
    ["Shot paths measured", `${summary.shots_with_trajectory} / ${summary.shots}`],
  ];
  if (summary.shots_with_trajectory > 0) {
    const time = (ns) => `${(ns / 1e6).toFixed(1)} ms`;
    stats.push(
      ["Mean spawn to onset", time(summary.mean_spawn_to_onset_ns)],
      ["Mean onset to shot", time(summary.mean_movement_time_ns)],
      ["Mean peak overshoot", degrees(summary.mean_peak_overshoot_rad)],
      ["Mean corrective bursts", summary.mean_corrective_bursts.toFixed(1)],
    );
  }
  const fitts = summary.fitts_throughput;
  const usable = `${fitts.samples} ${fitts.samples === 1 ? "shot" : "shots"}`;
  stats.push(["Fitts throughput", fitts.bits_per_second == null
    ? `— (${usable})` : `${fitts.bits_per_second.toFixed(2)} bits/s (${usable})`]);
  showStats($("flick-metrics"), stats);
  $("directional-bias").querySelector("tbody").replaceChildren(...summary.directional_bias.map((sector) => {
    const row = document.createElement("tr");
    const direction = document.createElement("th");
    direction.scope = "row";
    direction.textContent = sector.direction.replace("_", " ");
    row.append(direction);
    row.insertCell().textContent = sector.samples;
    for (const [mean, interval] of [
      [sector.mean_along_rad, sector.along_ci95_rad],
      [sector.mean_across_rad, sector.across_ci95_rad],
    ]) {
      const cell = row.insertCell();
      cell.textContent = degrees(mean);
      if (interval) {
        const bounds = document.createElement("small");
        bounds.textContent = `${degrees(interval[0])} to ${degrees(interval[1])}`;
        cell.append(bounds);
      }
    }
    return row;
  }));
}

function showTrackingAnalysis(summary) {
  $("tracking-analysis").hidden = !summary;
  if (!summary) return;
  showStats($("tracking-metrics"), [
    ["Tracking samples", summary.samples],
    ["RMS aim error", degrees(summary.rms_error_rad)],
    ["Time on target", summary.time_on_target == null ? "—" : formatPercent.format(summary.time_on_target)],
    ["Tracking lag", summary.lag_ns == null ? "—" : `${(summary.lag_ns / 1e6).toFixed(0)} ms`],
    ["Lag correlation", summary.lag_correlation == null ? "—" : summary.lag_correlation.toFixed(3)],
  ]);
}

async function inspectSession(source) {
  const request = ++inspectionId;
  const result = $("import-result");
  result.dataset.state = "reading";
  result.textContent = "Reading session…";
  showFlickAnalysis(null);
  showTrackingAnalysis(null);
  try {
    const file = await source;
    if (file.size > fileLimit) throw new Error("Pick a session of 64 MiB or less.");
    const bytes = new Uint8Array(await file.arrayBuffer());
    if (request !== inspectionId) return;
    const inspection = JSON.parse(inspect_session(bytes));
    const replay = inspection.replay;
    const shots = inspection.counts.sim_shot ?? 0;
    result.dataset.state = "complete";
    const activity = inspection.tracking?.summary ? `${inspection.tracking.summary.samples} tracking samples` : `${shots} shots`;
    result.textContent = replay?.identical ? `Valid session · ${replay.frames} frames · ${activity} · bit-identical replay`
      : replay ? `Valid session · ${shots} shots · replay differs${replay.error ? ` (${replay.error})` : ""}`
      : `Valid session · ${shots} shots`;
    const analysisError = inspection.static_flick?.error ?? inspection.tracking?.error;
    if (analysisError) result.textContent += ` · Analysis unavailable (${analysisError})`;
    showFlickAnalysis(inspection.static_flick?.summary);
    showTrackingAnalysis(inspection.tracking?.summary);
  } catch (error) {
    if (request !== inspectionId) return;
    result.dataset.state = "invalid";
    result.textContent = `Unable to inspect the session. ${error.message}`;
  }
}

scenario.addEventListener("change", () => {
  $("scenario-heading").textContent = scenario.selectedOptions[0].textContent;
  const tracks = scenario.value.startsWith("tracking.");
  $("flick-hud").hidden = tracks;
  $("tracking-hud").hidden = !tracks;
  $("shots").textContent = "0 / 0";
  $("score").textContent = "—";
  $("tracking-time").textContent = "—";
  if (!renderer) return;
  const selected = WebTrial.for_scenario(scenario.value, false);
  preview?.free();
  preview = selected;
  try { preview.preview(renderer); } catch (error) { void graphicsLost(error.message); }
});

$("start-session").addEventListener("click", startSession);
$("practice-pointer").addEventListener("click", startPointerPractice);
$("stop-session").addEventListener("click", () => stopSession());
$("retry-render").addEventListener("click", initGraphics);
$("toggle-fullscreen").addEventListener("click", toggleFullscreen);
document.addEventListener("fullscreenchange", updateFullscreenControl);
training.addEventListener("keydown", (event) => {
  if (event.key === "Escape" && training.classList.contains("training-expanded")
      && !document.pointerLockElement && !run?.pointer) {
    event.preventDefault();
    expandArena(false);
    $("toggle-fullscreen").focus();
  }
});
updateFullscreenControl();
$("toggle-fullscreen").disabled = false;
$("export-session").addEventListener("click", exportSelected);
$("analyze-session").addEventListener("click", () => {
  const id = $("saved-sessions").value;
  if (id) void inspectSession(readRecording(id));
});
$("import-session").addEventListener("change", () => {
  const file = $("import-session").files[0];
  if (file) void inspectSession(file);
});
$("persist-storage").addEventListener("click", async () => {
  const persisted = await requestPersistence();
  const current = $("record-status").dataset.state;
  if (current === "idle" || current === "complete") recordStatus(current, persisted
    ? "Persistent storage is enabled." : "The browser did not grant persistent storage. Export a copy to keep it.");
});
$("sensitivity").addEventListener("input", (event) => {
  const data = new FormData(event.currentTarget);
  try { $("distance").value = `${travel_cm(Number(data.get("degrees")), Number(data.get("sensitivity")), Number(data.get("cpi"))).toFixed(2)} cm/360°`; }
  catch (error) { $("distance").value = error.message; }
});
new ResizeObserver(() => {
  resize();
  if (renderer && !run) {
    try { preview.preview(renderer); } catch (error) { void graphicsLost(error.message); }
  }
}).observe(arena);
document.addEventListener("visibilitychange", () => visibility(document.hidden));
window.addEventListener("pagehide", () => visibility(true));

if (testing) {
  window.kineforge = Object.freeze({
    e11: (dpr) => {
      if (!renderer) throw new Error($("render-status").textContent);
      return renderer.run_e11(dpr);
    },
    recordingId: () => run?.id ?? latestId,
    readRecording: async () => {
      // A synced OPFS access handle may exclude readers until closed on some engines.
      const file = await readRecording(run?.id ?? latestId);
      return new Uint8Array(await file.arrayBuffer());
    },
    raf: () => lastHz,
  });
}

updateCapabilities();
void checkStorage();
void registerOffline().then(async (registration) => {
  if (!registration) throw new Error("Service workers unavailable");
  await navigator.serviceWorker.ready;
  $("offline-capability").textContent = "Offline cache ready";
}).catch(() => {
  $("offline-capability").textContent = "Offline cache unavailable";
});
try {
  await init();
  ready = true;
  $("sensitivity").dispatchEvent(new Event("input"));
  await initGraphics();
} catch (error) {
  renderStatus("none", "Trainer could not load", error.message);
  updateControls();
}
