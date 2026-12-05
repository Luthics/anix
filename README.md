<div align="center">

# Anix

**An AI agent kernel dissolved into POSIX.**

[![Release](https://img.shields.io/github/v/release/Luthics/anix?style=flat-square)](https://github.com/Luthics/anix/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/Luthics/anix/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/Luthics/anix/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue?style=flat-square)](LICENSE)
[![no_std Core](https://img.shields.io/badge/core-no__std%20Rust-orange?style=flat-square)](docs/ARCHITECTURE.md)

</div>

Anix strips the AI agent harness down to **three POSIX primitives**: an executable **`*.agent`** file, a forkable **Tree WAL**, and a **Maildir**.

Looking for an interactive coding terminal? Install **[anix-tui](https://github.com/Luthics/anix-tui)** (the official Layer 3 terminal workbench).  
Embedding Anix in Python, Go, C, or browsers? See **[`bindings/`](bindings/README.md)** (`libanix` C ABI & WebAssembly).  
Want the wire specification? Read **[`docs/RFC.md`](docs/RFC.md)**.

---

## Why Anix

Most agent harnesses are monolithic apps that bundle a TUI, an LLM SDK, an approval UI, a database, and a plugin framework into one Node/Python runtime.

Anix takes the opposite stance: **agents are POSIX processes, not apps.**

- **Zero runtime dependencies.** Ships as standalone static Rust binaries — no Node.js, no Python, no daemon required to get started.
- **Composable like Unix tools.** Every `*.agent` script runs via shebang, speaks `stdin`/`stdout`/`stderr`, composes over pipes, wakes up via Maildir (`anix send`), and branches conversations with zero-copy `anix fork`.
- **Mechanism separated from policy.** Shells (`msh`, `/bin/sh`), approval wrappers (`anix-approve`), LLM providers (`anix-provider`), context hooks (`pre-context.d/`), and UIs (`anix-tui`) all plug in across language-agnostic process and wire boundaries. Replace any layer without touching the kernel.
- **One `#![no_std]` Sans-I/O kernel everywhere.** The same deterministic state machine and `fsck`-verifiable Tree WAL runs from **1991 Linux 0.01 (4 MiB RAM 386)** and **Windows 95** through **ESP32-C3 microcontrollers** and **browser WebAssembly** to modern **Linux, macOS, Windows, and Docker**.

---

## Quickstart

### Install

**macOS / Linux:**

```sh
curl -fsSL https://raw.githubusercontent.com/Luthics/anix/main/install.sh | sh
```

**Windows (PowerShell 5.1 / 7):**

```powershell
irm https://raw.githubusercontent.com/Luthics/anix/main/install.ps1 | iex
```

Export an API key (or edit `~/.config/anix/config.toml`), verify your setup, and run:

```sh
export OPENAI_API_KEY="sk-..."
anix --doctor
~/.config/anix/agents/bash.agent "show disk usage"
```

---

## What It Looks Like

### 1. Executable Agents & Unix Pipes

Write a plain Markdown file with YAML frontmatter and `chmod +x` it:

```markdown
#!/usr/bin/env anix
---
name: reviewer
model: openai-responses/gpt-5.4
shell: none
output: reply
---
Review the diff on stdin and return only high-risk bugs as concise bullet points.
```

Compose agents with ordinary shell pipelines:

```sh
git diff main | ./reviewer.agent -q | ./translator.agent -q > review.md
```

### 2. Tree WAL Persistence & Zero-Copy Parallel Forking

Every session is an append-only Tree WAL JSONL file — inspectable, verifiable, and forkable across concurrent processes without copying history:

```sh
# Persist a session
./coder.agent -c session.wal.jsonl "Audit the auth module"

# Fork from node #4 into an independent branch (read-only parent link, separate lock)
anix fork session.wal.jsonl --leaf 4 -o branch-b.wal.jsonl
./coder.agent -c branch-b.wal.jsonl "Try a lock-free redesign instead"

# Verify integrity & inspect lineage
anix fsck branch-b.wal.jsonl
anix log branch-b.wal.jsonl
```

### 3. Resident Agents & Maildir IPC

Turn any agent into a persistent, event-driven daemon (`inotify`/`kqueue`/Win32) with crash deduplication, synchronous RPC, and `Anix-X-*` routing headers:

```sh
# Start a resident worker
./coder.agent -c worker.wal.jsonl --inbox /tmp/worker-inbox --idle-timeout 0 &

# Synchronous request/reply over Maildir
anix send /tmp/worker-inbox --wait --timeout 60 "Run the test suite and summarize failures"

# Async delivery with Layer 4 routing metadata
anix send /tmp/outbox --x-header To=cap://reviewer --x-header Hop-Limit=4 "Audit PR #152"
```

### 4. Multi-Provider Routing & Cycle-Sticky Fallback

Select models uniformly as `<provider>/<model>` or declare deterministic fallback chains in `~/.config/anix/config.toml`:

```toml
[defaults]
model = "fast"

[routes]
fast = ["openai-responses/gpt-5.4", "anthropic/claude-sonnet-4-5"]

[providers.openai-responses]
bin = "anix-provider"
args = ["openai-responses"]
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"

[providers.anthropic]
bin = "anix-provider"
args = ["anthropic"]
base_url = "https://api.anthropic.com/v1"
api_key_env = "ANTHROPIC_API_KEY"
```

Fallback triggers strictly on zero-delta failures (`401`/`402`/`403`/`404`/`429`/`5xx`/network/timeout), strips incompatible provider state across providers, and sticks to the healthy candidate for the rest of the cycle. Discover available models across providers with `anix models`.

---

## One Kernel, 1991 → 2026

Every target below runs the **same `#![no_std]` `anix-kernel` state machine** and produces **`anix fsck`-compatible Tree WALs**:

| Platform | Target / Artifact | Notes |
| :--- | :--- | :--- |
| **Linux / macOS / Windows 10–11** | `anix-<tag>-{linux-musl,apple-darwin,windows-msvc}.tar.gz` | Pure static musl on Linux (incl. Landlock `--sandbox`); native Win32/PowerShell on Windows |
| **Docker (OCI)** | `ghcr.io/luthics/anix-runtime:<tag>` | Multi-arch (`linux/amd64`, `linux/arm64`), non-root UID `10001` ([guide](packaging/docker/README.md)) |
| **Browser / Workers (WASM)** | `anix-wasm-<tag>.tar.gz` | Direct `fetch()` + `ReadableStream` via `anix-llm-codec`, zero backend process ([guide](bindings/wasm/README.md)) |
| **C ABI (`libanix`)** | `libanix-<tag>-*.tar.gz` | `.so` / `.dylib` / `.dll` + `anix.h` for Python, Go, Swift, Bun, Node, C/C++ ([guide](bindings/c/README.md)) |
| **ESP32-C3 (RISC-V MCU)** | `anix-esp32c3-<tag>.tar.gz` | Bare-metal `#![no_std]` firmware streaming WAL & envelopes over UART0 ([guide](ports/esp32c3/README.md)) |
| **Windows 95 / XP / Win7 SP1** | `anix-<tag>-windows-{win9x,xp,win7}.tar.gz` | Native Win32 builds with Win9x IAT shim & zero-UCRT static CRT on clean Win7 ([guide](packaging/legacy-windows/README.md)) |
| **Linux 0.01 (1991) – 2.4+ i386** | `anix-linux-i386-<tag>.tar.gz` | Freestanding `int 0x80` `a.out` & `ELF32` binaries running on 4 MiB RAM 386 ([guide](ports/linux-i386/README.md)) |

---

## Repository & Docs

| Path | Description |
| :--- | :--- |
| **[`core/`](core/)** | `#![no_std]` + `alloc` protocol (`anix-proto`), Sans-I/O kernel (`anix-kernel`), and transport ports (`anix-transport`) |
| **[`codecs/`](codecs/README.md)** | `#![no_std]` Sans-I/O HTTP/SSE wire codec (`anix-llm-codec`) for OpenAI Responses, OpenAI Compat, and Anthropic |
| **[`host/`](host/)** | Native OS runtime: `anix` (`anix-core`), `msh`, `anix-provider`, `anix-os`, and Layer 2 tools (`aedit`, `aview`, `aclr`, `aplan`, `asub`, `anix-hook`, `anix-approve`) |
| **[`bindings/`](bindings/README.md)** | Standalone C ABI (`bindings/c`) and WebAssembly (`bindings/wasm`) workspaces |
| **[`ports/`](ports/README.md)** | Standalone `#![no_std]` ports for ESP32-C3 (`ports/esp32c3`) and legacy Linux i386 (`ports/linux-i386`) |
| **[`packaging/`](packaging/README.md)** | Multi-arch [Docker image](packaging/docker/README.md) and [legacy Windows](packaging/legacy-windows/README.md) cross-build scripts |
| **[`docs/RFC.md`](docs/RFC.md)** | Normative Core specification (CLI, Tree WAL, Maildir IPC, FD contracts, StrictModes, wire protocols) |
| **[`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)** | Two-layer decoupling architecture and concentric-ring dependency invariants |
| **[`docs/RUNTIME.md`](docs/RUNTIME.md)** | Layer 2 reference runtime guide (`msh`, `anix-approve`, `anix-provider`, tools, hooks, Windows notes) |

### Ecosystem

- **[anix-tui](https://github.com/Luthics/anix-tui)** — Interactive inline terminal coding workbench (Layer 3) driving `anix` strictly over external wire protocols.

## Build from Source

```sh
cargo fmt --all -- --check
cargo xclippy
cargo xtest
./scripts/install-local.sh    # Linux / macOS (Windows: .\scripts\install-local.ps1)
```

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
