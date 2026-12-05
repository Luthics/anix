# Anix Two-Layer Decoupling Architecture

Anix separates **what an Agent is** (a deterministic inference loop + asynchronous message passing over an append-only Tree WAL) from **where it runs** and **how bytes move**.

## Concentric Ring Architecture

```text
Ring 0: core/anix-proto        (#![no_std] + alloc)
        Canonical IR v1, Tree WAL, MaildirEnvelope, ProviderEvent, CtlFrame, Trace, ExitCode.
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
            │
    ┌───────┴──────────────────────────────────────────────┐
    ▼                                                      ▼
Modern OS Mainline (`host/`)                         Isolated Platforms (`platforms/`)
  • host/anix-os        (POSIX / Win32 Layer 0)        • platforms/browser/  (WASM + fetch/DOM)
  • host/anix-core      (Maildir / msh / pidfd /       • platforms/capi/     (.so / .dylib / .dll)
                         kqueue / Win32)               • platforms/win9x/    (Win95/98/NT4/XP/Win7)
  • host/msh · host/anix-providers · host/anix-tools   • platforms/linux001/ (i386 a.out + COM1)
                                                       • platforms/esp32c3/  (RISC-V bare-metal)
                                                       • Future: rtos / evm
```

## Layer 1 — Runtime Decoupling (`anix-kernel`)

`anix-kernel` contains **no `std`, no `async`, no `Waker`, no OS syscalls, and no callback traits**:

- **Modern OS (`anix-core`)**: native event-driven loop (`pidfd`/`kqueue`/`WaitForMultipleObjects`, hooks, sandbox, tracer) backed by `anix-kernel` with zero polling degradation.
- **Browser WASM (`platforms/browser`)**: genuine JS `async/await` event loop driving `AgentKernel::step(...)` with automatic unclosed-tail recovery and `from_wal` persistence.
- **Embedded / RTOS (`platforms/esp32c3`, FreeRTOS, Embassy)**: tiny blocking or event-queue loop sleeping until `kernel.next_deadline_ms()`, zero `IrStream::clone()`, streaming WAL directly to UART/Flash.
- **Legacy Windows (`platforms/win9x`)**: compiles `host/` binaries (`anix`, `msh`, `anix-provider`) for Win95 / Win98 / NT 4.0 / XP / Win7 via a freestanding C11 IAT shim (`win9x-compat.c`), opt-in `legacy-win9x` feature, `COMMAND.COM` / `cmd.exe` fallback, and native Win32 console attributes.
- **Transactional VMs (EVM / zkVM)**: one transaction = one deterministic `kernel.step(event, block_ts_ms)` emitting `KernelEffect`s as event logs.

## Layer 2 — Transport Decoupling (`anix-transport`)

`anix-transport` never abstracts OS handles (`Fd`, `Pid`, `Path`, `Signal`). It abstracts only the 4 semantic dataflows using opaque `Endpoint` URIs (`maildir:///...`, `serial://com1`, `uart://0`, `postmessage://...`, `mqtt://...`, `mem://...`, `evm://...`), allowing heterogeneous agents across browsers, MCUs, legacy kernels, and servers to speak the exact same wire protocol.

## Workspace Hygiene Principle

Exotic target toolchains (`wasm-bindgen`, `js-sys`, `linked_list_allocator`, `esp-hal`, custom nightly `build-std` specs) live strictly inside standalone `platforms/*` manifests so the root `Cargo.toml` workspace remains fast, clean, and exclusively focused on modern OS delivery.
