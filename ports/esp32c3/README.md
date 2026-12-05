# Anix Bare-Metal ESP32-C3 Port (`ports/esp32c3`)

Standalone `#![no_std]` RISC-V host adapter built on **`anix-kernel`** + **`anix-transport::codec::serial_wire`**.

- Kept outside the root `Cargo.toml` workspace so `esp-hal` / `esp-alloc` and its MSRV (`1.88`) never pollute native OS builds.
- Shares the unified `#![no_std]` kernel driver (`anix_transport::runner::KernelRunner`) with `ports/linux-i386` — zero per-turn `IrStream::clone()`, zero duplicate RAM WAL buffering (streams `KernelEffect::PersistWal` straight over UART0 as `ANIX WAL <json>`), live `EmitDelta` streaming, and in-band `NeedCompact`.
- Supports persistent multi-cycle UART mailbox messaging via `ANIX MSG <envelope_json>` after the initial prompt completes.

## Build & Run (Espressif QEMU)

```sh
rustup target add riscv32imc-unknown-none-elf
cd ports/esp32c3
cargo build --release
espflash save-image --chip esp32c3 --merge --flash-size 4mb \
  target/riscv32imc-unknown-none-elf/release/anix-esp32c3 flash.bin
```
