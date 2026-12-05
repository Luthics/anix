# Legacy Windows Packaging (`packaging/legacy-windows`)

Build glue and Win32 IAT compatibility shim for running real native Rust `anix`, `msh`, and `anix-provider` binaries on legacy Windows systems:

| Target flag | Guest OS | Rust target | Subsystem | Notes |
| --- | --- | --- | --- | --- |
| `-Target Win9x` | Windows 95 OSR2, Windows 98 SE, Windows NT 4.0 | `i586-rust9x-windows-msvc` | `4.0` | Links `win9x-compat.c`, enables `legacy-win9x` (16-byte heap alignment + x87 FPU mask + `LockFile` fallback), disables TLS (`--no-default-features`) |
| `-Target XP` | Windows XP SP3 | `i686-rust9x-windows-msvc` | `5.01` | Uses `rust9x` without `unicows` or `win9x-compat.c`, disables TLS (`--no-default-features`) |
| `-Target Win7` | Windows 7 SP1 x64 | `x86_64-win7-windows-msvc` | `6.1` | Builds `std` via `rust-src` with `+crt-static` (zero `api-ms-win-crt-*` DLLs), full TLS enabled |

## Files

- [`win9x-compat.c`](win9x-compat.c) — Freestanding C11 IAT import replacement layer (`REPLACE_IMPORT`) providing runtime `GetProcAddress` forwarding and safe Win9x fallbacks for 17 modern Win32 APIs (Job Objects, ToolHelp32W→A, `SetFilePointerEx`, `SystemFunction036`→`CryptGenRandom`, SSE-free `__security_init_cookie`, `EncodePointer`/`DecodePointer`, `GetModuleHandleExW`, etc.).
- [`build.ps1`](build.ps1) — PowerShell driver that builds `anix-core`, `msh`, and `anix-providers` for `Win9x`, `XP`, or `Win7` into `packaging/legacy-windows/target/legacy-<target>/` without touching the default workspace build.

## Usage

```powershell
# Windows 95 / 98 / NT 4.0
./packaging/legacy-windows/build.ps1 -Target Win9x -SdkRoot C:\path\to\xwin

# Windows XP
./packaging/legacy-windows/build.ps1 -Target XP -SdkRoot C:\path\to\xwin

# Windows 7 x64
./packaging/legacy-windows/build.ps1 -Target Win7
```

## Runtime Tips for Win95 / Win98

- Point `HOME` to a writable directory (e.g. `SET HOME=C:\ANIXLAB\HOME`) and place `config.toml` at `%HOME%\.config\anix\config.toml`, or pass `SET ANIX_CONFIG=...` directly (`anix` automatically falls back to `%WINDIR%` / current working directory if neither `HOME` nor `USERPROFILE` is set).
- For native `COMMAND.COM` execution via `MSH.EXE`, set `SET MSH_WIN_SHELL=C:\COMMAND.COM` (OEM console text decoding is enabled automatically on Windows; set `MSH_WINDOWS_CONSOLE_TEXT=0` to disable).
- Without TLS (`Win9x` / `XP`), point the provider `base_url` at a local/LAN HTTP OpenAI-compatible proxy.
- On consoles without VT/ANSI support, `anix` automatically falls back to native `SetConsoleTextAttribute` dim styling instead of emitting ANSI escapes, and `$ANIX_CTL` falls back to a temporary file relay when Win32 Named Pipe Server creation is unavailable.
