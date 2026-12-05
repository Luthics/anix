# Anix WebAssembly Binding (`bindings/wasm`)

Standalone WebAssembly binding built on the `#![no_std]` **`core/anix-kernel`**, **`core/anix-transport`**, and **`codecs/anix-llm-codec`**.

- Kept intentionally outside the root `Cargo.toml` workspace so `wasm-bindgen` / `js-sys` never pollute native OS builds.
- Zero `Waker::noop()`, zero per-turn `IrStream` cloning, automatic unclosed-tail recovery on turn errors, WAL resume via `BrowserSession.from_wal(...)` / `WasmKernel.from_wal(...)`, streaming delta hook (`set_on_delta`), and transport-agnostic mailbox messaging (`receive_envelope`).
- Includes the full `#![no_std]` **`anix-llm-codec`** wire codec (`encode_llm_request`, `LlmStreamDecoder`, `classify_llm_http_error`, `encode_llm_models_request`, `decode_llm_models_response`) so browsers, Web Workers, Cloudflare Workers, Deno, and Bun can call OpenAI Responses, OpenAI Compat, Anthropic (with `browser_direct: true` CORS header), or Ollama directly via native `fetch()` + `ReadableStream` without a backend `anix-provider` process.

## Build

```sh
rustup target add wasm32-unknown-unknown
cd bindings/wasm
cargo build --release --target wasm32-unknown-unknown
wasm-bindgen --target web --no-typescript --out-dir /tmp/anix-browser-demo \
  target/wasm32-unknown-unknown/release/anix_browser.wasm
cp demo/index.html demo/dom.html demo/demo.js /tmp/anix-browser-demo/
```

## Run demo

Direct browser `fetch()` + `ReadableStream` (BYOK / CORS-enabled endpoint or thin transparent proxy, no `anix-provider` process required):

```sh
python3 -m http.server 8780 --directory /tmp/anix-browser-demo
# Open: http://127.0.0.1:8780/?dialect=anthropic&model=claude-sonnet-4-5
# (set sessionStorage.setItem('anix:api-key', 'sk-...') or pass &base_url=http://127.0.0.1:11434/v1&dialect=openai-compat&model=qwen3)
```

Or with the loopback `/provider` relay (used by `demo/check.mjs`):

```sh
python3 bindings/wasm/demo/serve.py /tmp/anix-browser-demo /path/to/anix-provider
```
