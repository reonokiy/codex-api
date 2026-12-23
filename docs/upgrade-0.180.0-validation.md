# Codex 0.180.0 upgrade validation

核验日期：2026-12-23。由 0.179.0 升级至官方稳定版
[rust-v0.180.0](https://github.com/openai/codex/releases/tag/rust-v0.180.0)，
固定 annotated tag object `3faccb326e929ab5f813ba00237b1b598b3fc618`
及提交 `cc8ab2ea5654c15673ca3095fee461c88429a0c3`。
发布于 `2026-12-23T01:47:07Z`。

## 改动

所有 Codex Git 依赖、运行时版本常量、当前版本文档及 vendored `codex-api`
版本、源码、集成测试和依赖 revision 已更新。`Cargo.lock` 中 76 个 Codex Git 包均固定到发布提交
（上游新增 `codex-utils-json-equality`）；955 个共享 registry 包与上游 `codex-rs/Cargo.lock`
版本一致（非上游共享依赖无漂移）；上游移除 `[patch.crates-io]` 中的 `transact-rs/sqlx` 补丁
并将 `sqlx` 系列包升级至 crates.io `0.9.1`，本仓库 `Cargo.toml` 同步移除 `sqlx-core` 与
`sqlx-sqlite` 补丁；上游 Git 依赖 `mxc-sdk` 随上游更新至 `1.2.0`
（`d666552e8d88074f337ac522973341221f5f15cb`）；其余 Cargo `[patch.*]` revision 与上游一致。

官方资源 SHA-256 已校验：

- CLI `codex-x86_64-unknown-linux-musl.tar.gz`：
  `5e71d014a798f154f0bf569f7b3b580b6506ddc3981fadbe8c7947c9bb8ea008`
- `bwrap-x86_64-unknown-linux-musl.tar.gz`：
  `505798bc98cc19272b7b6cac10d298d16ca21f642514cb6fbfbdfd0f18b9e5a8`
- `codex-code-mode-host-x86_64-unknown-linux-musl.tar.gz`：
  `2de8c46ca180946201e04e0ccbdadc595c859b95a4530310ae07b9e6a9636c98`

上游 0.180.0 对 `codex-api` 的改动已同步至 `vendor/codex-api`：

- 在 `src/common.rs`、`src/sse/responses.rs` 及集成测试 `tests/sse_end_to_end.rs` 为
  `ResponseEvent::Completed` 新增 `interrupted: bool` 字段，以区分 `response.incomplete`
  （`reason = "interrupted"`）与普通完成事件。
- 在 `src/endpoint/images.rs` 与 `src/endpoint/search.rs` 的测试中适配 `codex-protocol` 的
  `ImageReference::Inline { image_url: Arc<str> }` 类型变更。

网关 `src/images.rs` 与 `tests/cases/tools.rs` 同步适配 `ImageReference::Inline { image_url }`
从 `String` 变为 `Arc<str>`。网关扩展（`src/endpoint/raw.rs`、`tests/gateway_extensions.rs`
及六个补丁文件）所涉及的上游六个文件在 0.180.0 中均未变更，`vendor/raw-transport.patch` 内容与
校验值保持不变（`patch_sha256` 为
`c957fa518b4c4222dc1faa16f684583f204944cc817dd681f5c44b5bf1eb9f3d`）。
上游 `core/src/context/base_instructions.rs` 的 `ContextualUserFragment` 逻辑未变。
Rust 工具链仍为 1.99.1，`rust-toolchain.toml`、`Cargo.toml` 的 `rust-version` 及 `Dockerfile`
基础镜像无需更新。

## 验证

- `cargo fmt --all -- --check`：通过。
- `cargo check --workspace --all-targets --locked`：通过。
- `cargo clippy --workspace --all-targets --locked -- -D warnings`：通过。
- `python3 scripts/fetch-codex-baseline.py`：通过；CLI 版本/提交及三项官方资源校验通过。
- `python3 scripts/verify-codex-source.py`：通过；76 个 Codex Git 包、955 个共享 registry
  包、54 个未修改源码文件及 7 个原样上游集成测试已核验；SSE parser 未改动上游实现。
- `uv sync --locked --group live`：通过。
- `cargo test --workspace --locked`：390 passed，0 failed，12 ignored。
- `cargo test --locked --test gateway actual_ -- --ignored`：5 passed。
- `cargo test --locked --test source_audit -- --ignored`：1 passed。

容器镜像构建与冒烟测试交给 PR 的 GitHub Actions CI 在 amd64/arm64 上执行；凭据相关 live
测试未运行。官方客户端集成测试使用本地模拟上游 fixtures。
