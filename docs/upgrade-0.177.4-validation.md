# Codex 0.177.4 upgrade validation

核验日期：2026-12-12。由 0.177.3 升级至官方稳定版
[rust-v0.177.4](https://github.com/openai/codex/releases/tag/rust-v0.177.4)，
固定 annotated tag object `14cc20e95e9a22439fdd9a5ae1a52a6b3269263e`
及提交 `50c90d2e9294930c2a5ee77eb106498f1e2a096e`。
发布于 `2026-12-12T21:59:07Z`。

## 改动

所有 Codex Git 依赖、运行时版本常量、当前版本文档及 vendored `codex-api`
版本和依赖 revision 已更新。Cargo.lock 中 72 个 Codex Git 包均固定到发布提交；
943 个共享 registry 包与上游锁文件版本一致。Cargo patches 与上游保持相同 revision，
没有新增依赖漂移。

官方资源 SHA-256 已校验：

- CLI `codex-x86_64-unknown-linux-musl.tar.gz`：
  `ce7f935d57c42f85e579062da33705e99bd1f88dd174d2abd866db077e63d22c`
- `bwrap-x86_64-unknown-linux-musl.tar.gz`：
  `ac948c9e9b76240086138efebfedf285671f60d45e50aec990ec4f7a99080de8`
- `codex-code-mode-host-x86_64-unknown-linux-musl.tar.gz`：
  `cef25d7c09536ee5cf7584e8fb0ace45c8ea589079919c6fcdc1dcca9a8190ae`

上游 0.177.4 移除了 Core 中 Cyber Access Program prediction propagation 及相关
sample-thread 逻辑；`codex-api` 源码、公开客户端 API 和
`core/context/base_instructions.rs` 未变更。Vendored API 源文件和上游集成测试与发布版
逐字节一致（仅保留现有网关扩展）；`vendor/raw-transport.patch` 已针对发布源码重审，
无需改动。Rust 工具链仍为 1.99.1，Docker 基础镜像版本和 digest 也无需更新。

## 验证

- `cargo setup`：通过；CLI 版本/提交及三项官方资源校验通过，客户端测试依赖安装通过。
- `cargo fmt --all -- --check`：通过。
- `cargo clippy --workspace --all-targets --locked -- -D warnings`：通过。
- `cargo test --workspace --locked`：375 passed，0 failed，12 ignored。
- `cargo test --locked --test gateway actual_ -- --ignored`：5 passed。
- `python3 scripts/verify-codex-source.py`：通过；72 个 Codex Git 包、943 个共享 registry
  包、51 个未修改源码文件及 7 个原样上游集成测试已核验；SSE parser 未变。
- `cargo test --locked --test source_audit -- --ignored`：1 passed。

容器镜像构建与 smoke test 未运行；凭据相关 live 测试未运行。官方客户端集成测试使用本地
模拟上游 fixtures。
