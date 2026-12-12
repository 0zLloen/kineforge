// Direct, unnumbered ODD vendor Feature reports. Only connect after the
// application requests an explicit user gesture. ODD hid-protocol-v1 §1–§4.

const REPORT_ID = 0;
const REPORT_BYTES = 64;
const PROFILE_BYTES = 28;
const FILTER = { usagePage: 0xffff, usage: 0x0000 };
const GLORIOUS = 0x258a;
const WIRED = 0x2018;
const RECEIVER = 0x2031;
const TARGET = [0x44, 0x50, 0x30, 0x31]; // "DP01"
const GET_CAPABILITIES = 0x01;
const GET_PROFILE = 0x02;
const SET_PROFILE = 0x03;
const PRESERVED_MODES = 0x01 | 0x40; // Enabled and calibration bypass.
const EMPTY = new Uint8Array();
const equal = (left, right) => left.length === right.length && left.every((value, i) => value === right[i]);

function matchesInterface(device) {
  return device.collections.some(collection =>
    collection.usagePage === FILTER.usagePage && collection.usage === FILTER.usage
    && collection.featureReports.some(report => report.reportId === REPORT_ID
      && report.items.reduce((bits, item) => bits + item.reportSize * item.reportCount, 0) === 8 * REPORT_BYTES));
}

function reportBody(view) {
  const bytes = new Uint8Array(view.buffer, view.byteOffset, view.byteLength);
  if (bytes.length === REPORT_BYTES) return bytes;
  if (bytes.length === REPORT_BYTES + 1 && bytes[0] === REPORT_ID) return bytes.subarray(1);
  return null;
}

function capabilities(payload) {
  if (!equal(payload.subarray(0, 4), TARGET) || payload[4] !== 1 || payload[5] !== 1 || payload[6] !== 0) {
    throw new Error("This device did not identify a supported ODD v1 profile slot.");
  }
  const data = new DataView(payload.buffer, payload.byteOffset, payload.byteLength);
  const flags = payload[7];
  const info = {
    protocolVersion: payload[4],
    minDpi: data.getUint16(8, true),
    maxDpi: data.getUint16(10, true),
    minMultiplierQ8_8: data.getUint16(12, true),
    maxMultiplierQ8_8: data.getUint16(14, true),
    windowMax: payload[17],
    travelWindow: (flags & 0x10) !== 0,
    linear2x2: (flags & 0x20) !== 0,
    sensorDpi: (flags & 0x40) !== 0 ? data.getUint16(18, true) || null : null,
  };
  if (info.minDpi < 50 || info.minDpi > info.maxDpi || info.minMultiplierQ8_8 < 16
      || info.minMultiplierQ8_8 > info.maxMultiplierQ8_8 || info.maxMultiplierQ8_8 > 1024
      || info.windowMax > 128) {
    throw new Error("The device returned invalid ODD v1 limits.");
  }
  return Object.freeze(info);
}

function checkProfileLimits(bytes, info) {
  const data = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const baseDpi = data.getUint16(4, true);
  if (baseDpi < info.minDpi || baseDpi > info.maxDpi) {
    throw new Error("The profile's base CPI is outside the device's supported range.");
  }
  for (let offset = 6; offset < 24; offset += 2) {
    const gain = data.getUint16(offset, true);
    if (gain < info.minMultiplierQ8_8 || gain > info.maxMultiplierQ8_8) {
      throw new Error("The profile's gains are outside the device's supported range.");
    }
  }
  if (bytes[24] > info.windowMax || (bytes[24] && !info.travelWindow)
      || ((bytes[3] & 0x10) !== 0 && !info.linear2x2)) {
    throw new Error("The profile uses a travel window or gain model the device does not support.");
  }
}

class OddDevice {
  #device;
  #codec;
  #timeout;
  #pollMs;
  #sequence = 5;
  #tail = Promise.resolve();
  #closing;
  #caps;

  constructor(device, codec, timeoutMs, pollMs) {
    this.#device = device;
    this.#codec = codec;
    this.#timeout = timeoutMs;
    this.#pollMs = pollMs;
  }

  static async open(device, codec, wired, timeoutMs, pollMs) {
    await device.open();
    const client = new OddDevice(device, codec, timeoutMs, pollMs);
    try {
      await client.#identify(wired);
      return client;
    } catch (error) {
      await client.close().catch(() => {});
      throw error;
    }
  }

  get productName() { return this.#device.productName; }
  get capabilities() { return this.#caps; }
  matchesDevice(device) { return this.#device === device; }

  async #identify(wired) {
    if (wired && !this.productName.includes("[OpenDDPIv1]")) {
      // The exact wired-series read-only version query. Do not send ODD
      // commands until the stock-compatible response carries the patch stamp.
      const query = new Uint8Array(REPORT_BYTES);
      query.set([0x00, 0x06, 0x00, 0x81], 2);
      await this.#device.sendFeatureReport(REPORT_ID, query);
      const answer = await this.#poll(bytes => bytes[0] === 0xa1 && bytes[4] === 0 && bytes[5] === 0x81);
      if (!answer || !equal(answer.subarray(16, 20), TARGET)) {
        throw new Error("The wired Glorious mouse did not report the ODD firmware signature.");
      }
    }
    this.#caps = capabilities(await this.#command(GET_CAPABILITIES));
  }

  #serialize(operation) {
    if (this.#closing) return Promise.reject(new Error("The ODD connection is closed."));
    const result = this.#tail.then(operation);
    this.#tail = result.catch(() => {});
    return result;
  }

  async #poll(matches) {
    const deadline = performance.now() + this.#timeout;
    for (;;) {
      const body = reportBody(await this.#device.receiveFeatureReport(REPORT_ID));
      if (body && matches(body)) return body;
      if (performance.now() >= deadline) return null;
      await new Promise(resolve => setTimeout(resolve, this.#pollMs));
    }
  }

  async #command(opcode, payload = EMPTY) {
    const sequence = this.#sequence;
    this.#sequence = sequence === 255 ? 5 : sequence + 1;
    const request = this.#codec.odd_encode_request(sequence, opcode, payload);
    await this.#device.sendFeatureReport(REPORT_ID, request);
    const answer = await this.#poll(body => body[0] === 0x44 && body[1] === 0x50
      && body[4] === sequence && body[5] === 0xdf && body[6] === opcode && body[7] === 0);
    if (!answer) throw new Error("Timed out waiting for a matching ODD device response.");
    return this.#codec.odd_decode_response(request, answer);
  }

  async #fetchProfile() {
    const bytes = (await this.#command(GET_PROFILE)).slice(0, PROFILE_BYTES);
    this.#codec.odd_validate_profile(bytes);
    return bytes;
  }

  readProfile() {
    return this.#serialize(() => this.#fetchProfile());
  }

  async uploadVolatile(profile) {
    if (!(profile instanceof Uint8Array)) throw new TypeError("Choose a binary ODD v1 profile.");
    const replacement = profile.slice();
    this.#codec.odd_validate_profile(replacement);
    checkProfileLimits(replacement, this.#caps);
    return this.#serialize(async () => {
      const before = await this.#fetchProfile();
      if (((before[3] ^ replacement[3]) & PRESERVED_MODES) !== 0) {
        throw new Error("The uploaded profile must preserve the device's enable and calibration-bypass states.");
      }
      try {
        const echoed = (await this.#command(SET_PROFILE, replacement)).slice(0, PROFILE_BYTES);
        this.#codec.odd_validate_profile(echoed);
        const readback = await this.#fetchProfile();
        if (!equal(replacement, echoed) || !equal(replacement, readback)) {
          throw new Error("The device reported a different active profile.");
        }
        return readback;
      } catch (error) {
        throw new Error(`Volatile upload could not be verified. Read the device profile before retrying. ${error.message}`,
          { cause: error });
      }
    });
  }

  close() {
    this.#closing ??= this.#tail.then(() => this.#device.close());
    return this.#closing;
  }
}

// Pass the already-initialized WASM bindings as `codec`. A user gesture must
// call this function directly so the browser can open its device chooser.
export async function connectOdd(hid, codec, { timeoutMs = 2000, pollMs = 15 } = {}) {
  if (!hid || typeof hid.requestDevice !== "function") throw new Error("WebHID is unavailable in this browser.");
  const devices = await hid.requestDevice({
    filters: [FILTER],
    exclusionFilters: [{ vendorId: GLORIOUS, productId: RECEIVER }],
  });
  if (devices.length === 0) return null;
  const compatible = devices.filter(device => matchesInterface(device)
    && !(device.vendorId === GLORIOUS && device.productId === RECEIVER));
  if (compatible.length !== 1) throw new Error("Choose a device with one direct ODD Feature interface.");
  const [device] = compatible;
  const wired = device.vendorId === GLORIOUS && device.productId === WIRED;
  if (!wired && !device.productName.includes("[OpenDDPIv1]")) {
    throw new Error("The device has not identified itself as an ODD v1 device.");
  }
  if (device.opened) throw new Error("The device already has an open connection.");
  return OddDevice.open(device, codec, wired, timeoutMs, pollMs);
}
