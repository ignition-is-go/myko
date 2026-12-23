// Journal worker: redb over an OPFS synchronous access handle.
import init, * as w from "./pkg/spike_web.js";

const ready = init();
const calls = {
  open: (name, flush = true) => w.journal_open(name, flush),
  close: () => w.journal_close(),
  append: (entries, batch) => JSON.parse(w.journal_append(BigInt(entries), BigInt(batch))),
  verify: () => JSON.parse(w.journal_verify()),
  remove: async (name) => {
    const root = await navigator.storage.getDirectory();
    await root.removeEntry(name).catch(() => {});
  },
};
onmessage = async (e) => {
  const { id, fn, args } = e.data;
  try {
    await ready;
    postMessage({ id, ok: true, value: await calls[fn](...args) });
  } catch (err) {
    postMessage({ id, ok: false, value: String(err?.stack ?? err) });
  }
};
