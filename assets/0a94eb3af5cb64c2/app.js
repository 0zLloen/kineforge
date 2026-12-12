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
import { createDemo } from "./demo.js";
import { clearResults, renderResults } from "./results.js";

const $ = (id) => document.getElementById(id);
const training = $("training");
const arena = $("arena");
const scenario = $("scenario");
const pages = Object.fromEntries(["home", "results", "settings", "system"].map(name => [name, $(`screen-${name}`)]));
const navigation = document.querySelectorAll("[data-screen]");
const scenarioCards = document.querySelectorAll("[data-scenario]");
const opts = new URLSearchParams(location.search);
const testing = opts.get("test") === "1";
const gpuChoice = opts.get("backend");
const fileLimit = 64 * 1024 * 1024;
const maxWriteWaitMs = 500;
const hudRefreshMs = 250;
const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)");
const hudReadings = Object.fromEntries([
  "shots", "score", "tracking-time", "game-accuracy", "game-elapsed",
  "game-frame-ms", "game-cpu-ms",
].map(id => [id, $(id)]));
const demo = createDemo(WebTrial, reducedMotion);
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
let screen = "home";
let returnScreen = "home";
let lastFrameStamp = null;
let frameIntervalMs = null;
let frameCpuMs = null;
let hitPulse = null;
const recentResults = new Map();
const oddBindings = { odd_encode_request, odd_decode_response, odd_validate_profile };
const formatPercent = new Intl.NumberFormat(undefined, { style: "percent", maximumFractionDigits: 1 });
const formatSavedAt = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" });
const chromeRelockDelayMs = /Chrome\//.test(navigator.userAgent) ? 1250 : 0;
const milliseconds = (value) => value == null ? "—" : `${value.toFixed(2)} ms`;

function showScreen(name, section) {
  if (name !== "game" && (!pages[name] || run)) return;
  const changed = screen !== name;
  screen = name;
  demo.setActive(name === "home");
  training.hidden = name !== "game";
  for (const [page, node] of Object.entries(pages)) node.hidden = page !== name;
  for (const link of navigation) {
    if (link.closest("nav")) {
      link.classList.toggle("current", link.dataset.screen === name);
      if (link.dataset.screen === name) link.setAttribute("aria-current", "page");
      else link.removeAttribute("aria-current");
    }
  }
  if (name === "game") {
    lastFrameStamp = null;
    resize();
    scheduleFrame();
  } else {
    const destination = section ? $(section) : pages[name].querySelector("h1, h2");
    if (section) destination?.scrollIntoView({ block: "start" });
    else if (changed) window.scrollTo(0, 0);
    if ((changed || section) && destination) {
      destination.tabIndex = -1;
      destination.focus({ preventScroll: true });
    }
  }
  updateControls();
}

function enterGame(mode) {
  if (screen !== "game") returnScreen = screen;
  $("game-mode").textContent = mode;
  $("game-elapsed").textContent = "00:00.0";
  $("game-accuracy").textContent = "—";
  $("game-frame-ms").textContent = "—";
  $("game-cpu-ms").textContent = "—";
  $("game-input").textContent = mode;
  $("game-recording").textContent = "Off";
  showScreen("game");
}

function leaveArena(name = returnScreen) {
  hitPulse?.cancel();
  $("system-frame-ms").textContent = milliseconds(frameIntervalMs);
  $("system-cpu-ms").textContent = milliseconds(frameCpuMs);

  if (training.classList.contains("training-expanded")) expandArena(false);
  if (document.fullscreenElement === training) void document.exitFullscreen().catch(() => {});
  showScreen(name);
}

for (const link of navigation) {
  if (link.id !== "game-back") link.addEventListener("click", () => showScreen(link.dataset.screen, link.dataset.section));
}

const settingTabs = [...document.querySelectorAll("[data-settings]")];
function showSettings(name) {
  for (const tab of settingTabs) {
    const selected = tab.dataset.settings === name;
    tab.setAttribute("aria-selected", selected);
    tab.tabIndex = selected ? 0 : -1;
    $(`settings-${tab.dataset.settings}`).hidden = !selected;
  }
}
for (const tab of settingTabs) {
  tab.addEventListener("click", () => showSettings(tab.dataset.settings));
  tab.addEventListener("keydown", (event) => {
    const index = settingTabs.indexOf(tab);
    const next = event.key === "Home" ? 0 : event.key === "End" ? settingTabs.length - 1
      : event.key === "ArrowLeft" ? (index - 1 + settingTabs.length) % settingTabs.length
      : event.key === "ArrowRight" ? (index + 1) % settingTabs.length : null;
    if (next === null) return;
    event.preventDefault();
    settingTabs[next].click();
    settingTabs[next].focus();
  });
}

function showInput(label) {
  statusReading("input", label, label === "Mouse unavailable" || label === "Adjusted mouse" ? "warning" : "ready");
  $("game-input").textContent = label;
}

function statusReading(section, text, health = "ready") {
  const reading = $(`status-${section}`);
  reading.textContent = text;
  reading.parentElement.dataset.health = health;
}

function recordStatus(state, message) {
  const status = $("record-status");
  status.dataset.state = state;
  status.textContent = message;
  const summary = {
    idle: "Idle", unavailable: "Unavailable", recording: "Recording", practice: "Unrecorded",
    complete: "Saved", storage_error: "Interrupted", error: "Error",
  }[state];

  const health = state === "error" || state === "storage_error" ? "error" : state === "unavailable" ? "warning" : "ready";
  statusReading("recording", summary, health);
  $("game-recording").textContent = state === "recording" ? "On" : state === "storage_error" ? "Interrupted" : "Off";
}

function renderStatus(backend, message, overlay = "") {
  const status = $("render-status");
  status.dataset.backend = backend;
  status.textContent = message;
  $("gpu-capability").textContent = message;
  $("arena-message").textContent = overlay;
  $("arena-message").hidden = !overlay;
  const label = backend === "webgpu" ? "WebGPU" : backend === "webgl2" ? "WebGL2 fallback"
    : backend === "pending" ? "Checking" : "Unavailable";
  statusReading("graphics", label, backend === "webgl2" ? "warning" : backend === "none" || backend === "lost" ? "error" : "ready");
}

function updateControls() {
  $("start-session").disabled = !renderer || starting || Boolean(run) || oddBusy || !storageChecked;
  $("practice-pointer").disabled = !renderer || starting || Boolean(run) || oddBusy || !canLockPointer() || performance.now() < relockAfter;
  $("stop-session").disabled = !run || run.stopping;
  $("game-back").hidden = Boolean(run);
  scenario.disabled = !renderer || starting || Boolean(run);
  for (const card of scenarioCards) card.disabled = starting || Boolean(run);
  $("retry-render").hidden = Boolean(renderer) || !ready || Boolean(run);
  $("video-fullscreen").disabled = !renderer || starting || Boolean(run);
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
  if (!box.width || !box.height) return;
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
      renderer.set_accent_crosshair($("crosshair-style").value === "ice");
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
  $("home-play-guidance").textContent = canLockPointer()
    ? "Mouse practice stays unrecorded." : "Mouse practice requires a compatible mouse and browser.";
  $("home-scripted-link").hidden = canLockPointer();
  if (!run) showInput(canLockPointer() ? "Mouse available" : "Mouse unavailable");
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
  for (const id of recentResults.keys()) if (!ids.includes(id)) recentResults.delete(id);
  const recent = [...recentResults].reverse().slice(0, 4);
  if (recent.length < 4) {
    const previous = [];
    for (const id of ids) {
      if (recentResults.has(id)) continue;
      try {
        const file = await readRecording(id);
        previous.push([id, file.lastModified]);
      } catch {
        // A recording may still be open in another tab.
      }
    }
    previous.sort((a, b) => b[1] - a[1]);
    for (const [id, modified] of previous.slice(0, 4 - recent.length)) {
      recent.push([id, { scenario: `Saved session · ${formatSavedAt.format(modified)}` }]);
    }
  }
  const rows = recent.map(([id, summary]) => {
    const row = document.createElement("tr");
    const open = document.createElement("button");
    open.type = "button";
    open.className = "text-button";
    open.textContent = summary.scenario;
    open.title = id;
    open.addEventListener("click", () => {
      select.value = id;
      updateControls();
      void inspectSession(readRecording(id));
    });
    row.insertCell().append(open);
    row.insertCell().textContent = summary.score == null ? "—" : `${summary.score} pt`;
    row.insertCell().textContent = summary.shots == null ? "—" : `${summary.hits} / ${summary.shots}`;
    row.insertCell().textContent = summary.duration_ns == null ? "—" : `${(summary.duration_ns / 1e9).toFixed(2)} s`;
    return row;
  });
  if (!rows.length) {
    const row = document.createElement("tr");
    const cell = row.insertCell();
    cell.colSpan = 4;
    cell.textContent = ids.length ? "Select a local recording to inspect it." : "No saved results yet.";
    rows.push(row);
  }
  $("recent-results").replaceChildren(...rows);
  updateControls();
}

async function checkStorage() {
  recordingAvailable = !(testing && opts.get("recording") === "off") && await probeRecording();
  storageChecked = true;
  $("storage-capability").textContent = recordingAvailable ? "Local browser storage available" : "Recording unavailable";
  statusReading("storage", recordingAvailable ? "Local" : "Unavailable", recordingAvailable ? "ready" : "warning");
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
  const started = performance.now();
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
      frameIntervalMs = lastFrameStamp == null ? null : stamp - lastFrameStamp;
      lastFrameStamp = stamp;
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
      if (stamp - lastHudAt >= hudRefreshMs) {
        showScore(current);
        lastHudAt = stamp;
      }
      frameCpuMs = performance.now() - started;
    }
  } catch (error) {
    void graphicsLost(error.message);
    return;
  }
  scheduleFrame();
}

function showScore(current) {
  const stats = JSON.parse(current.trial.score());
  if (!current.stopping && stats.hits > current.hudHits && !reducedMotion.matches) {
    hitPulse ??= $("hit-feedback").animate([{ opacity: 0.9 }, { opacity: 0 }], 145);
    hitPulse.currentTime = 0;
    hitPulse.play();
  }
  current.hudHits = stats.hits;
  if (stats.time_on_target != null) {
    updateReading("tracking-time", formatPercent.format(stats.time_on_target));
  } else {
    updateReading("shots", `${stats.hits} / ${stats.shots}`);
    updateReading("game-accuracy", stats.shots > 0 ? formatPercent.format(stats.hits / stats.shots) : "—");
  }
  updateReading("score", String(stats.score ?? "—"));
  const tenths = Math.floor((stats.duration_ns ?? 0) / 1e8);
  const minutes = String(Math.floor(tenths / 600)).padStart(2, "0");
  const seconds = String(Math.floor(tenths / 10) % 60).padStart(2, "0");
  updateReading("game-elapsed", `${minutes}:${seconds}.${tenths % 10}`);
  updateReading("game-frame-ms", milliseconds(frameIntervalMs));
  updateReading("game-cpu-ms", milliseconds(frameCpuMs));
  return stats;
}

function updateReading(id, text) {
  const reading = hudReadings[id];
  if (reading.textContent !== text) reading.textContent = text;
}

async function startSession() {
  if (!renderer || starting || run) return;
  const selectedRenderer = renderer;
  starting = true;
  enterGame("Scripted trial");
  frameIntervalMs = null;
  frameCpuMs = null;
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
    showInput("Scripted");
    if (storage) recordStatus("recording", "Recording scripted input locally.");
    if (document.hidden) visibility(true);
    scheduleFrame();
  } catch (error) {
    recordStatus("error", error.message);
  } finally {
    starting = false;
    if (!run && screen === "game") leaveArena();
    updateControls();
  }
}

async function startPointerPractice() {
  if (!renderer || starting || run || performance.now() < relockAfter) return;
  const selectedRenderer = renderer;
  const target = canvas;
  starting = true;
  enterGame("Mouse practice");
  frameIntervalMs = null;
  frameCpuMs = null;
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
    showInput(unadjusted ? "Unadjusted mouse" : "Adjusted mouse");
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
      $("home-play-guidance").textContent = "Unadjusted movement refused. Try adjusted practice.";
    } else {
      $("pointer-capability").textContent = `${error.message} Retry or run the scripted trial.`;
      $("home-play-guidance").textContent = `${error.message} Retry or run a scripted trial.`;
      $("home-scripted-link").hidden = false;
      relockAfter = performance.now() + chromeRelockDelayMs;
      setTimeout(updateControls, chromeRelockDelayMs + 10);
    }
  } finally {
    starting = false;
    if (!run && screen === "game") leaveArena();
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
  let finalStats = null;
  let saved = false;
  const durationMs = elapsed(current);
  try {
    current.trial.end(durationMs, contextLost);
    finalStats = showScore(current);
    if (current.storage) {
      await current.pending;
      postGroup(current, true);
      await current.pending;
      const error = current.failed;
      const rate = current.frameSpanMs > 0 ? 1000 * current.frameIntervals / current.frameSpanMs : undefined;
      const tail = current.trial.finish(error ? current.storage.committed : undefined, rate, contextLost);
      await current.storage.close(tail);
      saved = true;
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
    if (saved && finalStats) recentResults.set(current.id, {
      ...finalStats,
      scenario: scenario.selectedOptions[0].textContent,
    });
    try { await refreshSaved(current.id); } catch { /* The storage error status remains visible. */ }
    showInput(canLockPointer() ? "Mouse available" : "Mouse unavailable");
    leaveArena("results");
    if (saved && $("saved-sessions").value === current.id) {
      void inspectSession(readRecording(current.id));
    } else {
      inspectionId += 1;
      const report = $("import-result");
      report.dataset.state = "idle";
      report.textContent = $("record-status").textContent;
      clearResults();
      if (finalStats) renderResults({
        practice: finalStats,
        scenario: scenario.value,
        source: current.pointer ? null : { input_level: "synthetic" },
        end: { end_reason: contextLost ? "context_lost" : finalStats.score == null ? "user" : "completed" },
      });
    }
    updateControls();
  }
}

function visibility(hidden) {
  firstFrame = null;
  intervalCount = 0;
  lastFrameStamp = null;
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

async function inspectSession(source) {
  if (screen !== "results") showScreen("results");
  const request = ++inspectionId;
  const result = $("import-result");
  result.dataset.state = "reading";
  result.textContent = "Reading session…";
  clearResults();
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
    renderResults(inspection);
  } catch (error) {
    if (request !== inspectionId) return;
    result.dataset.state = "invalid";
    result.textContent = `Unable to inspect the session. ${error.message}`;
  }
}

function showScenario(selectedByUser = false) {
  const title = scenario.selectedOptions[0].textContent;
  $("scenario-heading").textContent = title;
  $("home-scenario").textContent = title;
  $("home-scenario").classList.toggle("long", title.length > 11);
  for (const card of scenarioCards) {
    const selected = card.dataset.scenario === scenario.value;
    card.setAttribute("aria-pressed", selected);
    if (selected) {
      $("home-scenario-description").textContent = card.dataset.description;
      $("demo-radius").textContent = card.dataset.radius;
      $("demo-property").textContent = card.dataset.property;
      $("demo-value").textContent = card.dataset.value;
    }
  }
  $("home-art-use").setAttribute("href", `#motion-${scenario.value.split(".").at(-1)}`);
  if (ready) demo.select(scenario.value, scenario.selectedIndex, selectedByUser);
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
}
scenario.addEventListener("change", () => showScenario(true));
for (const card of scenarioCards) card.addEventListener("click", () => {
  scenario.value = card.dataset.scenario;
  showScenario(true);
});

$("start-session").addEventListener("click", startSession);
$("practice-pointer").addEventListener("click", startPointerPractice);
$("stop-session").addEventListener("click", () => stopSession());
$("retry-render").addEventListener("click", initGraphics);
$("toggle-fullscreen").addEventListener("click", toggleFullscreen);
$("game-back").addEventListener("click", () => { if (!run) leaveArena(); });
$("video-fullscreen").addEventListener("click", () => {
  enterGame("Arena preview");
  void toggleFullscreen();
});
$("crosshair-style").addEventListener("change", (event) => {
  const accent = event.currentTarget.value === "ice";
  $("settings-crosshair").dataset.crosshair = accent ? "ice" : "white";
  renderer?.set_accent_crosshair(accent);
});
document.addEventListener("fullscreenchange", updateFullscreenControl);
document.addEventListener("keydown", (event) => {
  if (event.key !== "Escape" || screen !== "game" || document.pointerLockElement || run?.pointer) return;
  if (run) {
    event.preventDefault();
    void stopSession();
  } else {
    event.preventDefault();
    leaveArena();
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
showSettings("mouse");
showScenario();
matchMedia("(any-pointer: fine)").addEventListener("change", () => {
  updateCapabilities();
  updateControls();
});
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
  showScenario();
  $("sensitivity").dispatchEvent(new Event("input"));
  await initGraphics();
} catch (error) {
  $("demo-state").textContent = "Trainer could not load";
  renderStatus("none", "Trainer could not load", error.message);
  updateControls();
}
