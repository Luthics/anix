# Anix (POSIX-Native Agent Core & Runtime)

POSIX-native Agent kernel and reference runtime (`ir_version = 1`, Core spec `v0.4.0-rfc` in [docs/RFC.md](docs/RFC.md), Reference Runtime guide in [docs/RUNTIME.md](docs/RUNTIME.md)) built in Rust as independent static binaries with zero external runtime dependencies.

> **Core philosophy**: The kernel owns only three primitives — an **Agent file (`*.agent`)**, a **Tree WAL**, and a **Maildir**. Every wakeup is a message arriving in Maildir; every callback is `anix send`.

## Layered Architecture

Anix follows a strict, unidirectional 4-tier progression enforced at the **POSIX process & wire-protocol boundary**:

| Tier | Name | Scope & Repository | Role |
| :--- | :--- | :--- | :--- |
| **Layer 1** | **`anix-core`** | This repo ([docs/RFC.md](docs/RFC.md), Normative) | Minimal POSIX Agent kernel (`anix` + `anix-proto`): two-axis contract (`shell` + `output`), FD 0/1/2/4..9, Tree WAL (`--leaf`, `fork`, `fsck`, `log`), unified Maildir event loop (`--inbox`, `send [--wait]`, `--notify`, `hold` leases), POSIX `StrictModes`, and language-agnostic wire protocols. Zero dependencies on any shell, approval UI, LLM SDK, or TUI. |
| **Layer 2** | **`anix-runtime`** | This repo ([docs/RUNTIME.md](docs/RUNTIME.md), Informative) | Batteries-included reference distribution: `anix` + `msh` (with background reaper) + `anix-approve` (shell approval wrapper) + `a*` (`aview`, `aclr`) + `anix-provider` + standalone `pre-context.d/` hooks (`20-skills`, `30-tips`) + `install.sh`. Every non-core component is replaceable. |
| **Layer 3** | **`anix-agent`** | Separate repo (out of Core RFC) | High-level interactive shell / coding harness (Claude Code / Pi style: TUI, session tree browser, approval UI, diff viewer) driving `anix-runtime` strictly over RFC protocols. |
| **Layer 4** | **`anix-*`** | Separate repos (out of Core RFC) | Independent ecosystem packages: custom providers, policy engines, socket bridges, trace dashboards, domain agent/skill packs in any language. |

## Quick Install

Install the latest prebuilt release (`macOS` Apple Silicon / Intel, `Linux` x86_64 / arm64 static musl, `Windows 10 1809+ / 11` x86_64) into `~/.local`, along with a starter `~/.config/anix/config.toml`, `hooks/pre-context.d/{10-agents-md,15-memory,20-skills,30-tips}`, and `~/.config/anix/agents/bash.agent`:

**Linux / macOS:**

```sh
# Public repo (direct curl)
curl -fsSL https://raw.githubusercontent.com/Luthics/anix/main/install.sh | sh

# Private repo (via authenticated GitHub CLI)
gh api repos/Luthics/anix/contents/install.sh -H "Accept: application/vnd.github.raw" | sh
```

**Windows (PowerShell 5.1 / PowerShell 7):**

```powershell
irm https://raw.githubusercontent.com/Luthics/anix/main/install.ps1 | iex
```

> **Windows shell note**: `msh.exe` defaults to PowerShell 7 (`pwsh.exe`) when installed and automatically falls back to built-in Windows PowerShell 5.1 (`powershell.exe`). Commands are executed via UTF-16LE `-EncodedCommand` with UTF-8 no-BOM encoding. Installing [PowerShell 7](https://aka.ms/powershell) is recommended for best performance and cross-platform syntax compatibility.

Then configure your provider endpoint and API key in `~/.config/anix/config.toml` (or export `OPENAI_API_KEY` / `$env:OPENAI_API_KEY`), verify with `anix --doctor`, and run:

```sh
anix --doctor
~/.config/anix/agents/bash.agent "show disk usage"
```

## Run with Docker

The Layer 2 runtime image uses the Linux release binaries for `linux/amd64` and `linux/arm64`. Replace `vX.Y.Z` with the published release tag. Set `OPENAI_API_KEY` and `ANIX_MODEL` in your environment to use the bundled OpenAI Responses example.

```sh
image=ghcr.io/luthics/anix-runtime:vX.Y.Z
config=/usr/share/anix/examples/config.toml
agent=/usr/share/anix/examples/bash.agent

printf '%s\n' 'Reply with a short greeting.' | docker run --rm -i \
  -e OPENAI_API_KEY -e ANIX_MODEL "$image" --config "$config" --shell none "$agent"
```

For a resident agent, use a local named volume and mount it at `/data` on every run so the WAL, branch references, and Maildir persist across container replacement.

```sh
docker run --rm -d --name anix-worker --mount type=volume,src=anix-data,dst=/data \
  -e OPENAI_API_KEY -e ANIX_MODEL "$image" --config "$config" --shell none \
  -c /data/session.ctx.jsonl --inbox /data/inbox --idle-timeout 0 "$agent"
docker exec anix-worker anix send /data/inbox --wait --timeout 60 'Reply with a short greeting.'
docker stop anix-worker
```

Pass a different `.agent` or `--config` path to use your own agent or Provider. The image runs as UID/GID `10001`, so mounted input files must be readable by that user. For synchronous Maildir calls, run `anix send --wait` inside the worker container so both processes can access the temporary reply directory.

To build locally, place the matching `anix-<version>-<target>.tar.gz` release archive in `artifacts/`. Set `version` to the archive's release tag, then run `docker buildx build -f packaging/docker/Dockerfile --load --build-arg "ANIX_VERSION=$version" -t anix-runtime:local .`. Run `bash packaging/docker/smoke.sh anix-runtime:local` to test the result with an offline Mock Provider.

The Release workflow publishes the multi-platform image to GitHub Container Registry on `v*` tag pushes using its `GITHUB_TOKEN`. A manually dispatched Release workflow builds and tests the images. GHCR packages are private on first publication by default. For a private package, sign in to `ghcr.io` with a personal access token (classic) that has `read:packages` access before pulling.

## Workspace Architecture

| Crate | Binary | Default FHS Install Path | Role |
| :--- | :--- | :--- | :--- |
| [`core/anix-proto`](core/anix-proto) | _(lib, `no_std`)_ | — | Single source of truth for Canonical IR v1 JSONL, Tree WAL events, Maildir envelope headers, Provider events, `$ANIX_CTL` frames, Trace envelope, and standard exit codes. |
| [`core/anix-kernel`](core/anix-kernel) | _(lib, `no_std`)_ | — | Pure Sans-I/O Agent Loop, Tree WAL lineage/recovery, and Mailbox/Hold/Steering state machine (`step(KernelEvent, now_ms) -> Vec<KernelEffect>`). |
| [`core/anix-transport`](core/anix-transport) | _(lib, `no_std`)_ | — | Transport-decoupled ports (`MailboxTransport`, `InferenceTransport`, `ToolTransport`, `JournalTransport`), opaque `Endpoint` URIs, wire codecs, and `InMemoryBus`. |
| [`host/anix-os`](host/anix-os) | _(lib)_ | — | Layer 0 modern OS primitives (POSIX & Win32). |
| [`host/anix-core`](host/anix-core) | `anix` | `~/.local/bin/anix` | Modern OS host interpreter: CLI (`run`, `send`, `fork`, `fsck`, `log`, `--doctor`), 4-layer config, FD 0/1/2/4..9 & `--trace-fd`, Tree WAL + cross-file `fork`, unified Maildir loop (`--inbox`/`hold`/`--notify`/`--lock-wait`), POSIX `StrictModes`, signals, Landlock. |
| [`host/msh`](host/msh) | `msh` | `~/.local/libexec/anix/msh` | Model-oriented non-interactive shell wrapper: anti-hang env, binary circuit breaker, ANSI stripping, output folding, background reaper notifying `$ANIX_INBOX` via Maildir + `$ANIX_CTL` `hold` leases. |
| [`host/anix-providers`](host/anix-providers) | `anix-provider` (BusyBox symlinks: `anix-provider-{openai-responses,openai-compat,anthropic}`) | `~/.local/libexec/anix/anix-provider` | Unified Canonical IR v1 HTTP/SSE adapter supporting persistent `coprocess` and `oneshot` modes across OpenAI Responses, OpenAI-compatible Chat Completions, and Anthropic Messages. |
| [`host/anix-tools`](host/anix-tools) | `aview`, `aclr`, `aplan`, `asub`, `aedit`, `anix-hook`, `anix-approve` | `~/.local/libexec/anix/{tools/,anix-hook,anix-approve}` | Layer 2 model tools and composable shell approval wrapper (`anix-approve -- msh`). |

## Development Commands

```sh
# Format, lint, and test
cargo fmt --all -- --check
cargo xcheck
cargo xclippy
cargo xtest

# Static Linux x86_64 release build (requires x86_64-unknown-linux-musl target)
cargo build --release --workspace --target x86_64-unknown-linux-musl

# Install locally built binaries & Layer 2 hooks into ~/.local and ~/.config/anix
./scripts/install-local.sh          # Linux / macOS
.\scripts\install-local.ps1         # Windows (PowerShell)
```

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
