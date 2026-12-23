// Drives every test: local relay, native endpoints, headless Chromium.
// Usage: bun run.mjs   (see README for the environment variables)
import { chromium } from "playwright-core";
import { mkdirSync, rmSync, appendFileSync } from "node:fs";
import { join } from "node:path";

const NATIVE = process.env.NATIVE_BIN;
const CHROME = process.env.CHROME_BIN;
const SCRATCH = process.env.SCRATCH;
const ROUNDS = Number(process.env.ROUNDS ?? 3);
const PINGS = 1000;
const BYTES = 32 * 1024 * 1024;
const RELAY_PORT = 3340;
const WEB_PORT = 8088;
const relay = `http://127.0.0.1:${RELAY_PORT}`;
const out = join(SCRATCH, "results.jsonl");
const children = [];

function log(test, value) {
  const row = { test, ...value };
  console.log(JSON.stringify(row));
  appendFileSync(out, JSON.stringify(row) + "\n");
}

async function spawnUntil(args, prefix) {
  const p = Bun.spawn([NATIVE, ...args], { stdout: "pipe", stderr: "inherit" });
  children.push(p);
  const reader = p.stdout.getReader();
  let buf = "";
  while (true) {
    const { value, done } = await reader.read();
    if (done) throw new Error(`${args[0]} exited`);
    buf += new TextDecoder().decode(value);
    const line = buf.split("\n").find((l) => l.startsWith(prefix));
    if (line) return line.slice(prefix.length).trim();
  }
}

async function native(args) {
  const p = Bun.spawn([NATIVE, ...args], { stdout: "pipe", stderr: "inherit" });
  const text = await new Response(p.stdout).text();
  if ((await p.exited) !== 0) throw new Error(`native ${args.join(" ")} failed`);
  return JSON.parse(text.trim().split("\n").pop());
}

const www = join(import.meta.dir, "www");
const server = Bun.serve({
  port: WEB_PORT,
  hostname: "127.0.0.1",
  fetch(req) {
    const path = new URL(req.url).pathname;
    return new Response(Bun.file(join(www, path === "/" ? "index.html" : path)));
  },
});

const profile = join(SCRATCH, "profile");
async function openBrowser() {
  const ctx = await chromium.launchPersistentContext(profile, { executablePath: CHROME, headless: true });
  const page = ctx.pages()[0] ?? (await ctx.newPage());
  page.on("console", (m) => console.error("[page]", m.text()));
  page.on("pageerror", (e) => console.error("[pageerror]", e));
  await page.goto(`http://localhost:${WEB_PORT}/`);
  await page.waitForFunction(() => window.ready === true);
  return { ctx, page };
}

try {
  rmSync(profile, { recursive: true, force: true });
  mkdirSync(SCRATCH, { recursive: true });
  await spawnUntil(["relay", String(RELAY_PORT)], "relay ");
  const nativeId = await spawnUntil(["serve", relay], "id ");

  let { ctx, page } = await openBrowser();
  const node = await page.evaluate((r) => window.startNode(r), relay);
  log("browser_node_started", node);
  log("ed25519_probe", await page.evaluate(() => window.ed25519Probe()));
  await page.evaluate(() => window.serve());

  for (let i = 0; i < ROUNDS; i++) {
    log("browser_to_native", { round: i, ...(await page.evaluate(([p, n, b]) => window.bench(p, n, b), [nativeId, PINGS, BYTES])) });
    log("native_to_browser", { round: i, ...(await native(["bench", relay, node.id, String(PINGS), String(BYTES)])) });
    log("native_to_native", { round: i, ...(await native(["bench", relay, nativeId, String(PINGS), String(BYTES)])) });
  }

  for (let i = 0; i < ROUNDS; i++) {
    for (const [entries, batch] of [[2000, 1], [20000, 100]]) {
      const name = `bench-${i}-${batch}.redb`;
      await page.evaluate((n) => window.journal("remove", n), name);
      await page.evaluate((n) => window.journal("open", n), name);
      const r = await page.evaluate(([e, b]) => window.journal("append", e, b), [entries, batch]);
      const v = await page.evaluate(() => window.journal("verify"));
      await page.evaluate(() => window.journal("close"));
      await page.evaluate((n) => window.journal("remove", n), name);
      log("journal_browser", { round: i, ...r, read_back: v });
      log("journal_native", { round: i, ...(await native(["journal", SCRATCH, String(entries), String(batch)])) });

      // Control: the same run with flush() skipped, to show what the flush costs.
      await page.evaluate((n) => window.journal("open", n, false), name);
      const c = await page.evaluate(([e, b]) => window.journal("append", e, b), [entries, batch]);
      await page.evaluate(() => window.journal("close"));
      await page.evaluate((n) => window.journal("remove", n), name);
      log("journal_browser_no_flush", { round: i, ...c });
    }
  }

  await page.evaluate(() => window.journal("open", "persist.redb"));
  log("persist_write", await page.evaluate(() => window.journal("append", 1000, 1)));
  log("persist_verify_before_close", await page.evaluate(() => window.journal("verify")));
  log("storage_info", await page.evaluate(() => window.storageInfo()));
  // Close the whole browser without closing the journal first.
  await ctx.close();

  // Then write more and kill the browser outright, with no chance to clean up.
  ({ ctx, page } = await openBrowser());
  await page.evaluate(() => window.journal("open", "persist.redb"));
  log("persist_write_before_kill", await page.evaluate(() => window.journal("append", 500, 1)));
  Bun.spawnSync(["pkill", "-KILL", "-f", `user-data-dir=${profile}`]);
  await ctx.close().catch(() => {});

  ({ ctx, page } = await openBrowser());
  const again = await page.evaluate((r) => window.startNode(r), relay);
  log("browser_node_restarted", { ...again, same_id: again.id === node.id });
  await page.evaluate(() => window.journal("open", "persist.redb"));
  log("persist_verify_after_reopen", await page.evaluate(() => window.journal("verify")));
  log("browser_to_native_after_restart", await page.evaluate(([p]) => window.bench(p, 100, 1 << 20), [nativeId]));
  await ctx.close();
} finally {
  for (const c of children) c.kill();
  server.stop(true);
}
