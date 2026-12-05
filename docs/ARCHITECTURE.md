# Anix Two-Layer Decoupling Architecture

Anix separates **what an Agent is** (a deterministic inference loop + asynchronous message passing over an append-only Tree WAL) from **where it runs** and **how bytes move**.

## Concentric Ring Architecture

```text
Ring 0: core/anix-proto        (#![no_std] + alloc)
        Canonical IR v1, Tree WAL, MaildirEnvelope (incl. `Anix-X-*` headers), ProviderEvent, CtlFrame, Trace, ExitCode.
        Zero OS, zero async, zero I/O, zero-copy `ProviderRequestRef<'a>`.
            │
Ring 1: core/anix-kernel       (#![no_std] + alloc)  ── Layer 1: Runtime Decoupling
        Pure Sans-I/O state machine (`AgentKernel::step(KernelEvent, now_ms) -> Vec<KernelEffect>`).
        • session : Tree WAL lineage, replay, unclosed tool-call rollback, align_fold, token budgets
        • mailbox : Envelope dedup, hold leases (monotonic u64 ms), in_reply_to, turn-boundary steering
        • engine  : Streaming ProviderEvent aggregation, tool validation, CtlFrame semantics
            │
Ring 2: core/anix-transport    (#![no_std] + alloc)  ── Layer 2: Transport Decoupling
        Four minimal, orthogonal semantic ports (zero OS primitives) + shared codecs:
        • MailboxTransport   : send / poll / ack envelopes by opaque `Endpoint` URI
        • InferenceTransport : submit zero-copy `ProviderRequestRef`, stream `ProviderEvent`
        • ToolTransport      : invoke `ToolCall`, return `ToolInvocationResult` + `CtlFrame`s
        • JournalTransport   : append / flush `WalEvent`
        • codec              : `jsonl`, `envelope`, unified `serial_wire`, `mem::InMemoryBus`
        • runner             : shared `#![no_std]` `KernelRunner` + `SerialPortHost` HAL (reused by `ports/linux-i386` & `ports/esp32c3`)
            │
    ┌───────┼──────────────────────────────┬────────────────────────┐
    ▼       ▼                              ▼                        ▼
`codecs/` (`#![no_std]` + alloc, Layer 2)
• codecs/anix-llm-codec  (OpenAI Responses / OpenAI Compat / Anthropic HTTP+SSE codec)
    │
    ├───────┬──────────────────────────────┬────────────────────────┐
    ▼       ▼                              ▼                        ▼
`host/`                     `bindings/`                  `ports/`
Full-OS CLI runtime         Stable ABI exports           No-std self-hosted ports
(root Cargo workspace)      (caller owns I/O)            (port owns I/O)
• host/anix-os              • bindings/c     (libanix)   • ports/esp32c3  (RISC-V MCU)
• host/anix-core            • bindings/wasm  (WASM)      • ports/linux-i386 (i386 a.out/ELF)
• host/msh
• host/anix-providers (thin ureq driver over `anix-llm-codec`)
• host/anix-tools
    │
    ▼
`packaging/`  (zero Rust crates; builds & packages `host/` for delivery environments)
• packaging/docker          (OCI runtime container)
• packaging/legacy-windows  (Win95 / Win98 / NT 4.0 / XP / Win7 cross-build + IAT shim)
```

Dependency direction is strictly acyclic:

```text
(future sdk/) ──▶ bindings/ ──▶ codecs/ ──▶ core/ ◀── ports/
                  packaging/ ──▶ host/ ───▶ codecs/ (anix-providers only; anix-core ──▶ core/ only)
```

## Layer 1 — Runtime Decoupling (`anix-kernel`)

`anix-kernel` contains **no `std`, no `async`, no `Waker`, no OS syscalls, and no callback traits**:

- **Full-OS Host (`host/anix-core`)**: native event-driven loop (`pidfd`/`kqueue`/`WaitForMultipleObjects`, hooks, sandbox, tracer) backed by `anix-kernel` with zero polling degradation, also retargetable to Win95–Win7 via `packaging/legacy-windows`.
- **ABI Bindings (`bindings/c`, `bindings/wasm`)**: expose `AgentKernel::step(...)` over C ABI (`libanix.so`/`.dylib`/`.dll` + `anix.h`) and WebAssembly (`wasm-bindgen`) so Bun, Node, browsers, Workers, Python, Go, and C hosts drive their own native I/O loops.
- **No-std Ports (`ports/esp32c3`, `ports/linux-i386`)**: standalone `#![no_std]` hosts sleeping until `kernel.next_deadline_ms()`, zero `IrStream::clone()`, streaming WAL and envelopes over UART/COM1 (covering Linux 0.01–2.4+ `a.out`/`ELF32`).
- **Transactional VMs (EVM / zkVM)**: one transaction = one deterministic `kernel.step(event, block_ts_ms)` emitting `KernelEffect`s as event logs.

## Layer 2 — Transport Decoupling (`anix-transport`)

`anix-transport` never abstracts OS handles (`Fd`, `Pid`, `Path`, `Signal`). It abstracts only the 4 semantic dataflows using opaque `Endpoint` URIs (`maildir:///...`, `serial://com1`, `uart://0`, `postmessage://...`, `mqtt://...`, `mem://...`, `evm://...`), allowing heterogeneous agents across browsers, MCUs, legacy kernels, and servers to speak the exact same wire protocol.

## Workspace Hygiene Principle

- Root `Cargo.toml` contains only `core/*`, `codecs/*`, and `host/*`, and explicitly excludes `bindings/`, `ports/`, and `packaging/`.
- `core/*` and `host/anix-core` never depend on `codecs/*` (enforced by CI).
- Exotic toolchains (`wasm-bindgen`, `js-sys`, `linked_list_allocator`, `esp-hal`, nightly `build-std`, `rust9x`) never enter the root workspace or `Cargo.lock`.
- `legacy-win9x` is strictly confined to `host/anix-os` (enforced by CI).
