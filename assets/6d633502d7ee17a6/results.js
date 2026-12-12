const byId = (id) => document.getElementById(id);
const noValue = "—";
const degrees = (radians) => radians == null ? noValue : `${(radians * 180 / Math.PI).toFixed(3)}°`;
const percentFormat = new Intl.NumberFormat(undefined, { style: "percent", maximumFractionDigits: 1 });
const percent = (value) => Number.isFinite(value) ? percentFormat.format(value) : noValue;
const numberFormat = new Intl.NumberFormat();
const number = (value) => Number.isFinite(value) ? numberFormat.format(value) : noValue;
const fixed = (value, digits, unit = "") => Number.isFinite(value) ? `${value.toFixed(digits)}${unit}` : noValue;
const ms = (ns, digits = 1) => Number.isFinite(ns) ? fixed(ns / 1e6, digits, " ms") : noValue;
const mrad = (rad, digits = 3) => Number.isFinite(rad) ? fixed(rad * 1000, digits, " mrad") : noValue;

const scenarios = {
  "flick.static": "Static Flick",
  "flick.dynamic": "Dynamic Flick",
  "flick.centre_out": "Centre-out",
  "flick.switching": "Switching",
  "flick.reflex": "Reflex",
  "flick.precision": "Precision",
  "tracking.smooth": "Smooth Tracking",
  "tracking.reactive": "Reactive Tracking",
};
const sources = {
  synthetic: "Scripted input",
  device_report: "Device report input",
  os_raw_counts: "OS raw count input",
  os_unaccelerated: "Unaccelerated OS input",
  os_absolute_pointer: "Absolute OS pointer input",
  os_pointer: "OS pointer input",
  browser_locked_unadjusted: "Unadjusted Pointer Lock",
  browser_locked: "Adjusted Pointer Lock",
  browser_unlocked: "Browser pointer input",
  replayed: "Replayed input",
};
const outcomes = {
  complete: "Trial complete",
  aborted: "Trial aborted",
  restarted: "Trial restarted",
  ended: "Trial ended",
};
const terminal = {
  completed: "Session saved",
  storage_error: "Storage interrupted",
  context_lost: "Graphics interrupted",
  focus_lost: "Focus lost",
  visibility_hidden: "Window hidden",
  capture_error: "Capture interrupted",
  input_level_changed: "Input source changed",
  recovered: "Recovered session",
  user: "Trial ended",
};
const sectorLabels = {
  right: "E", up_right: "NE", up: "N", up_left: "NW",
  left: "W", down_left: "SW", down: "S", down_right: "SE",
};

function showStats(element, stats, grouped = false) {
  element.replaceChildren(...stats.flatMap(([label, value]) => {
    const term = document.createElement("dt");
    const definition = document.createElement("dd");
    term.textContent = label;
    definition.textContent = value;
    if (!grouped) return [term, definition];
    const group = document.createElement("div");
    group.append(term, definition);
    return [group];
  }));
}

function element(parent, name, attributes, copy) {
  const node = document.createElementNS("http://www.w3.org/2000/svg", name);
  for (const [key, value] of Object.entries(attributes)) node.setAttribute(key, value);
  if (copy !== undefined) node.textContent = copy;
  parent.append(node);
  return node;
}

function chart(host, width, height, title, description) {
  host.replaceChildren();
  const titleId = `${host.id}-title`;
  const descId = `${host.id}-description`;
  const root = element(host, "svg", {
    class: "result-chart", viewBox: `0 0 ${width} ${height}`, role: "img",
    "aria-labelledby": `${titleId} ${descId}`,
  });
  element(root, "title", { id: titleId }, title);
  element(root, "desc", { id: descId }, description);
  return root;
}

function emptyChart(host, message) {
  const copy = document.createElement("p");
  copy.className = "chart-empty";
  copy.textContent = message;
  host.replaceChildren(copy);
}

function line(parent, x1, y1, x2, y2, kind = "chart-grid") {
  element(parent, "line", { x1, y1, x2, y2, class: kind });
}

function label(parent, x, y, copy, anchor = "middle") {
  element(parent, "text", { x, y, "text-anchor": anchor, class: "chart-label" }, copy);
}

function scaleLimit(value) {
  if (value <= 0) return 1;
  const step = 10 ** Math.floor(Math.log10(value));
  return Math.ceil(value / step) * step;
}

function tick(value) {
  return Number(value.toPrecision(3)).toString();
}

function polar(parent, sectors, center, axis, name, domain) {
  const y = 110;
  const zero = 50;
  const span = 30;
  const radius = (error) => zero + span * error * 1000 / domain;
  const mean = `mean_${axis}_rad`;
  const ci = `${axis}_ci95_rad`;
  label(parent, center, 15, name);
  for (const r of [20, 35, zero, 65, 80]) {
    element(parent, "circle", { cx: center, cy: y, r, class: r === zero ? "chart-zero" : "chart-grid" });
  }
  sectors.forEach((sector, index) => {
    const angle = -index * Math.PI / 4;
    const cos = Math.cos(angle);
    const sin = Math.sin(angle);
    const point = (r) => [center + r * cos, y + r * sin];
    line(parent, center, y, ...point(80));
    const [tx, ty] = point(93);
    label(parent, tx, ty + 3, sectorLabels[sector.direction] ?? sector.direction);
    if (!Number.isFinite(sector[mean])) return;
    const interval = sector[ci];
    if (interval?.every(Number.isFinite)) {
      const endpoints = interval.map((value) => point(radius(value)));
      line(parent, ...endpoints.flat(), "chart-ci");
      for (const [x, yy] of endpoints) {
        line(parent, x - 3 * sin, yy + 3 * cos, x + 3 * sin, yy - 3 * cos, "chart-ci");
      }
    }
    const [cx, cy] = point(radius(sector[mean]));
    const marker = element(parent, "circle", { cx, cy, r: 3, class: interval ? "chart-marker" : "chart-secondary" });
    element(marker, "title", {}, `${sector.direction.replaceAll("_", " ")} · ${mrad(sector[mean])} · ${sector.samples} shots`);
  });
}

function biasChart(sectors) {
  const host = byId("bias-chart");
  const values = sectors.flatMap((sector) => [sector.mean_along_rad, sector.mean_across_rad,
    ...(sector.along_ci95_rad ?? []), ...(sector.across_ci95_rad ?? [])]).filter(Number.isFinite);
  if (!values.length) return emptyChart(host, "No measurable directional endpoints.");
  const domain = scaleLimit(Math.max(...values.map((value) => Math.abs(value * 1000))));
  const root = chart(host, 440, 226, "Directional bias by sector",
    "Signed along and across error. The dashed ring marks zero. Inside is negative and outside is positive. " +
    "Markers show means and capped lines show 95% confidence intervals. The directional table gives each value.");
  polar(root, sectors, 110, "along", "Along path", domain);
  polar(root, sectors, 330, "across", "Across path", domain);
  label(root, 220, 220, `Signed error (mrad) · inner −${tick(domain)} · outer +${tick(domain)}`);
  const legend = document.createElement("p");
  legend.className = "chart-caption";
  legend.textContent = "Dashed ring · zero. Capped line · 95% confidence interval. Open marker · one shot.";
  host.append(legend);
}

function plotAxes(root, box, limit, xAxis, yAxis) {
  const { x, y, w, h } = box;
  for (const k of [-1, -0.5, 0, 0.5, 1]) {
    const px = x + w * (1 + k) / 2;
    const py = y + h * (1 - k) / 2;
    const kind = k === 0 ? "chart-zero" : "chart-grid";
    line(root, px, y, px, y + h, kind);
    line(root, x, py, x + w, py, kind);
    label(root, px, y + h + 13, tick(k * limit));
    label(root, x - 5, py + 4, tick(k * limit), "end");
  }
  label(root, x + w / 2, y + h + 32, xAxis);
  element(root, "text", { x: 13, y: y + h / 2, transform: `rotate(-90 13 ${y + h / 2})`,
    class: "chart-label", "text-anchor": "middle" }, yAxis);
}

function endpointChart(shots, count) {
  const host = byId("endpoint-chart");
  const points = shots.filter((shot) => Number.isFinite(shot.yaw_error_rad) && Number.isFinite(shot.pitch_error_rad));
  if (!points.length) return emptyChart(host, "No shots with a measurable target endpoint.");
  const domain = scaleLimit(Math.max(...points.flatMap((shot) => [Math.abs(shot.yaw_error_rad * 1000), Math.abs(shot.pitch_error_rad * 1000)])));
  const description = `${points.length} measured shot endpoints from ${shots.length} displayed shots out of ${count}. ` +
    "Zero marks the target centre. Filled points are hits and outlined points are misses. The shot table gives each endpoint.";
  const root = chart(host, 360, 226, "Shot endpoint error", description);
  const box = { x: 56, y: 12, w: 285, h: 162 };
  plotAxes(root, box, domain, "Yaw error (mrad)", "Pitch error (mrad)");
  for (const shot of points) {
    const cx = box.x + box.w * (1 + shot.yaw_error_rad * 1000 / domain) / 2;
    const cy = box.y + box.h * (1 - shot.pitch_error_rad * 1000 / domain) / 2;
    const point = element(root, "circle", { cx, cy, r: 2.8, class: shot.hit ? "chart-marker" : "chart-secondary" });
    element(point, "title", {}, `${shot.hit ? "Hit" : "Miss"} · ${mrad(shot.yaw_error_rad)} yaw · ${mrad(shot.pitch_error_rad)} pitch`);
  }
  label(root, box.x + box.w / 2, 222, `${points.length} endpoints · ${shots.length} of ${count} shots shown`);
}

function fittsChart(fitts, shots) {
  const host = byId("fitts-chart");
  const durations = shots.filter((shot) => Number.isFinite(shot.target_amplitude_rad)
    && Number.isFinite(shot.endpoint_along_rad) && shot.trajectory?.movement_time_ns > 0)
    .map((shot) => shot.trajectory.movement_time_ns / 1e6);
  const reading = document.createElement("p");
  reading.className = "fitts-reading";
  reading.textContent = fixed(fitts.bits_per_second, 2, " bits/s");
  const details = document.createElement("dl");
  details.className = "fitts-readouts";
  showStats(details, [
    ["Effective index", fixed(fitts.effective_index_bits, 2, " bits")],
    ["Mean movement", ms(fitts.mean_movement_time_ns, 3)],
    ["Effective amplitude", mrad(fitts.effective_amplitude_rad)],
    ["Effective width", mrad(fitts.effective_width_rad)],
  ], true);
  const plotHost = document.createElement("div");
  plotHost.id = `${host.id}-movement`;
  host.replaceChildren(reading, details, plotHost);
  if (!durations.length) return emptyChart(plotHost, "No eligible replayed movement times.");
  const mean = fitts.mean_movement_time_ns / 1e6;
  const upper = scaleLimit(Math.max(mean, ...durations));
  const root = chart(plotHost, 330, 143, "Movement time for shots used in the Fitts estimate",
    `${durations.length} plotted movement times of ${fitts.samples} eligible shots. The dashed line marks the full-session mean. ` +
    "The throughput estimate combines effective index and mean movement time. Shot data is available in the table.");
  const y = (duration) => 105 - 91 * duration / upper;
  for (let step = 0; step <= 3; step++) {
    const level = upper * step / 3;
    line(root, 34, y(level), 312, y(level));
    label(root, 29, y(level) + 3, tick(level), "end");
  }
  line(root, 34, y(mean), 312, y(mean), "chart-zero");
  element(root, "path", { class: "chart-accent", d: durations.map((duration, index) => {
    const x = 35 + (index + 0.5) * 276 / durations.length;
    return `M${x} ${y(duration)}h0.7`;
  }).join(" "), "stroke-linecap": "round" });
  label(root, 35, 121, "1");
  if (durations.length > 1) label(root, 310, 121, durations.length);
  label(root, 170, 139, `${durations.length} of ${fitts.samples} movement times (ms)`);
}

function lagChart(summary) {
  const host = byId("lag-chart");
  if (!Number.isFinite(summary.lag_ns)) return emptyChart(host, "No lag estimate from the available tracking samples.");
  const root = chart(host, 360, 122, "Signed tracking lag",
    `Tracking lag ${ms(summary.lag_ns, 0)} on the simulation clock. Positive means aim follows the target. ` +
    `The correlation at this lag is ${fixed(summary.lag_correlation, 3)}.`);
  const lag = summary.lag_ns / 1e6;
  const limit = 500;
  const x = (msValue) => 35 + (msValue + limit) * 0.29;
  line(root, x(-limit), 54, x(limit), 54);
  for (const value of [-500, -250, 0, 250, 500]) {
    line(root, x(value), 49, x(value), 59, value === 0 ? "chart-zero" : "chart-grid");
    label(root, x(value), 74, value > 0 ? `+${value}` : value);
  }
  line(root, x(lag), 28, x(lag), 51, "chart-accent");
  element(root, "circle", { cx: x(lag), cy: 54, r: 4, class: "chart-marker" });
  label(root, x(lag), 20, `${lag > 0 ? "+" : ""}${tick(lag)} ms`);
  label(root, 35, 97, "Aim leads", "start");
  label(root, 325, 97, "Aim follows", "end");
  label(root, 180, 118, "Lag on simulation clock (ms)");
}

function directionalTable(sectors) {
  const rows = sectors.map((sector) => {
    const row = document.createElement("tr");
    const direction = document.createElement("th");
    direction.scope = "row";
    direction.textContent = sector.direction.replaceAll("_", " ");
    row.append(direction);
    row.insertCell().textContent = number(sector.samples);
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
  });
  byId("directional-bias").querySelector("tbody").replaceChildren(...rows);
}

function endpointTable(shots, count) {
  byId("endpoint-data").replaceChildren(...shots.map((shot, index) => {
    const row = document.createElement("tr");
    const indexCell = document.createElement("th");
    indexCell.scope = "row";
    indexCell.textContent = number(index + 1);
    row.append(indexCell);
    for (const value of [
      shot.target_direction?.replaceAll("_", " ") ?? noValue, mrad(shot.endpoint_along_rad), mrad(shot.endpoint_across_rad),
      mrad(shot.yaw_error_rad), mrad(shot.pitch_error_rad), ms(shot.trajectory?.movement_time_ns, 3), shot.hit ? "Hit" : "Miss",
    ]) row.insertCell().textContent = value;
    return row;
  }));
  const range = byId("endpoint-range");
  if (range) range.textContent = count > shots.length
    ? `First ${number(shots.length)} of ${number(count)} shots. Summary statistics use the full recording.`
    : `${number(count)} ${count === 1 ? "shot" : "shots"}`;
}

function showFlickAnalysis({ summary, shots = [] }) {
  byId("flick-analysis").hidden = false;
  byId("trajectory-clock").hidden = !summary.shots_with_trajectory;
  const stats = [
    ["Hits / shots", `${summary.hits} / ${summary.shots}`],
    ["Accuracy", percent(summary.accuracy)],
    ["Mean angle to target", degrees(summary.mean_angular_error_rad)],
    ["Mean along-axis error", degrees(summary.mean_endpoint_along_rad)],
    ["Mean across-axis error", degrees(summary.mean_endpoint_across_rad)],
    ["Shot paths measured", `${summary.shots_with_trajectory} / ${summary.shots}`],
    ["Mean spawn to onset", ms(summary.mean_spawn_to_onset_ns)],
    ["Mean onset to shot", ms(summary.mean_movement_time_ns)],
    ["Mean peak overshoot", degrees(summary.mean_peak_overshoot_rad)],
    ["Mean corrective bursts", fixed(summary.mean_corrective_bursts, 1)],
  ];
  const fitts = summary.fitts_throughput;
  const usable = `${fitts.samples} ${fitts.samples === 1 ? "shot" : "shots"}`;
  stats.push(["Fitts throughput", `${fixed(fitts.bits_per_second, 2, " bits/s")} (${usable})`]);
  showStats(byId("flick-metrics"), stats);
  biasChart(summary.directional_bias);
  directionalTable(summary.directional_bias);
  endpointChart(shots, summary.shots);
  endpointTable(shots, summary.shots);
  fittsChart(fitts, shots);
}

function showTrackingAnalysis(summary) {
  byId("tracking-analysis").hidden = false;
  showStats(byId("tracking-metrics"), [
    ["Tracking samples", number(summary.samples)],
    ["Samples on target", number(summary.on_target_samples)],
    ["RMS aim error", degrees(summary.rms_error_rad)],
    ["Time on target", percent(summary.time_on_target)],
    ["Tracking lag", ms(summary.lag_ns, 0)],
    ["Lag correlation", fixed(summary.lag_correlation, 3)],
    ["Lag sample interval", ms(summary.lag_sample_interval_ns)],
  ]);
  lagChart(summary);
}

export function clearResults() {
  byId("results-heading").textContent = "Results";
  byId("result-summary").textContent = "Select a saved recording or import a session to view results.";
  byId("result-score").textContent = noValue;
  byId("result-provenance").textContent = "";
  const id = byId("result-session-id");
  if (id) id.textContent = "";
  byId("result-stats").replaceChildren();
  byId("flick-analysis").hidden = true;
  byId("tracking-analysis").hidden = true;
  byId("directional-bias").querySelector("tbody").replaceChildren();
  for (const id of ["bias-chart", "endpoint-chart", "fitts-chart", "lag-chart", "endpoint-data"]) {
    byId(id).replaceChildren();
  }
}

export function renderResults(inspection) {
  clearResults();
  const { scenario, source, practice, replay, end, static_flick: flick, tracking } = inspection;
  const heading = Object.hasOwn(scenarios, scenario) ? scenarios[scenario] : null;
  const attempt = practice ?? (replay?.identical ? replay.attempts?.at(-1) : null);
  const outcome = attempt?.outcome ?? (practice?.score != null ? "complete" : null);
  const state = outcome ? outcomes[outcome] : null;
  const reason = end?.end_reason;
  const endState = reason === "completed" ? null
    : Object.hasOwn(terminal, reason) ? terminal[reason] : reason?.replaceAll("_", " ");
  const practiceSource = source?.input_level === "synthetic" ? "Scripted trial" : "Mouse practice";
  const input = practice ? `${practiceSource} · unrecorded` : sources[source?.input_level] ?? "Input provenance unavailable";
  const replayState = practice ? null : replay?.identical ? "Replay verified" : replay ? "Replay differs" : "Replay unavailable";
  if (heading) byId("results-heading").textContent = `${heading} results`;
  byId("result-summary").textContent = [input, replayState, state, endState === state ? null : endState].filter(Boolean).join(" · ");
  byId("result-score").textContent = number(attempt?.score);
  const id = byId("result-session-id");
  if (id) id.textContent = inspection.id ?? "";
  const provenance = [input];
  if (!id && inspection.id) provenance.push(`Session ${inspection.id}`);
  if (source?.evidence_class && source.evidence_class !== "simulated_truth") provenance.push(source.evidence_class.replaceAll("_", " "));
  byId("result-provenance").textContent = provenance.join(" · ");

  const flickStats = flick?.summary;
  const trackingStats = tracking?.summary;
  const tracks = scenario?.startsWith("tracking.") || Boolean(trackingStats);
  const hits = attempt?.hits ?? flickStats?.hits;
  const shots = attempt?.shots ?? flickStats?.shots;
  const accuracy = attempt?.accuracy ?? (shots > 0 ? hits / shots : null);
  const seconds = Number.isFinite(attempt?.duration_ns) ? fixed(attempt.duration_ns / 1e9, 3, " s") : noValue;
  showStats(byId("result-stats"), tracks ? [
    ["Time on target", percent(trackingStats?.time_on_target ?? attempt?.time_on_target)],
    ["Elapsed", seconds],
    ["RMS error", mrad(trackingStats?.rms_error_rad)],
    ["Tracking lag", ms(trackingStats?.lag_ns, 0)],
  ] : [
    ["Accuracy", percent(accuracy)],
    ["Hits / shots", Number.isFinite(shots) ? `${number(hits)} / ${number(shots)}` : noValue],
    ["Elapsed", seconds],
    ["Mean error", mrad(flickStats?.mean_angular_error_rad ?? attempt?.mean_ang_err_rad)],
  ], true);
  if (flickStats) showFlickAnalysis(flick);
  if (trackingStats) showTrackingAnalysis(trackingStats);
}
