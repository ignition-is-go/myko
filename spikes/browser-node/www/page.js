// Page side: iroh endpoint on the page, journal in a dedicated worker.
import init, * as w from "./pkg/spike_web.js";

await init();

// The node key must reach iroh as raw bytes. We keep it in IndexedDB encrypted
// under a non-extractable AES-GCM key, which IndexedDB stores as a CryptoKey.
function idb() {
  return new Promise((ok, fail) => {
    const r = indexedDB.open("node-key", 1);
    r.onupgradeneeded = () => r.result.createObjectStore("k");
    r.onsuccess = () => ok(r.result);
    r.onerror = () => fail(r.error);
  });
}
async function idbGet(key) {
  const db = await idb();
  return new Promise((ok, fail) => {
    const r = db.transaction("k").objectStore("k").get(key);
    r.onsuccess = () => ok(r.result);
    r.onerror = () => fail(r.error);
  });
}
async function idbPut(key, value) {
  const db = await idb();
  return new Promise((ok, fail) => {
    const tx = db.transaction("k", "readwrite");
    tx.objectStore("k").put(value, key);
    tx.oncomplete = () => ok();
    tx.onerror = () => fail(tx.error);
  });
}

window.startNode = async (relay) => {
  const saved = await idbGet("node");
  if (saved) {
    const raw = await crypto.subtle.decrypt({ name: "AES-GCM", iv: saved.iv }, saved.wrap, saved.ct);
    return { id: await w.node_start(relay, new Uint8Array(raw)), restored: true };
  }
  const id = await w.node_start(relay, null);
  const wrap = await crypto.subtle.generateKey({ name: "AES-GCM", length: 256 }, false, ["encrypt", "decrypt"]);
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const ct = await crypto.subtle.encrypt({ name: "AES-GCM", iv }, wrap, w.node_secret());
  await idbPut("node", { wrap, iv, ct });
  return { id, restored: false };
};
window.serve = () => w.node_serve();
window.bench = async (peer, pings, bytes) => JSON.parse(await w.node_bench(peer, pings, BigInt(bytes)));

// Can WebCrypto hold an Ed25519 key that never leaves? It can, but iroh cannot use it.
window.ed25519Probe = async () => {
  try {
    const k = await crypto.subtle.generateKey({ name: "Ed25519" }, false, ["sign", "verify"]);
    let exported = "refused";
    try { await crypto.subtle.exportKey("pkcs8", k.privateKey); exported = "allowed"; } catch {}
    return { supported: true, private_export: exported };
  } catch (e) {
    return { supported: false, error: String(e) };
  }
};

const worker = new Worker("./worker.js", { type: "module" });
let seq = 0;
const waiting = new Map();
worker.onmessage = (e) => {
  const { id, ok, value } = e.data;
  const p = waiting.get(id);
  waiting.delete(id);
  ok ? p.ok(value) : p.fail(new Error(value));
};
window.journal = (fn, ...args) =>
  new Promise((ok, fail) => {
    const id = ++seq;
    waiting.set(id, { ok, fail });
    worker.postMessage({ id, fn, args });
  });
window.storageInfo = async () => ({
  estimate: await navigator.storage.estimate(),
  persisted_before: await navigator.storage.persisted(),
  persist_result: await navigator.storage.persist(),
  persisted_after: await navigator.storage.persisted(),
});
window.ready = true;
