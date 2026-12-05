# Anix Browser WebAssembly Target (`targets/browser-wasm`)

Standalone WebAssembly host adapter built on the `#![no_std]` **`anix-kernel`** Sans-I/O state machine and **`anix-transport`** codecs.

- Kept intentionally outside the root `Cargo.toml` workspace so `wasm-bindgen` / `js-sys` never pollute native OS builds.
- Zero `Waker::noop()`, zero per-turn `IrStream` cloning, automatic unclosed-tail recovery on turn errors, WAL resume via `BrowserSession.from_wal(...)`, streaming delta hook (`set_on_delta`), and transport-agnostic mailbox messaging (`receive_envelope`).

## Build

```sh
rustup target add wasm32-unknown-unknown
cd targets/browser-wasm
cargo build --release --target wasm32-unknown-unknown
wasm-bindgen --target web --no-typescript --out-dir /tmp/anix-browser-demo \
  target/wasm32-unknown-unknown/release/anix_browser.wasm
cp demo/index.html demo/dom.html demo/demo.js /tmp/anix-browser-demo/
```

## Run demo

```sh
python3 targets/browser-wasm/demo/serve.py /tmp/anix-browser-demo /path/to/anix-provider
```
