# `ports/`

**Invariant:** Every subdirectory is an independent Cargo workspace implementing a self-hosted runtime in a `#![no_std]` or non-standard environment by directly embedding `core/*` and owning its own I/O drivers.

- [`esp32c3/`](esp32c3/) — Bare-metal RISC-V microcontroller port over UART (`serial_wire`).
- [`linux001/`](linux001/) — Freestanding i386 Linux 0.01 (`a.out` / ELF) port over COM1 serial.
