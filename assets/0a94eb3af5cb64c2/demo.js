import { paintRoom } from "./room.js";

const fps = 30;
const duration = 12;
const lastFrame = duration * fps;
const $ = id => document.getElementById("demo-" + id);

// Render the scripted trial from a fixed viewpoint. Angular coordinates are
// in radians. A tighter field of view makes the small preview legible.
function draw(ctx, width, height, frames, index, tracking) {
  const scale = Math.min(width, height) / (tracking ? 0.36 : 0.76);
  const position = ([yaw, pitch]) => [width / 2 + yaw * scale, height / 2 - pitch * scale];
  const frame = frames[index];
  const [x, y] = position(frame.aim);
  ctx.clearRect(0, 0, width, height);
  function circle(x, y, radius, fill) {
    ctx.beginPath();
    ctx.arc(x, y, radius, 0, Math.PI * 2);
    ctx.fillStyle = fill;
    ctx.fill();
  }
  for (const target of frame.targets) {
    const [tx, ty] = position(target);
    // Enlarge markers for visibility without changing the simulated hit test.
    const r = Math.max(4, target[2] * scale * (tracking ? 1.1 : 1.65));
    ctx.save();
    ctx.translate(tx, height * 0.86);
    ctx.scale(1, 0.17);
    const shadow = ctx.createRadialGradient(0, 0, 0, 0, 0, 2 * r);
    shadow.addColorStop(0, "#090d18aa");
    shadow.addColorStop(1, "#0e172000");
    circle(0, 0, r * 2, shadow);
    ctx.restore();
    const ball = ctx.createRadialGradient(tx - 0.32 * r, ty - 0.5 * r, 0, tx, ty, r);
    ball.addColorStop(0, "#fcfff2");
    ball.addColorStop(0.24, "#d1ff38");
    ball.addColorStop(0.55, "#d1ff38");
    ball.addColorStop(0.88, "#93b329");
    ball.addColorStop(1, "#d1ff38");
    circle(tx, ty, r + 1, "#15192155");
    circle(tx, ty, r, ball);
  }
  // Keep the last few aim samples visible, including the approach to a hit.
  for (let n = Math.max(1, index - 5); n <= index; n++) {
    ctx.beginPath();
    ctx.moveTo(...position(frames[n - 1].aim));
    ctx.lineTo(...position(frames[n].aim));
    ctx.lineWidth = 2;
    ctx.strokeStyle = `rgba(255,255,255,${(6 + n - index) / 8})`;
    ctx.stroke();
    if (frames[n].hits > frames[n - 1].hits) {
      ctx.beginPath();
      ctx.arc(...position(frames[n].aim), 10 + (index - n) * 3, 0, Math.PI * 2);
      ctx.stroke();
    }
  }
  ctx.beginPath();
  for (const [dx, dy] of [[1,0],[-1,0],[0,1],[0,-1]]) {
    ctx.moveTo(x + 4 * dx, y + 4 * dy);
    ctx.lineTo(x + 12 * dx, y + 12 * dy);
  }
  ctx.strokeStyle = "#10161f";
  ctx.lineWidth = 4;
  ctx.stroke();
  ctx.strokeStyle = "#fff";
  ctx.lineWidth = 1.8;
  ctx.stroke();
  circle(x, y, 1.5, "#10161f");
  circle(x, y, 0.8, "#fff");
}

export function createDemo(WebTrial, reducedMotion) {
  const field = $("field");
  const ctx = field.getContext("2d");
  const toggle = $("toggle");
  const guide = $("guide");
  const restart = $("restart");
  const seek = $("time");
  const frames = [];
  let scenario = null;
  let active = true;
  let visible = false;
  let playing = false;
  let diagram = false;
  let tracking = false;
  let number = 0;
  let trial = null;
  let index = 0;
  let request = 0;
  let origin = null;
  let width = 0, height = 0;

  function stop() {
    cancelAnimationFrame(request);
    request = 0;
    origin = null;
  }

  function schedule() {
    if (!active || !visible || document.hidden || !playing || diagram || !trial) {
      stop();
    } else if (!request) {
      request = requestAnimationFrame(tick);
    }
  }

  function controls() {
    const done = index === lastFrame;
    const label = tracking ? "Computer demo" : "Computer demo · 0.6×";
    $("state").textContent = diagram ? "Motion diagram" : !trial ? "Demo unavailable"
      : done ? "Demo complete" : playing ? label : "Demo paused";
    $("state").classList.toggle("running", playing && !diagram);
    toggle.setAttribute("aria-label", playing ? "Pause demo" : done ? "Replay demo" : "Resume demo");
    toggle.querySelector("path").setAttribute("d", playing ? "M5 4h4v16H5zM15 4h4v16h-4z" : "M6 4v16l14-8z");
    for (const control of [toggle, seek, restart]) control.disabled = diagram || !trial;
    guide.setAttribute("aria-pressed", String(diagram));
    guide.querySelector("span").textContent = diagram ? "Demo" : "Diagram";
    $("diagram").toggleAttribute("hidden", !diagram);
    field.setAttribute("aria-hidden", String(diagram));
    $("stats").hidden = diagram || !trial;
    schedule();
  }

  function render(next) {
    if (!trial) return;
    try {
      // Only advance as far as requested. Cache this demo's bounded set of
      // samples for reverse seeks. Never open a recorder or use pointer input.
      // Slow the flick drills so individual approaches are easier to follow.
      while (frames.length <= next) {
        const ms = frames.length * (tracking ? 1000 / fps : 20);
        frames.push(JSON.parse(trial.demo_frame(ms)));
      }
      index = next;
      if (width && height) draw(ctx, width, height, frames, index, tracking);
      const { hits } = frames[index];
      const stats = tracking ? "Tracking" : hits === 1 ? "1 hit" : hits + " hits";
      if ($("stats").textContent !== stats) $("stats").textContent = stats;
      const seconds = index / fps;
      seek.value = seconds;
      const clock = "0:" + String(Math.floor(seconds)).padStart(2, "0") + " / 0:12";
      if ($("clock").textContent !== clock) $("clock").textContent = clock;
      if (index === lastFrame && playing) {
        playing = false;
        controls();
      }
    } catch (error) {
      console.warn("Scenario demo unavailable", error);
      trial.free();
      trial = null;
      playing = false;
      controls();
    }
  }

  function tick(stamp) {
    request = 0;
    origin ??= stamp - index * 1000 / fps;
    const next = Math.min(lastFrame, Math.floor((stamp - origin) * fps / 1000));
    if (next > index) render(next);
    schedule();
  }

  function resize() {
    width = field.clientWidth;
    height = field.clientHeight;
    if (!width || !height || !active) return;
    const dpr = Math.min(devicePixelRatio, 2);
    field.width = Math.round(width * dpr);
    field.height = Math.round(height * dpr);
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    paintRoom($("room"), number, "#d1ff38");
    render(index);
  }

  function reset(autoplay) {
    stop();
    trial?.free();
    trial = WebTrial.for_scenario(scenario, false);
    frames.length = 0;
    index = 0;
    diagram = false;
    playing = autoplay;
    render(0);
    controls();
  }

  new ResizeObserver(resize).observe(field);
  new IntersectionObserver(entries => {
    visible = entries.at(-1).isIntersecting;
    schedule();
  }).observe(field);
  document.addEventListener("visibilitychange", schedule);
  reducedMotion.addEventListener("change", () => {
    if (reducedMotion.matches) {
      playing = false;
      controls();
    }
  });
  guide.addEventListener("click", () => {
    diagram = !diagram;
    controls();
  });
  toggle.addEventListener("click", () => {
    if (index === lastFrame) return reset(true);
    playing = !playing;
    controls();
  });
  restart.addEventListener("click", () => reset(true));
  seek.addEventListener("input", () => {
    playing = false;
    render(Math.round(seek.valueAsNumber * fps));
    controls();
  });

  return {
    select(id, selectedIndex, explicit) {
      scenario = id;
      number = selectedIndex;
      tracking = id.startsWith("tracking.");
      field.setAttribute("aria-label", document.getElementById("home-scenario").textContent + " computer demonstration");
      if (active) paintRoom($("room"), number, "#d1ff38");
      reset(explicit || !reducedMotion.matches);
    },
    setActive(value) {
      active = value;
      schedule();
    },
  };
}
