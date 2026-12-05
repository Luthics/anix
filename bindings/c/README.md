# Anix C ABI Binding (`bindings/c`)

Compiles the pure Sans-I/O **`core/anix-kernel`** and **`codecs/anix-llm-codec`** into a standard C ABI dynamic/static library so any language or host software can embed both the Anix agent loop and OpenAI/Anthropic HTTP/SSE wire codec directly:

| Platform | Dynamic Library | Static Library |
|---|---|---|
| Linux | `libanix.so` | `libanix.a` |
| macOS | `libanix.dylib` | `libanix.a` |
| Windows | `anix.dll` (+ `anix.dll.lib`) | `anix.lib` |

- **Zero threads, zero blocking I/O, zero signals, zero async runtime** inside the library.
- Header file: [`include/anix.h`](include/anix.h).
- All FFI entry points guard against unwinding with `catch_unwind` and expose thread-local errors via `anix_last_error()`.

## Build

```sh
cargo build --release --manifest-path bindings/c/Cargo.toml
```

Artifacts are emitted to `bindings/c/target/release/`:
- Linux: `libanix.so`, `libanix.a`
- macOS: `libanix.dylib`, `libanix.a`
- Windows: `anix.dll`, `anix.lib`

## Run Python `ctypes` Demo

```sh
python3 bindings/c/examples/python_demo.py
```
