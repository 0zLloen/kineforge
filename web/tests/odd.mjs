import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL, fileURLToPath } from "node:url";
import { test } from "node:test";
import { connectOdd } from "../odd.js";

// Exercise the actual wasm-bindgen codec in Node. No browser or HID process is
// involved. CI can point this at any site build carrying the codec.
const dist = process.env.KF_WEB_DIST ?? fileURLToPath(new URL("../dist/", import.meta.url));
const { build } = JSON.parse(await readFile(join(dist, "build-info.json"), "utf8"));
const pkg = join(dist, "assets", build, "pkg");
const codec = await import(pathToFileURL(join(pkg, "kf_web.js")).href);
await codec.default({ module_or_path: await readFile(join(pkg, "kf_web_bg.wasm")) });

const EXPECTED_REPORT = {
  usagePage: 0xffff, usage: 0, featureReports: [{ reportId: 0, items: [{ reportSize: 8, reportCount: 64 }] }],
};
const DEFAULT_PROFILE = Uint8Array.from(Buffer.from("504401002003000100010001000100010001000100010001000021b3", "hex"));
const GET_CAPABILITIES = 1;
const GET_PROFILE = 2;
const SET_PROFILE = 3;
const FAST = { timeoutMs: 200, pollMs: 1 };

// Independent response calculation in the mock, evaluated over each input bit
// against the documented ODD CCITT-FALSE polynomial and initial state.
function sign(bytes) {
  let remainder = 0xffff;
  for (const byte of bytes.subarray(0, -2)) {
    for (let bit = 7; bit >= 0; --bit) {
      const xor = ((remainder >>> 15) ^ (byte >>> bit)) & 1;
      remainder = ((remainder * 2) & 0xffff) ^ (xor ? 0x1021 : 0);
    }
  }
  new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength).setUint16(bytes.length - 2, remainder, true);
  return bytes;
}

function nextProfile(edit) {
  const profile = DEFAULT_PROFILE.slice();
  edit(profile, new DataView(profile.buffer));
  return sign(profile);
}

function success(request, payload) {
  const response = request.slice();
  response[3] = 0xa1;
  response.fill(0, 8);
  response.set(payload, 8);
  return sign(response);
}

function capsPayload() {
  const result = new Uint8Array(24);
  result.set([0x44, 0x50, 0x30, 0x31, 1, 1, 0, 0x70]);
  const view = new DataView(result.buffer);
  view.setUint16(8, 50, true);
  view.setUint16(10, 65535, true);
  view.setUint16(12, 16, true);
  view.setUint16(14, 1024, true);
  result.set([16, 128], 16);
  view.setUint16(18, 800, true);
  return result;
}

class MockDevice {
  productName = "Example Controller [OpenDDPIv1]";
  vendorId = 0x1234;
  productId = 0x0001;
  collections = [EXPECTED_REPORT];
  opened = false;
  sent = [];
  read = [];
  profile = DEFAULT_PROFILE.slice();
  pending = [];
  leadingReportId = false;
  stale = false;
  ignoreUpload = false;
  corruptOpcode = null;
  patched = false;
  wrongSlot = false;

  async open() { this.opened = true; }
  async close() { this.opened = false; }

  async sendFeatureReport(reportId, bytes) {
    assert.equal(reportId, 0);
    assert.equal(bytes.length, 64);
    assert.ok(this.opened);
    assert.equal(this.pending.length, 0, "Feature commands were overlapped");
    this.sent.push(bytes.slice());
    if (bytes[5] === 0x81) {
      const expected = new Uint8Array(64);
      expected.set([0, 6, 0, 0x81], 2);
      assert.deepEqual(bytes, expected);
      const reply = bytes.slice();
      reply[0] = 0xa1;
      if (this.patched) reply.set([0x44, 0x50, 0x30, 0x31], 16);
      this.pending.push(reply);
      return;
    }
    assert.deepEqual(bytes.subarray(0, 4), Uint8Array.of(0x44, 0x50, 1, 0));
    assert.ok(bytes[4] >= 5);
    assert.equal(bytes[5], 0xdf);
    assert.equal(bytes[7], 0);
    assert.deepEqual(sign(bytes.slice()), bytes);
    if (this.stale && this.lastReply) this.pending.push(this.lastReply);
    let reply;
    switch (bytes[6]) {
      case GET_CAPABILITIES:
        reply = success(bytes, capsPayload());
        break;
      case GET_PROFILE:
        reply = success(bytes, this.profile);
        break;
      case SET_PROFILE: {
        const replacement = bytes.slice(8, 36);
        if (!this.ignoreUpload) this.profile = replacement;
        reply = success(bytes, replacement);
        break;
      }
      default:
        assert.fail(`Unexpected command ${bytes[6]}`);
    }
    if (this.wrongSlot) {
      const stale = reply.slice();
      stale[7] = 1;
      this.pending.push(sign(stale));
    }
    if (this.corruptOpcode === bytes[6]) reply[30] ^= 0x10;
    this.lastReply = reply;
    this.pending.push(reply);
  }

  async receiveFeatureReport(reportId) {
    assert.equal(reportId, 0);
    const response = this.pending.shift() ?? new Uint8Array(64);
    this.read.push(response.slice());
    // Arrange a nonzero DataView offset with and without a Report ID prefix.
    const length = this.leadingReportId ? 65 : 64;
    const buffer = new Uint8Array(length + 4);
    buffer.set(response, this.leadingReportId ? 3 : 2);
    return new DataView(buffer.buffer, 2, length);
  }
}

function chooserWith(...devices) {
  return {
    async requestDevice(options) {
      assert.deepEqual(options, {
        filters: [{ usagePage: 0xffff, usage: 0 }],
        exclusionFilters: [{ vendorId: 0x258a, productId: 0x2031 }],
      });
      return devices;
    },
  };
}

const connect = (...devices) => connectOdd(chooserWith(...devices), codec, FAST);
const opcodes = device => device.sent.map(packet => packet[6]);

test("exact chooser, cancel, and reject unsafe interfaces before opening", async () => {
  assert.equal(await connect(), null);
  await assert.rejects(() => connectOdd(null, codec), /unavailable/);
  const receiver = Object.assign(new MockDevice(), { vendorId: 0x258a, productId: 0x2031 });
  const keyboard = Object.assign(new MockDevice(), { collections: [{ usagePage: 1, usage: 6 }] });
  const unknown = Object.assign(new MockDevice(), { productName: "Unknown Device" });
  const wrongReport = Object.assign(new MockDevice(), { collections: [{
    ...EXPECTED_REPORT, featureReports: [{ reportId: 0, items: [{ reportSize: 8, reportCount: 32 }] }],
  }] });
  for (const device of [receiver, keyboard, unknown, wrongReport]) {
    await assert.rejects(() => connect(device));
    assert.equal(device.opened, false);
    assert.deepEqual(device.sent, []);
  }
});

test("check the wired Glorious version stamp before ODD capabilities", async () => {
  const dev = Object.assign(new MockDevice(), { vendorId: 0x258a, productId: 0x2018, productName: "Glorious Wired" });
  await assert.rejects(() => connect(dev), /firmware signature/);
  assert.equal(dev.opened, false);
  assert.equal(dev.sent.length, 1);
  assert.equal(dev.sent[0][5], 0x81);
  dev.patched = true;
  const client = await connect(dev);
  assert.equal(client.capabilities.sensorDpi, 800);
  assert.equal(client.capabilities.windowMax, 128);
  assert.equal(dev.sent[2][6], GET_CAPABILITIES);
  await client.close();
});

test("serial Feature operations with padded reports, stale echoes, and verified upload", async () => {
  const dev = Object.assign(new MockDevice(), { leadingReportId: true, stale: true, wrongSlot: true });
  const client = await connect(dev, { collections: [] });
  const replacement = nextProfile((_, data) => data.setUint16(4, 1600, true));
  const read = client.readProfile();
  const upload = client.uploadVolatile(replacement);
  const readAgain = client.readProfile();
  const close = client.close();
  assert.deepEqual(await read, DEFAULT_PROFILE);
  assert.deepEqual(await upload, replacement);
  assert.deepEqual(await readAgain, replacement);
  await close;
  assert.equal(dev.opened, false);
  await assert.rejects(() => client.readProfile(), /closed/);
  assert.deepEqual(opcodes(dev), [1, 2, 2, 3, 2, 2]);
});

test("a corrupt matching response fails validation", async () => {
  const dev = new MockDevice();
  const client = await connect(dev);
  dev.corruptOpcode = GET_PROFILE;
  await assert.rejects(() => client.readProfile(), /Crc/);
  await client.close();
});

test("malformed profiles and enable/bypass changes cannot write", async () => {
  const dev = new MockDevice();
  const client = await connect(dev);
  const invalid = DEFAULT_PROFILE.slice();
  invalid[27] ^= 1;
  await assert.rejects(() => client.uploadVolatile(invalid), /CRC/);
  for (const mode of [1, 0x40]) {
    const enabled = nextProfile(bytes => { bytes[3] |= mode; });
    await assert.rejects(() => client.uploadVolatile(enabled), /preserve/);
  }
  assert.deepEqual(opcodes(dev), [1, 2, 2]);
  assert.throws(() => codec.odd_encode_request(5, 0x04, new Uint8Array()), /Unsupported/);
  await client.close();
});

test("one upload with mismatched readback fails instead of retrying", async () => {
  const dev = Object.assign(new MockDevice(), { ignoreUpload: true });
  const client = await connect(dev);
  const replacement = nextProfile((_, data) => data.setUint16(4, 1600, true));
  await assert.rejects(() => client.uploadVolatile(replacement), /different active profile/);
  assert.deepEqual(opcodes(dev), [1, 2, 3, 2]);
  assert.deepEqual(await client.readProfile(), DEFAULT_PROFILE);
  await client.close();
});

test("ODD sequences wrap from 255 to 5", async () => {
  const dev = new MockDevice();
  const client = await connect(dev);
  for (let i = 0; i < 251; ++i) await client.readProfile();
  const sequences = dev.sent.map(bytes => bytes[4]);
  assert.deepEqual(sequences.slice(-3), [254, 255, 5]);
  await client.close();
});
