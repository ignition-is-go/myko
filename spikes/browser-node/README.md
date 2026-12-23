# Browser node spike

Answers two questions with running code. Not product code, and not a member of
the myko workspace.

1. Can an iroh endpoint (1.7.0) run in a headless browser and talk to a native
   endpoint through a local relay? How fast, compared with native to native?
2. Can redb (4.6.0) run in a browser on the Origin Private File System, through
   its `StorageBackend` trait, and is the data durable?

## Layout

- `common`: the echo and benchmark protocol, shared by both sides.
- `native`: `relay`, `serve`, `bench` and `journal` subcommands.
- `web`: the wasm crate. Endpoint functions run on the page. Journal functions
  run in a dedicated worker over a `FileSystemSyncAccessHandle`.
- `www`: page and worker scripts. `build.sh` writes the wasm bundle to `www/pkg`.
- `run.mjs`: starts the relay and native endpoints, drives headless Chromium with
  Playwright, and appends one JSON row per result to `$SCRATCH/results.jsonl`.

## Run

Needs the `wasm32-unknown-unknown` target, `wasm-bindgen` 0.2.130 on `PATH`, Bun,
`playwright-core` resolvable from this folder (a `node_modules` link works), and a
Chromium headless shell binary.

```sh
./build.sh
NATIVE_BIN=$CARGO_TARGET_DIR/release/spike-native \
CHROME_BIN=/path/to/chrome-headless-shell \
SCRATCH=/some/scratch/dir ROUNDS=3 bun run.mjs
```

One run does all of this:

- iroh: browser dials native, native dials browser, native dials native. Each
  round sends 1000 pings of 32 bytes, then uploads and downloads 32 MiB, and
  checks every byte. All endpoints use only the local relay.
- Key: the node key is stored in IndexedDB, encrypted under a non-extractable
  AES-GCM key. After a browser restart the node must come back with the same id.
- Journal: 2000 entries of 300 bytes at one per commit, and 20000 at 100 per
  commit, in the browser, natively, and in the browser with `flush()` skipped as
  a control. Every browser run is read back and checked.
- Survival: writes 1000 entries, closes the browser, writes 500 more, kills the
  browser with SIGKILL, restarts it, and checks that 1500 entries read back.
