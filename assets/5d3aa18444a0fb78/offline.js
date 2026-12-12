export async function registerOffline() {
  if (!("serviceWorker" in navigator)) return null;
  // The default service-worker lifecycle leaves updates waiting while the
  // old worker has clients. A load between sessions can activate the update.
  return navigator.serviceWorker.register("./sw.js");
}
