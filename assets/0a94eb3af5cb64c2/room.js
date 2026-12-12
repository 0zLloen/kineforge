// Static background for the observer view. Painted only on resize or scenario change.
const tau = 2 * Math.PI;
function drawing(el) {
  const w = el.clientWidth,
    h = el.clientHeight;
  if (!w || !h) return;
  const ratio = Math.min(devicePixelRatio, 1.5);
  el.width = w * ratio;
  el.height = h * ratio;
  const c = el.getContext("2d");
  c.scale(ratio, ratio);
  const line = (pts, ink, size = 1, solid = false) => {
    c.beginPath();
    c.moveTo(...pts[0]);
    pts.slice(1).forEach((p) => c.lineTo(...p));
    if (solid) {
      c.closePath();
      c.fillStyle = ink;
      c.fill();
    } else {
      c.strokeStyle = ink;
      c.lineWidth = size;
      c.stroke();
    }
  };
  const circle = (x, y, r, ink, outline = 0) => {
    c.beginPath();
    c.arc(x, y, r, 0, tau);
    if (outline) {
      c.strokeStyle = ink;
      c.lineWidth = outline;
      c.stroke();
    } else {
      c.fillStyle = ink;
      c.fill();
    }
  };
  return { c, w, h, line, circle };
}
export function paintRoom(el, i, pop) {
  const d = drawing(el);
  if (!d) return;
  const { c, w, h, line, circle } = d;
  const poly = (pts, color) => line(pts, color, 0, true);
  const grad = (x, y, a, b, ...colors) => {
    let g = c.createLinearGradient(x, y, a, b);
    colors.forEach((v, n) => g.addColorStop(n / (colors.length - 1), v));
    return g;
  };
  const box = (x, y, a, b, color) => {
    c.fillStyle = color;
    c.fillRect(x, y, a, b);
  };
  c.save();
  c.scale(w / 1000, h / 330);
  // Skylight and far wall.
  box(0, 0, 1000, 330, grad(560, 0, 650, 160, "#c7d6e2", "#f7fcff", "#788899"));
  let seed = 414;
  const rnd = () => {
    seed = (1664525 * seed + 1013904223) >>> 0;
    return seed / 4294967296;
  };
  for (let x = 390; x < 990; x += 24) {
    let high = 22 + rnd() * 40;
    box(x, high, 24, 70, "#aab8c5");
    box(x, high, 8, 70, "#8e9ba8");
  }
  poly([[0, 40], [840, 40], [840, 249], [0, 249]], grad(0, 40, 0, 249, "#8797ab", "#728295", "#444f60"));
  box(0, 40, 850, 3, "#334153");
  box(0, 43, 850, 1, "#c2cfdb");
  poly([[460, 40], [748, 40], [611, 220], [491, 226]], "#b2c0cd");
  poly([[749, 40], [760, 40], [624, 219], [612, 220]], "#9baab8");
  for (let x = 435; x <= 835; x += 76) {
    for (let y = 44; y < 230; y += 57) {
      box(x, y, 75.4, 56.6, "rgba(3,10,23," + rnd() * 0.085 + ")");
      line([[x, y], [x + 76, y], [x + 76, y + 57]], "#1b2c4155", 0.7);
      line([[x + 75, y + 1], [x + 75, y + 57]], "#eefbff50", 0.6);
      for (let dx of [6, 70]) for (let dy of [6, 51]) circle(x + dx, y + dy, 0.95, "#22314266");
    }
  }
  box(390, 203, 470, 40, grad(0, 203, 0, 240, "#343c49", "#161f28"));
  box(390, 205, 470, 2, "#82909c");
  for (let x = 407; x < 830; x += 66) {
    box(x, 203, 1, 37, "#0e1219");
    box(x + 10, 218, 43, 1.3, "#c2d1d6");
  }
  poly([[0, 0], [512, 0], [579, 88], [579, 240], [0, 285]], grad(330, 26, 550, 200, "#141a22", "#313c49", "#606d7a"));
  poly([[548, 47], [579, 88], [579, 240], [548, 246]], "#2a343f");
  poly([[808, 40], [888, 0], [1000, 0], [1000, 300], [808, 238]], grad(805, 0, 992, 0, "#556174", "#252f3c", "#10151e"));
  poly([[808, 40], [822, 33], [822, 241], [808, 238]], "#283441");
  poly([[830, 31], [926, -16], [926, 257], [830, 243]], grad(800, 60, 940, 180, "#5c6879", "#363f4b", "#252e3c"));
  poly([[926, 0], [940, 0], [940, 264], [926, 257]], "#16202c");
  for (let y = 52; y < 250; y += 51) {
    line([[830, y], [926, y + (y - 152) * 0.23]], "#151d2955");
    for (let dx of [836, 918])
      for (let dy of [5, 40]) circle(dx, (y + dy - 155) * (dx === 836 ? 1 : 1.215) + 155, 1.1, "#15192188");
  }
  c.save();
  c.transform(1, -0.12, 0, 1.2, 843, 157);
  c.font = "700 63px Barlow Semi Condensed, sans-serif";
  c.fillStyle = "#c2cfdaaa";
  c.fillText(String(i + 1).padStart(2, "0"), 0, 0);
  c.restore();
  poly([[830, 184], [926, 194], [926, 198], [830, 187]], pop);
  poly([[830, 188], [926, 199], [926, 201], [830, 190]], "#192229");
  for (let x of [560, 814, 943]) {
    box(x, 0, 3, 242, "#151d24");
    box(x, 64, 2, 112, "#d7e2e8");
  }
  poly([[310, -25], [428, -25], [697, 40], [640, 40]], "#465361");
  poly([[300, -13], [642, 39], [642, 48], [300, 8]], "#26303b");
  poly([[412, 0], [492, 0], [659, 40], [646, 40]], "#3c4652");
  poly([[470, 0], [477, 0], [652, 40], [649, 40]], "#f6ffff");
  poly([[801, 0], [844, 0], [772, 40], [750, 40]], "#4e5c68");
  poly([[801, 0], [750, 40], [750, 48], [801, 13]], "#242d37");
  poly([[0, 235], [809, 235], [1000, 279], [1000, 330], [0, 330]], grad(0, 235, 0, 330, "#959eaa", "#677484", "#293443"));
  // Ground plane and converging floor markings.
  for (let x = 0; x < 1600; x += 87) {
    let end = 693 + (x - 693) * 2.65;
    line([[x, 235], [end, 330]], "#25334399", 1);
  }
  for (let y of [242, 255, 276, 311])
    line([[0, y], [1000, y]], "#202d3f88", 0.8);
  poly([[480, 235], [641, 235], [565, 330], [100, 330]], "#bdc8d533");
  poly([[818, 239], [833, 243], [1000, 321], [1000, 330], [986, 330]], "#121820");
  poly([[820, 239], [824, 241], [997, 330], [985, 330]], pop);
  line([[808, 235], [1000, 279]], "#0c141bcc", 3);
  line([[591, 237], [798, 237]], "#1b2936", 2);
  for (let n = 0; n < 4500; n++) {
    let x = rnd() * 1000,
      y = rnd() * 330;
    box(x, y, rnd() * 2, 0.6, "rgba(0,0,10," + rnd() * 0.16 + ")");
  }
  c.restore();
}
