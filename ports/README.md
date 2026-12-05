# `ports/`

**Invariant:** Every subdirectory is an independent Cargo workspace implementing a self-hosted runtime in a `#![no_std]` or non-standard environment by directly embedding `core/*` and owning its own I/O drivers.

- [`esp32c3/`](esp32c3/) — Bare-metal RISC-V microcontroller port over UART (`serial_wire`).
- [`linux-i386/`](linux-i386/) — Freestanding legacy Linux i386 (`int 0x80`, 0.01–2.4+ `a.out` / `ELF32`) port over COM1 serial.
