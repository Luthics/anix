# `packaging/`

**Invariant:** Contains **no Rust crates**. Every subdirectory consumes `host/*` binaries or sources to build, cross-compile, or package Anix for a specific delivery environment.

- [`docker/`](docker/) — Multi-arch OCI runtime container image (`Dockerfile`, `config.toml`, `smoke.sh`).
- [`legacy-windows/`](legacy-windows/) — Cross-compilation driver (`build.ps1`) and Win9x IAT compatibility shim (`win9x-compat.c`) for Windows 95 / 98 / NT 4.0 / XP / 7.
