const directoryName = "kineforge-recordings";
const indexPrefix = "kineforge-recording:";
const uuid = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/;

function checkId(id) {
  if (!uuid.test(id)) throw new TypeError("Invalid recording ID");
}

function putIndex(id, exported) {
  try {
    localStorage.setItem(indexPrefix + id, exported ? "exported" : "saved");
  } catch {
    // The log stays usable even if the separate eviction index is unavailable.
  }
}

class WorkerConnection {
  #worker = new Worker(new URL("./storage-worker.js", import.meta.url));
  #inFlight = new Map();
  #nextRequest = 0;
  #failure;

  constructor() {
    this.#worker.onmessage = ({ data: { request, result, error } }) => {
      const callbacks = this.#inFlight.get(request);
      if (!callbacks) return;
      this.#inFlight.delete(request);
      if (error) {
        callbacks.reject(Object.assign(new Error(error.message), error));
      } else {
        callbacks.resolve(result);
      }
    };
    this.#worker.onerror = (event) => this.stop(new Error(event.message || "Recording worker failed"));
    this.#worker.onmessageerror = () => this.stop(new Error("Recording worker response was unreadable"));
  }

  send(operation, id, bytes) {
    if (this.#failure) return Promise.reject(this.#failure);
    const request = this.#nextRequest++;
    const data = { request, operation, id };
    const transfers = [];
    if (bytes) {
      data.bytes = bytes.byteOffset === 0 && bytes.byteLength === bytes.buffer.byteLength
        && bytes.buffer instanceof ArrayBuffer ? bytes.buffer : bytes.slice().buffer;
      transfers.push(data.bytes);
    }
    return new Promise((resolve, reject) => {
      this.#worker.postMessage(data, transfers);
      this.#inFlight.set(request, { resolve, reject });
    });
  }

  stop(error = new Error("Recording worker closed")) {
    this.#failure = error;
    this.#worker.terminate();
    for (const { reject } of this.#inFlight.values()) reject(error);
    this.#inFlight.clear();
  }
}

function holdLock(id, mode = "exclusive") {
  return new Promise((resolve, reject) => {
    navigator.locks.request(indexPrefix + id, { ifAvailable: true, mode }, (lock) => {
      if (!lock) {
        reject(new DOMException("This recording is still open in another session.", "InvalidStateError"));
        return;
      }
      return new Promise((release) => resolve(release));
    }).catch(reject);
  });
}

class Recording {
  #id;
  #connection;
  #release;
  committed;

  constructor(id, connection, release, initialLength) {
    this.#id = id;
    this.#connection = connection;
    this.#release = release;
    this.committed = initialLength;
  }

  async append(bytes) {
    this.committed = await this.#connection.send("append", this.#id, bytes);
    return this.committed;
  }

  async close(bytes) {
    try {
      this.committed = await this.#connection.send("close", this.#id, bytes);
      return this.committed;
    } finally {
      this.#connection.stop();
      this.#release();
    }
  }

  async discard() {
    try {
      await this.#connection.send("discard", this.#id);
      try {
        localStorage.removeItem(indexPrefix + this.#id);
      } catch {
        // Nothing to remove when the storage index is disabled.
      }
    } finally {
      this.#connection.stop();
      this.#release();
    }
  }
}

export async function probeRecording() {
  if (!navigator.locks || !navigator.storage?.getDirectory || typeof Worker !== "function") return false;
  let connection;
  try {
    connection = new WorkerConnection();
    await connection.send("probe");
    return true;
  } catch {
    return false;
  } finally {
    connection?.stop();
  }
}

export async function openRecording(id, initial) {
  checkId(id);
  const release = await holdLock(id);
  let connection;
  try {
    connection = new WorkerConnection();
    const committed = await connection.send("open", id, initial);
    putIndex(id, false);
    return new Recording(id, connection, release, committed);
  } catch (error) {
    connection?.stop();
    release();
    throw error;
  }
}

async function recordings() {
  const origin = await navigator.storage.getDirectory();
  return origin.getDirectoryHandle(directoryName);
}

export async function readRecording(id) {
  checkId(id);
  const directory = await (await recordings()).getDirectoryHandle(id);
  return (await directory.getFileHandle("raw.kflog")).getFile();
}

export async function listRecordings() {
  try {
    const directory = await recordings();
    const ids = [];
    for await (const [id, handle] of directory.entries()) {
      if (handle.kind === "directory" && uuid.test(id)) {
        try {
          await handle.getFileHandle("raw.kflog");
          ids.push(id);
        } catch (error) {
          if (error.name !== "NotFoundError") throw error;
        }
      }
    }
    return ids.sort();
  } catch (error) {
    if (error.name === "NotFoundError") return [];
    throw error;
  }
}

export async function missingRecordings() {
  const ids = new Set(await listRecordings());
  try {
    return Object.keys(localStorage)
      .filter((key) => key.startsWith(indexPrefix) && localStorage.getItem(key) === "saved")
      .map((key) => key.slice(indexPrefix.length))
      .filter((id) => uuid.test(id) && !ids.has(id)).sort();
  } catch {
    return [];
  }
}

export async function requestPersistence() {
  try {
    return await navigator.storage.persist();
  } catch {
    return false;
  }
}

export async function exportRecording(id, produce, { savePicker = true } = {}) {
  checkId(id);
  const name = `${id}.kfz`;
  let destination;
  if (savePicker && typeof window.showSaveFilePicker === "function") {
    try {
      // The chooser must open before the asynchronous OPFS read and packing.
      destination = await window.showSaveFilePicker({
        suggestedName: name,
        types: [{ description: "KineForge session", accept: { "application/zip": [".kfz"] } }],
      });
    } catch (error) {
      if (error.name !== "SecurityError" && error.name !== "NotAllowedError") throw error;
    }
  }
  // Keep the file stable through the producer's asynchronous read. In
  // Chromium a sync writer alone does not exclude other readers.
  const release = navigator.locks ? await holdLock(id, "shared") : () => {};
  let result;
  try {
    result = await produce(await readRecording(id));
  } finally {
    release();
  }
  if (destination) {
    const stream = await destination.createWritable();
    try {
      await stream.write(result);
      await stream.close();
    } catch (error) {
      await stream.abort().catch(() => {});
      throw error;
    }
  } else {
    const blob = result instanceof Blob ? result : new Blob([result], { type: "application/zip" });
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = name;
    document.body.append(link);
    link.click();
    link.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }
  putIndex(id, true);
}
