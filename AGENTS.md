# AGENTS.md

## 1. 规范源与四层边界
- **Core 规范（Normative）**：内核协议、三原语（Agent 文件 + Tree WAL + Maildir）、I/O、安全门禁与外部线协议以 [docs/RFC.md](docs/RFC.md) 为唯一事实源（`0.x` 版本号记录于文档头部，历史版本通过 Git 追溯），本文档不重复规范正文。
- **Runtime 说明（Informative）**：`msh`、`anix-approve`、`anix-provider`、`a*` 工具集（`aview`/`aclr`/`aplan`/`asub`/`aedit`）、独立钩子（`10-agents-md`/`15-memory`/`20-skills`/`30-tips`）与 FHS 打包安装详见 [docs/RUNTIME.md](docs/RUNTIME.md)。
- **分仓边界**：本仓库承载 Layer 1（`anix-core`）与 Layer 2（`anix-runtime`）；高阶交互壳（`anix-agent`）与生态项目（`anix-*`）均在独立仓库演进，严禁向 `anix-core` 反向耦合。
- 如发现协议缺口或需调整协议/行为，**必须先与用户明确沟通确认，严禁擅自修改 RFC 或偏离规范实现**。

## 2. Workspace 边界
- `core/anix-proto` / `core/anix-kernel` / `core/anix-transport`（`#![no_std]` + `alloc`）：唯一线协议、Sans-I/O 状态机与传输端口事实源，**禁止引入网络 / 异步 / OS 运行时依赖**，**严禁依赖** `codecs/`。
- `codecs/anix-llm-codec`（Layer 2，`#![no_std]` + `alloc`）：上游 LLM 协议（OpenAI Responses / OpenAI Compat / Anthropic）纯 Sans-I/O HTTP/SSE 编解码器，仅依赖 `core/anix-proto`，不含 HTTP 客户端、文件 I/O 或 OAuth 逻辑。
- `host/anix-core`（Layer 1，`anix`）：现代 OS 宿主解释器，**严禁依赖** `codecs/`、`msh` / `anix-providers` / `anix-tools` 以及 `bindings/` / `ports/` / `packaging/`，**严禁**内置审批策略、技能/指南 Prompt 注入、硬编码 `"msh"` 工具名或项目目录隐式发现。
- `host/msh`（`msh`）、`host/anix-providers`（基于 `anix-llm-codec` 的薄 `ureq` 驱动 `anix-provider`，通过 `[providers.<name>].args` 选择方言）、`host/anix-tools`（`aview`、`aclr`、`aplan`、`asub`、`aedit`、`anix-hook`、`anix-approve`）与 `runtime/tips/`：属于 Layer 2（`anix-runtime`）可替换参考实现。
- `bindings/`（`c`、`wasm`）：独立 workspace，只依赖 `core/` 与 `codecs/`，向外部语言与运行时暴露稳定 ABI。
- `ports/`（`esp32c3`、`linux-i386`）：独立 workspace，面向无 `std` 环境的自托管移植，只依赖 `core/`（及按需 `codecs/`），自带 I/O 驱动。
- `packaging/`（`docker`、`legacy-windows`）：不放 Rust crate，只消费 `host/` 产出特定环境交付制品；`legacy-win9x` feature 严格限定于 `host/anix-os` 内。
- Linux 专属系统调用（`pidfd`、`PR_SET_PDEATHSIG`、Landlock）严格隔离在 `#[cfg(target_os = "linux")]` 模块（`host/anix-core/src/platform/linux.rs`）。

## 3. Rust 编码规范
- **零警告**：提交前必须通过 `cargo fmt --all -- --check` 与 `cargo xclippy`（`-D warnings`），保持 0 未使用依赖警告。
- **依赖管理**：公共依赖集中在根 `Cargo.toml`；为保证 `x86_64-unknown-linux-musl` 完全静态链接（`ldd` → `not a dynamic executable`），优先选用纯 Rust 库（如 `rustls`）。
- **错误处理**：库层用 `thiserror`，CLI 入口统一映射为 `anix_proto::exit_code::ExitCode`；处理外部输入严禁 `.unwrap()` / `.expect()`。
- **`unsafe` 纪律**：仅限底层 POSIX/Linux syscall 封装，每处必须附 `// SAFETY:` 注释。

## 4. 测试与验证
- 默认测试套件严禁依赖真实外网 LLM API，集成测试使用 Mock Provider 与临时目录。
- 常用命令：
  ```sh
  cargo fmt --all -- --check
  cargo xclippy
  cargo xtest
  ./scripts/install-local.sh           # 按 FHS 路径安装到 ~/.local/{bin,libexec/anix}
  ```
- 涉及 FD、进程组、信号、`flock`、Landlock 或静态链接的改动，必须在 Linux 环境完成目标架构验证。

## 5. Git 与隐私
- 本仓库强制 GPG 签名提交与打标（`commit.gpgsign = true`、`tag.gpgsign = true`），禁止 `--no-gpg-sign`。
- 使用 Conventional Commits（如 `feat(core): ...`、`refactor(core): ...`、`feat(tools): ...`），保持提交小而原子。
