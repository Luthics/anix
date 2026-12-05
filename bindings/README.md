# `bindings/`

**Invariant:** Every subdirectory is an independent Cargo workspace that depends only on `core/*` and `codecs/*`, exporting a stable ABI for an external language or runtime (where the caller owns all I/O).

- [`c/`](c/) — C ABI shared/static library (`libanix.so` / `libanix.dylib` / `anix.dll` + `include/anix.h`) for Bun, Node, Python, Go, Swift, and C/C++.
- [`wasm/`](wasm/) — WebAssembly binding (`wasm-bindgen`) for browsers, Web Workers, Cloudflare Workers, Deno, and Node.
