# Anix

[![Release](https://img.shields.io/github/v/release/Luthics/anix?style=flat-square)](https://github.com/Luthics/anix/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/Luthics/anix/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/Luthics/anix/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue?style=flat-square)](LICENSE)

Anix is an AI agent kernel built around files, pipes, and OS processes. It models an agent with three file-based primitives: an executable `*.agent` script, a forkable Tree WAL, and a Maildir queue.

For an interactive coding terminal, use [anix-tui](https://github.com/Luthics/anix-tui). To embed the engine in C, Python, Go, or browsers, see [`bindings/`](bindings/README.md). The full wire specification lives in [`docs/RFC.md`](docs/RFC.md).

## Overview

Anix ships as static Rust binaries with no Node.js or Python runtime dependency. Each `*.agent` file runs directly via a shebang, reads from `stdin`, writes final output to `stdout`, and logs diagnostics to `stderr`. You can chain agents in shell pipelines, wake resident workers by dropping files into a Maildir (`anix send`), and branch sessions across concurrent processes with `anix fork`.

The kernel keeps execution mechanism separate from policy. Shells (`msh`, `/bin/sh`), approval wrappers (`anix-approve`), LLM providers (`anix-provider`), context hooks (`pre-context.d/`), and terminal UIs (`anix-tui`) all run as separate processes across documented wire protocols, so any layer can be replaced independently.

Because the core state machine (`anix-kernel`) has no OS, network, or async runtime dependencies, the same engine builds for Linux, macOS, Windows, Docker, browser WebAssembly, C ABI hosts, ESP32-C3 microcontrollers, and legacy systems back to Windows 95 and Linux 0.01.

## Getting started

Install on macOS or Linux:

```sh
curl -fsSL https://raw.githubusercontent.com/Luthics/anix/main/install.sh | sh
```

Install on Windows (PowerShell 5.1 or 7):

```powershell
irm https://raw.githubusercontent.com/Luthics/anix/main/install.ps1 | iex
```

Export an API key (or edit `~/.config/anix/config.toml`), check your environment, and run the starter agent:

```sh
export OPENAI_API_KEY="sk-..."
anix --doctor
~/.config/anix/agents/bash.agent "show disk usage"
```

## Usage

### Executable agents and pipes

Save a Markdown prompt with YAML frontmatter and mark it executable (`chmod +x reviewer.agent`):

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

Agents compose with standard shell pipes:

```sh
git diff main | ./reviewer.agent -q | ./translator.agent -q > review.md
```

### Tree WAL and parallel branching

Every persisted session is an append-only Tree WAL JSONL file. You can branch from any historical node into a new file without copying parent history, and each branch holds its own file lock:

```sh
# Persist a session
./coder.agent -c session.wal.jsonl "Audit the auth module"

# Fork from node #4 into an independent branch (read-only parent link)
anix fork session.wal.jsonl --leaf 4 -o branch-b.wal.jsonl
./coder.agent -c branch-b.wal.jsonl "Try a lock-free redesign instead"

# Verify integrity and inspect lineage
anix fsck branch-b.wal.jsonl
anix log branch-b.wal.jsonl
```

### Resident agents and Maildir IPC

Passing `--inbox <DIR>` turns an agent into an event-driven worker (`inotify`, `kqueue`, or Win32 directory watching) with WAL crash deduplication, synchronous RPC, and optional `Anix-X-*` routing headers:

```sh
# Start a resident worker
./coder.agent -c worker.wal.jsonl --inbox /tmp/worker-inbox --idle-timeout 0 &

# Synchronous request/reply over Maildir
anix send /tmp/worker-inbox --wait --timeout 60 "Run the test suite and summarize failures"

# Async delivery with Layer 4 routing headers
anix send /tmp/outbox --x-header To=cap://reviewer --x-header Hop-Limit=4 "Audit PR #152"
```

### Multi-provider routes and fallback

Select models as `<provider>/<model>` or define fallback routes in `~/.config/anix/config.toml`:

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

A route switches to the next candidate only when zero output deltas have been emitted and the error is switchable (`401`, `402`, `403`, `404`, `429`, `5xx`, network error, or timeout). Cross-provider fallback drops incompatible provider state and keeps using the healthy candidate for the rest of the current cycle. Run `anix models` to list models across configured providers.

## Supported targets

Every target below runs the same `anix-kernel` state machine and writes `anix fsck`-compatible Tree WALs:

| Platform | Release artifact | Notes |
| :--- | :--- | :--- |
| Linux, macOS, Windows 10 and 11 | `anix-<tag>-{linux-musl,apple-darwin,windows-msvc}.tar.gz` | Static musl binaries on Linux (with Landlock `--sandbox`); native Win32 and PowerShell support on Windows |
| Docker (OCI) | `ghcr.io/luthics/anix-runtime:<tag>` | Multi-arch (`linux/amd64`, `linux/arm64`), non-root UID `10001` ([guide](packaging/docker/README.md)) |
| Browser and Workers (WASM) | `anix-wasm-<tag>.tar.gz` | Direct `fetch()` and `ReadableStream` via `anix-llm-codec`, no backend process ([guide](bindings/wasm/README.md)) |
| C ABI (`libanix`) | `libanix-<tag>-*.tar.gz` | `.so`, `.dylib`, `.dll`, static libs, and `anix.h` for Python, Go, Swift, Bun, Node, and C/C++ ([guide](bindings/c/README.md)) |
| ESP32-C3 (RISC-V MCU) | `anix-esp32c3-<tag>.tar.gz` | Bare-metal firmware streaming WAL and envelopes over UART0 ([guide](ports/esp32c3/README.md)) |
| Windows 95, XP, Windows 7 SP1 | `anix-<tag>-windows-{win9x,xp,win7}.tar.gz` | Native Win32 builds with a Win9x IAT shim and static CRT (no UCRT DLL imports) on clean Windows 7 ([guide](packaging/legacy-windows/README.md)) |
| Linux 0.01 (1991) to 2.4+ i386 | `anix-linux-i386-<tag>.tar.gz` | Freestanding `int 0x80` `a.out` and `ELF32` binaries running on a 4 MiB RAM 386 ([guide](ports/linux-i386/README.md)) |

## Repository layout

| Path | Description |
| :--- | :--- |
| [`core/`](core/) | OS-free wire types (`anix-proto`), core state machine (`anix-kernel`), and transport traits/codecs (`anix-transport`), all `no_std + alloc` |
| [`codecs/`](codecs/README.md) | Standalone HTTP/SSE codec (`anix-llm-codec`) for OpenAI Responses, OpenAI Compat, and Anthropic (`no_std + alloc`) |
| [`host/`](host/) | Native OS runtime: `anix` (`anix-core`), `msh`, `anix-provider`, `anix-os`, and Layer 2 tools (`aedit`, `aview`, `aclr`, `aplan`, `asub`, `anix-hook`, `anix-approve`) |
| [`bindings/`](bindings/README.md) | Standalone C ABI (`bindings/c`) and WebAssembly (`bindings/wasm`) workspaces |
| [`ports/`](ports/README.md) | Standalone bare-metal and legacy ports for ESP32-C3 (`ports/esp32c3`) and legacy Linux i386 (`ports/linux-i386`) |
| [`packaging/`](packaging/README.md) | Multi-arch [Docker image](packaging/docker/README.md) and [legacy Windows](packaging/legacy-windows/README.md) build scripts |
| [`docs/RFC.md`](docs/RFC.md) | Core specification covering CLI, Tree WAL, Maildir IPC, FD contracts, StrictModes, and wire protocols |
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) | Two-layer decoupling design and workspace dependency boundaries |
| [`docs/RUNTIME.md`](docs/RUNTIME.md) | Layer 2 reference runtime guide (`msh`, `anix-approve`, `anix-provider`, tools, hooks, and Windows notes) |

Related projects: [anix-tui](https://github.com/Luthics/anix-tui) is the interactive terminal workbench built on Anix's external wire protocols.

## Building from source

```sh
cargo fmt --all -- --check
cargo xclippy
cargo xtest
./scripts/install-local.sh    # Linux / macOS (Windows: .\scripts\install-local.ps1)
```

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
