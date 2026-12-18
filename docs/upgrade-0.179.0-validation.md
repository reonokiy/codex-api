# Codex 0.179.0 upgrade validation

核验日期：2026-12-18。由 0.178.0 升级至官方稳定版
[rust-v0.179.0](https://github.com/openai/codex/releases/tag/rust-v0.179.0)，
固定 annotated tag object `d87013953bd3d917a546894a1c92ad5926d7f200`
及提交 `def35dcf1e9d26e96d542cbe87d9db15d088cb6b`。
发布于 `2026-12-17T22:51:58Z`。

## 改动

所有 Codex Git 依赖、运行时版本常量、当前版本文档及 vendored `codex-api`
版本、源码、集成测试和依赖 revision 已更新。`Cargo.lock` 中 75 个 Codex Git 包均固定到发布提交；
951 个共享 registry 包与上游 `codex-rs/Cargo.lock` 版本一致（上游移除 `landlock` `0.4.4`，
非上游共享依赖无漂移）；上游 Git 依赖 `rmcp` / `rmcp-macros` 随上游更新至 `3.14.0`
（`3a03a8418e431cea9329c0956e4f680c99e6047b`）；Cargo `[patch.*]` revision 与上游一致。

官方资源 SHA-256 已校验：

- CLI `codex-x86_64-unknown-linux-musl.tar.gz`：
  `8b465d21c85547983e2b4c789f5c05075b746fcff7cd67455b65481c78c93e74`
- `bwrap-x86_64-unknown-linux-musl.tar.gz`：
  `447fe1c0f86ea4de760c14f1eb05c7c0b085b844e70fc4d6c19bdaef7dfbaab5`
- `codex-code-mode-host-x86_64-unknown-linux-musl.tar.gz`：
  `38d6eed0a9bd7c7aad9d038c9a9c3bad36edf669b9523aec4723abef11b3763a`

上游 0.179.0 对 `codex-api` 的改动已同步至 `vendor/codex-api`：

- 在 `src/error.rs`、`src/api_bridge.rs`、`src/api_bridge_tests.rs` 及
  `src/sse/responses_error_tests.rs` 新增 `ApiError::StrongSessionRequired` 与
  `daybreak_red_strong_session_required`（HTTP 403 与流终止错误）映射及重新登录指引。
- 在 `src/sse/responses.rs` 与新增的 `src/sse/responses_body_tests.rs` 中，于
  `response.completed` 关闭事件通道后对 HTTP/1.1 `chunked` 响应限时清理尾部 `[DONE]`
  块（100 ms `FINAL_CHUNK_TIMEOUT`，按 `data: [DONE]\r\n\r\n` 长度上限），避免阻塞流完成同时
  让连接可归还连接池。
- 同步上游集成测试 `tests/models_integration.rs` 中的 `ModelInfo` 新字段
  （`defer_skill_tools`、`short_skill_tool_descriptions`、`defer_environment_context`）与断言。

网关扩展（`src/endpoint/raw.rs`、`tests/gateway_extensions.rs` 及六个补丁文件）所涉及的上游
六个文件在 0.179.0 中均未变更，`vendor/raw-transport.patch` 内容与校验值保持不变
（`patch_sha256` 为 `c957fa518b4c4222dc1faa16f684583f204944cc817dd681f5c44b5bf1eb9f3d`）。
上游 `core/src/context/base_instructions.rs` 的 `ContextualUserFragment` 逻辑未变，网关 `src/`
与 `tests/` 无需额外 API 适配。Rust 工具链仍为 1.99.1，`rust-toolchain.toml`、`Cargo.toml`
的 `rust-version` 及 `Dockerfile` 基础镜像无需更新。

## 验证

- `cargo fmt --all -- --check`：通过。
- `cargo check --workspace --all-targets --locked`：通过。
- `cargo clippy --workspace --all-targets --locked -- -D warnings`：通过。
- `python3 scripts/fetch-codex-baseline.py`：通过；CLI 版本/提交及三项官方资源校验通过。
- `python3 scripts/verify-codex-source.py`：通过；75 个 Codex Git 包、951 个共享 registry
  包、54 个未修改源码文件及 7 个原样上游集成测试已核验；SSE parser 未改动上游实现。
- `uv sync --locked --group live`：通过。
- `cargo test --workspace --locked`：390 passed，0 failed，12 ignored。
- `cargo test --locked --test gateway actual_ -- --ignored`：5 passed。
- `cargo test --locked --test source_audit -- --ignored`：1 passed。

容器镜像构建与冒烟测试交给 PR 的 GitHub Actions CI 在 amd64/arm64 上执行；凭据相关 live
测试未运行。官方客户端集成测试使用本地模拟上游 fixtures。
