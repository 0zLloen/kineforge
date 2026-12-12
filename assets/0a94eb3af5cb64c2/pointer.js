// Practice-only input buffer. It holds at most one frame of ordered events.
export class PointerPractice {
  #events = new Float64Array(3 * 4096);
  #used = 0;
  #listeners = new AbortController();
  #canvas;

  constructor(canvas, onEnd) {
    this.#canvas = canvas;
    const options = { signal: this.#listeners.signal };
    const push = (x, y, state) => {
      if (document.pointerLockElement !== canvas) return;
      if (this.#used === this.#events.length) {
        onEnd("Input backlog exceeded. Restart pointer practice to continue.");
        return;
      }
      this.#events[this.#used++] = x;
      this.#events[this.#used++] = y;
      this.#events[this.#used++] = state;
    };
    const motion = "onpointerrawupdate" in window ? "pointerrawupdate" : "pointermove";
    document.addEventListener(motion, (event) => {
      if (event.pointerType !== "mouse") return;
      const leaves = event.getCoalescedEvents?.() ?? [];
      for (const leaf of leaves.length ? leaves : [event]) push(leaf.movementX, leaf.movementY, 0);
    }, options);
    document.addEventListener("pointerdown", (event) => {
      if (event.pointerType === "mouse" && event.button === 0) push(0, 0, 1);
    }, options);
    document.addEventListener("pointerup", (event) => {
      if (event.pointerType === "mouse" && event.button === 0) push(0, 0, -1);
    }, options);
    document.addEventListener("pointerlockchange", () => {
      if (document.pointerLockElement !== canvas) onEnd("Pointer lock released.");
    }, options);
  }

  drain() {
    const events = this.#events.subarray(0, this.#used);
    this.#used = 0;
    return events;
  }

  close() {
    this.#listeners.abort();
    this.#events.fill(0);
    this.#used = 0;
    if (document.pointerLockElement === this.#canvas) document.exitPointerLock();
  }
}

export function requestPracticeLock(canvas, unadjusted) {
  if (typeof canvas.requestPointerLock !== "function" || !matchMedia("(any-pointer: fine)").matches) {
    return Promise.reject(new Error("Pointer Lock requires a compatible browser and mouse."));
  }
  return new Promise((resolve, reject) => {
    const listeners = new AbortController();
    const opts = { signal: listeners.signal };
    let optionRead = false;
    let timer;
    const settle = (next, value) => {
      clearTimeout(timer);
      listeners.abort();
      next(value);
    };
    const acquired = () => {
      if (document.pointerLockElement === canvas) settle(resolve, unadjusted && optionRead);
    };
    const failed = (error) => settle(reject, error);
    document.addEventListener("pointerlockchange", acquired, opts);
    document.addEventListener("pointerlockerror", () => failed(new Error("Pointer Lock was refused.")), opts);
    timer = setTimeout(() => failed(new Error("Pointer Lock request timed out.")), 5000);
    try {
      const result = unadjusted ? canvas.requestPointerLock({
        get unadjustedMovement() { optionRead = true; return true; },
      }) : canvas.requestPointerLock();
      result?.then(acquired, failed);
    } catch (error) {
      failed(error);
    }
  });
}
