// Owns one OPFS log. The main thread encodes and supplies whole KFLOG groups.
const directoryName = "kineforge-recordings";
const reserveName = "raw.kflog.reserve";
const reserveSize = 64 * 1024;
let root, directory, file, sessionId;
let committed = 0;

async function recordings() {
  const origin = await navigator.storage.getDirectory();
  return origin.getDirectoryHandle(directoryName, { create: true });
}

async function probe() {
  const dir = await recordings();
  const name = `.probe-${crypto.randomUUID()}`;
  const handle = await dir.getFileHandle(name, { create: true });
  try {
    const access = await handle.createSyncAccessHandle();
    try {
      access.write(new Uint8Array([0]));
      access.flush();
    } finally {
      access.close();
    }
  } finally {
    await dir.removeEntry(name);
  }
}

function append(buffer) {
  const bytes = new Uint8Array(buffer);
  try {
    const written = file.write(bytes, { at: committed });
    if (written !== bytes.byteLength) {
      throw new DOMException("OPFS accepted only part of the group", "QuotaExceededError");
    }
    file.flush();
    committed += written;
    return committed;
  } catch (error) {
    file.truncate(committed);
    file.flush();
    throw error;
  }
}

function closeFile() {
  file?.close();
  file = undefined;
}

async function open(id, initial) {
  root = await recordings();
  try {
    await root.getDirectoryHandle(id);
    throw new DOMException("This recording already exists", "InvalidModificationError");
  } catch (error) {
    if (error.name !== "NotFoundError") throw error;
  }
  sessionId = id;
  directory = await root.getDirectoryHandle(id, { create: true });
  try {
    const reserve = await directory.getFileHandle(reserveName, { create: true });
    const access = await reserve.createSyncAccessHandle();
    try {
      const bytes = crypto.getRandomValues(new Uint8Array(reserveSize));
      if (access.write(bytes) !== bytes.byteLength) {
        throw new DOMException("Could not allocate the OPFS closing reserve", "QuotaExceededError");
      }
      access.flush();
    } finally {
      access.close();
    }
    const handle = await directory.getFileHandle("raw.kflog", { create: true });
    file = await handle.createSyncAccessHandle();
    return append(initial);
  } catch (error) {
    closeFile();
    await root.removeEntry(id, { recursive: true });
    throw error;
  }
}

async function finish(buffer) {
  try {
    await directory.removeEntry(reserveName);
    return append(buffer);
  } finally {
    closeFile();
  }
}

let pending = Promise.resolve();
self.onmessage = ({ data }) => {
  pending = pending.then(async () => {
    const { request, operation, id, bytes } = data;
    try {
      let result;
      switch (operation) {
        case "probe": await probe(); break;
        case "open": result = await open(id, bytes); break;
        case "append": result = append(bytes); break;
        case "close": result = await finish(bytes); break;
        case "discard":
          closeFile();
          await root.removeEntry(sessionId, { recursive: true });
          break;
        default: throw new Error("Unknown recording operation");
      }
      self.postMessage({ request, result });
    } catch (error) {
      self.postMessage({ request, error: { name: error.name, message: error.message, committed } });
    }
  });
};
