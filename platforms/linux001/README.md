# Anix Freestanding Linux 0.01 Platform (`platforms/linux001`)

Standalone `#![no_std]` i386 host adapter built on **`anix-kernel`** + **`anix-transport::codec::serial_wire`**.

- Kept outside the root `Cargo.toml` workspace so nightly `build-std` and custom `i386-anix.json` settings never affect modern OS builds.
- Zero per-turn `IrStream::clone()` (uses zero-copy `AgentKernel::request_view`), unified `serial_wire` framing (including `ANIX MSG` inbound envelopes), and ZMAGIC `a.out` / static `ELF32` packaging.

## Build

```sh
RUSTC_BOOTSTRAP=1 sh platforms/linux001/boot/build.sh /tmp/anix-linux001
```
