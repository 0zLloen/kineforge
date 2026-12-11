"use strict";
// Browser E0 probe (EXPERIMENT_PLAN.md E0, kf-input WebCapture): summary
// statistics of event timestamps under pointer lock. Privacy: every event is
// folded into running sums and forgotten; movement and coordinates are never
// read. `node probe.js` runs the self-check.

// Time steps in µs: bin i holds edges[i] <= dt < edges[i + 1], the last one
// everything above. Zero and negative steps are counted on their own.
const BIN_EDGES_US = [
  0, 5, 10, 20, 50, 75, 100, 125, 150, 200, 250, 300, 400, 500, 600, 750, 900, 1000, 1100, 1250,
  1500, 1750, 2000, 2500, 3000, 4000, 5000, 6000, 7000, 8000, 10000, 12000, 14000, 16000, 18000,
  20000, 25000, 33000, 50000, 100000,
];
// A longer step is the user pausing: in the histogram, not in mean and SD.
const PAUSE_US = 100000;

// Welford sums of y over x.
class Regression {
  n = 0; mx = 0; my = 0; sxx = 0; sxy = 0; syy = 0;
  add(x, y) {
    this.n += 1;
    const dx = x - this.mx;
    const dy = y - this.my;
    this.mx += dx / this.n;
    this.my += dy / this.n;
    this.sxx += dx * (x - this.mx);
    this.sxy += dx * (y - this.my);
    this.syy += dy * (y - this.my);
  }
}

// Steps between consecutive stamps (ms).
class Steps {
  n = 0; prev = null; minNonzero = null; zero = 0; nonMonotonic = 0; pauses = 0;
  hist = new Array(BIN_EDGES_US.length).fill(0);
  kept = new Regression();
  add(ms) {
    this.n += 1;
    const prev = this.prev;
    this.prev = ms;
    if (prev === null) return;
    // 0.1 µs: finer than any browser clock, coarser than f64 noise.
    const us = Math.round((ms - prev) * 1e4) / 10;
    if (us < 0) { this.nonMonotonic += 1; return; }
    if (us === 0) this.zero += 1;
    else {
      if (this.minNonzero === null || us < this.minNonzero) this.minNonzero = us;
      let bin = BIN_EDGES_US.length - 1;
      while (BIN_EDGES_US[bin] > us) bin -= 1;
      this.hist[bin] += 1;
    }
    if (us > PAUSE_US) this.pauses += 1;
    else this.kept.add(0, us);
  }
  summary() {
    const k = this.kept;
    return {
      n: this.n,
      min_nonzero_dt_us: this.minNonzero,
      zero_dt_pairs: this.zero,
      non_monotonic_pairs: this.nonMonotonic,
      pauses: this.pauses,
      dt_mean_us: k.n > 0 ? k.my : null,
      dt_sd_us: k.n > 1 ? Math.sqrt(k.syy / (k.n - 1)) : null,
      dt_histogram: this.hist,
    };
  }
}

// One event type. `handler` holds performance.now() at handler entry.
class Stream {
  stamps = new Steps(); handler = new Steps(); lag = new Regression();
  add(now, stamp, leafStamps) {
    for (const t of leafStamps) this.stamps.add(t);
    this.handler.add(now);
    this.lag.add(now, stamp - now);
  }
  summary() {
    const { n, mx, my, sxx, sxy, syy } = this.lag;
    const fit = n > 2 && sxx > 0;
    return {
      dispatched: n,
      leaf_time_stamp: this.stamps.summary(),
      handler_performance_now: this.handler.summary(),
      // src_ts − t_ns: the event's stamp minus the handler's clock.
      stamp_minus_handler: {
        mean_us: n > 0 ? my * 1e3 : null,
        drift_ppm: fit ? (sxy / sxx) * 1e6 : null,
        residual_sd_us: fit ? Math.sqrt(Math.max(0, syy - sxy * sxy / sxx) / (n - 2)) * 1e3 : null,
      },
    };
  }
}

// Smallest step of a clock (ms) over a bounded busy loop.
function clockResolution(now) {
  const out = { min_step_us: null, steps: 0 };
  const end = now() + 200;
  let prev = now();
  for (let i = 0; i < 5e6 && out.steps < 200 && prev < end; i += 1) {
    const t = now();
    if (t > prev) {
      const us = Math.round((t - prev) * 1e4) / 10;
      out.steps += 1;
      if (out.min_step_us === null || us < out.min_step_us) out.min_step_us = us;
    }
    prev = t;
  }
  return out;
}

// Engine, version and OS words only; the full user agent string is not kept.
function browser(ua) {
  const find = (re) => (re.exec(ua) || [])[1];
  const [engine, version] =
    /Firefox\//.test(ua) ? ["gecko", find(/Firefox\/([\d.]{1,20})/)]
    : /Chrome\//.test(ua) ? ["chromium", find(/Chrome\/([\d.]{1,20})/)]
    : /AppleWebKit\//.test(ua) ? ["webkit", find(/Version\/([\d.]{1,20})/)]
    : ["other", undefined];
  const os =
    /Android|iPhone|iPad|iPod/.test(ua) ? "other"
    : /Windows NT/.test(ua) ? "windows"
    : /Macintosh/.test(ua) ? "macos"
    : /CrOS/.test(ua) ? "chromeos"
    : /Linux/.test(ua) ? "linux" : "other";
  return { engine, version: version ?? null, os };
}

function main() {
  const el = (id) => document.getElementById(id);
  const target = document.documentElement;
  let streams = null;
  // The latest request with its result, and the one that took the lock.
  let attempt = null;
  let lock = null;
  // How an unadjusted request was refused since the last lock (as in
  // WebCapture, it is part of the next adjusted lock's result).
  let refused = null;
  // A request without an answer: a second one could not be told from it.
  let busy = false;
  let summary = null;
  const resolution = clockResolution(() => performance.now());

  const onMotion = (e) => {
    const now = performance.now();
    if (streams === null || e.pointerType !== "mouse") return;
    const list = e.getCoalescedEvents ? e.getCoalescedEvents() : [];
    // Leaves only: a parent's stamp would count twice.
    streams[e.type].add(now, e.timeStamp, list.length > 1 ? list.map((c) => c.timeStamp) : [e.timeStamp]);
  };
  target.addEventListener("pointerrawupdate", onMotion);
  target.addEventListener("pointermove", onMotion);

  const request = async (m) => {
    if (document.pointerLockElement || busy) return;
    busy = true;
    const unadjusted = m === "unadjusted";
    const a = { mode: m, unadjusted: unadjusted ? "unanswered" : refused ?? "not_requested" };
    attempt = a;
    let read = false;
    const options = { get unadjustedMovement() { read = true; return true; } };
    try {
      const p = unadjusted ? target.requestPointerLock(options) : target.requestPointerLock();
      const isPromise = p instanceof Promise;
      await p;
      if (unadjusted) a.unadjusted = !isPromise ? "rejected:NoPromise" : !read ? "rejected:OptionIgnored" : "resolved";
    } catch (e) {
      const name = String(e && e.name).slice(0, 64);
      if (unadjusted) refused = a.unadjusted = `rejected:${name}`;
      el("status").textContent = `${m} lock refused: ${name}`;
    }
    busy = false;
  };
  el("unadjusted").addEventListener("click", () => request("unadjusted"));
  el("adjusted").addEventListener("click", () => request("adjusted"));

  document.addEventListener("pointerlockchange", () => {
    if (document.pointerLockElement === target) {
      streams = { pointerrawupdate: new Stream(), pointermove: new Stream() };
      lock = attempt;
      refused = null;
      return;
    }
    if (streams === null) return;
    summary = {
      schema: "kineforge.browser_clock_probe/1",
      browser: browser(navigator.userAgent),
      cross_origin_isolated: self.crossOriginIsolated === true,
      device_pixel_ratio: devicePixelRatio,
      lock_mode: lock.mode,
      unadjusted_movement: lock.unadjusted,
      performance_now: resolution,
      bin_edges_us: BIN_EDGES_US,
      pause_us: PAUSE_US,
      events: {
        pointerrawupdate: streams.pointerrawupdate.summary(),
        pointermove: streams.pointermove.summary(),
      },
    };
    streams = null;
    el("summary").textContent = JSON.stringify(summary, null, 1);
    el("save").disabled = false;
    el("status").textContent = "Stopped.";
  });

  el("save").addEventListener("click", () => {
    const a = document.createElement("a");
    a.href = URL.createObjectURL(new Blob([JSON.stringify(summary, null, 1) + "\n"], { type: "application/json" }));
    a.download = "kineforge-browser-clock.json";
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 10000);
  });

  setInterval(() => {
    if (streams === null) return;
    const n = (k) => streams[k].stamps.n;
    el("status").textContent =
      `${lock.mode} lock: ${n("pointerrawupdate")} pointerrawupdate, ${n("pointermove")} pointermove events`;
  }, 500);
}

// main() in a document of just what it uses: whose result a lock reports.
async function lockCheck(eq) {
  const elements = {};
  const target = { addEventListener() {} };
  let change = null;
  const page = {
    documentElement: target, pointerLockElement: null,
    addEventListener(_, f) { change = f; },
    getElementById: (id) => (elements[id] ??= { addEventListener(_, f) { this.click = f; } }),
  };
  Object.assign(globalThis, { document: page, self: globalThis, devicePixelRatio: 1, setInterval() {} });
  const hold = (e) => { page.pointerLockElement = e; change(); };
  let refuse = false;
  target.requestPointerLock = (options) =>
    options?.unadjustedMovement && refuse
      ? Promise.reject(new DOMException("", "NotSupportedError"))
      : new Promise((resolve) => setTimeout(() => { hold(target); resolve(); }));
  main();
  const click = (id) => elements[id].click();
  const summary = () => {
    hold(null);
    const s = JSON.parse(elements.summary.textContent);
    return [s.lock_mode, s.unadjusted_movement];
  };
  await click("unadjusted");
  eq(summary(), ["unadjusted", "resolved"], "unadjusted lock");
  await click("adjusted");
  eq(summary(), ["adjusted", "not_requested"], "adjusted after a resolved lock");
  refuse = true;
  await click("unadjusted");
  await click("adjusted");
  eq(summary(), ["adjusted", "rejected:NotSupportedError"], "adjusted after a refusal");
  await click("adjusted");
  eq(summary(), ["adjusted", "not_requested"], "adjusted after that lock");
  await click("unadjusted");
  refuse = false;
  // The second click comes before the first is answered.
  await Promise.all([click("unadjusted"), click("adjusted")]);
  eq(summary(), ["unadjusted", "resolved"], "two clicks");
  await click("adjusted");
  eq(summary(), ["adjusted", "not_requested"], "after two clicks");
}

async function selfCheck() {
  const eq = (got, want, what) => {
    const [g, w] = [JSON.stringify(got), JSON.stringify(want)];
    if (g !== w) throw new Error(`${what}: ${g}, expected ${w}`);
  };
  const s = new Steps();
  // Steps of 1000, 0, -500, 2500 and 200000 µs (a pause).
  for (const t of [10, 11, 11, 10.5, 13, 213]) s.add(t);
  const r = s.summary();
  eq([r.n, r.min_nonzero_dt_us, r.zero_dt_pairs, r.non_monotonic_pairs, r.pauses], [6, 1000, 1, 1, 1], "counts");
  // 1000, 0, 2500: mean 1166.67, sample variance 1583333.33.
  eq([r.dt_mean_us.toFixed(2), r.dt_sd_us.toFixed(2)], ["1166.67", "1258.31"], "mean and SD");
  const bin = (us) => BIN_EDGES_US.indexOf(us);
  eq([r.dt_histogram[bin(1000)], r.dt_histogram[bin(2500)], r.dt_histogram[bin(100000)]], [1, 1, 1], "bins");
  eq(r.dt_histogram.reduce((a, b) => a + b), 3, "bin total");
  // The stamp loses 2 µs per ms against the handler clock (-2000 ppm), ±0.1 ms
  // in an order that does not correlate with time.
  const st = new Stream();
  for (let i = 0; i < 1000; i += 1) st.add(i, i - 5 - 0.002 * i + (i % 4 === 0 || i % 4 === 3 ? 0.1 : -0.1), [i]);
  const l = st.summary().stamp_minus_handler;
  eq([l.drift_ppm.toFixed(0), l.residual_sd_us.toFixed(0), l.mean_us.toFixed(0)], ["-2000", "100", "-5999"], "regression");
  let n = 0;
  eq(clockResolution(() => Math.floor(n++ / 3) * 0.1).min_step_us, 100, "resolution");
  eq(clockResolution(() => 1), { min_step_us: null, steps: 0 }, "standing clock");
  eq(browser("Mozilla/5.0 (X11; Linux x86_64; rv:159.0) Gecko/20100101 Firefox/159.0"),
    { engine: "gecko", version: "159.0", os: "linux" }, "firefox");
  eq(browser("Mozilla/5.0 (Windows NT 10.0) AppleWebKit/537.36 Chrome/156.0.0.0 Safari/537.36"),
    { engine: "chromium", version: "156.0.0.0", os: "windows" }, "chrome");
  await lockCheck(eq);
  console.log("probe.js self-check passed");
}

if (typeof document === "undefined") selfCheck();
else main();
