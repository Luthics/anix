# Anix Freestanding Legacy Linux i386 Port (`ports/linux-i386`)

Standalone `#![no_std]` i386 (`int 0x80`) host adapter built on **`anix-kernel`** + **`anix-transport::codec::serial_wire`**, targeting historical Linux kernels from **Linux 0.01 (1991)** through **Linux 1.x (`a.out` / early ELF)** and **Linux 2.0–2.4+ (`ELF32`)**.

- Kept outside the root `Cargo.toml` workspace so nightly `build-std` and custom `i386-anix.json` settings never affect modern OS builds.
- Shares the unified `#![no_std]` kernel driver (`anix_transport::runner::KernelRunner`) with `ports/esp32c3` — inheriting zero-copy `AgentKernel::request_view`, live `EmitDelta` streaming, `-c <WAL>` persistence & crash recovery (`SessionState::replay_events`), `--model` / `--max-turns`, POSIX stdin-to-EOF prompt input, in-band `NeedCompact`, and `ANIX MSG` steering/replies without duplicating the agent loop.

## Build

```sh
RUSTC_BOOTSTRAP=1 sh ports/linux-i386/boot/build.sh /tmp/anix-linux-i386 aout
RUSTC_BOOTSTRAP=1 sh ports/linux-i386/boot/build.sh /tmp/anix-linux-i386 elf
```
