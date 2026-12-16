# Codex 0.178.0 upgrade validation

核验日期：2026-12-16。由 0.177.4 升级至官方稳定版
[rust-v0.178.0](https://github.com/openai/codex/releases/tag/rust-v0.178.0)，
固定 annotated tag object `fa33ba54c77c5b3075b8502471d26b9d95896309`
及提交 `1009efd55b938f3e7c7e04d2ca19e4e54b2d389d`。
发布于 `2026-12-15T22:13:51Z`。

## 改动

所有 Codex Git 依赖、运行时版本常量、当前版本文档及 vendored `codex-api`
版本、源码、集成测试和依赖 revision 已更新。`Cargo.lock` 中 75 个 Codex Git 包均固定到发布提交；
952 个共享 registry 包与上游 `codex-rs/Cargo.lock` 版本一致（含上游升级的 `aws-config` `1.8.13`
/ AWS SDK 与 Smithy 系列、`gix` `0.90.0` 系列及 `cfg_aliases` `0.2.2`），非上游共享依赖无漂移；
Cargo `[patch.*]` revision 与上游一致。

官方资源 SHA-256 已校验：

- CLI `codex-x86_64-unknown-linux-musl.tar.gz`：
  `0509630fd2a65c6dd96b3bb6fdd7e3922c78899b324be86748f6fc3535b8705f`
- `bwrap-x86_64-unknown-linux-musl.tar.gz`：
  `7b089460efa97f926a715208f7c48d831b6b56b48ff80c4e9a0710823947282c`
- `codex-code-mode-host-x86_64-unknown-linux-musl.tar.gz`：
  `66685c35e777bb019458795df0a1ac4865dd3e3e7c489fc703d45c2198108112`

上游 0.178.0 对 `codex-api` 的改动已同步至 `vendor/codex-api`：

- 新增 `src/engine_timing.rs` 与 `src/engine_timing_tests.rs`，公开导出
  `ResponseEngineTiming` / `ResponseEngineDurations`，在 `ResponseEvent::Completed`
  增加 `engine_timing` 字段，并在 Responses SSE 与 WebSocket 流中解析和关联引擎耗时。
- 在 `ResponsesWebsocketConnection` 增加 `uses_url_host()` 标记是否使用 URL 推导的 `Host`。
- 在 `api_bridge.rs` 中新增托管网关 `spend_limit_reached`（`GatewaySpendLimitExceeded`）
  错误映射，并开放 `rate_limits::has_rate_limit_data`。
- 从 `ImageResponse` 移除 `quality` 字段，避免上游返回未来质量等级导致反序列化失败。
- 同步上游集成测试 `tests/clients.rs`、`tests/models_integration.rs`、`tests/sse_end_to_end.rs`。

网关扩展（`src/endpoint/raw.rs`、`tests/gateway_extensions.rs` 及六个补丁文件）已针对
0.178.0 迁移并重新生成 `vendor/raw-transport.patch`（仅 `responses_websocket.rs` 与 `lib.rs`
的补丁行号偏移，`patch_sha256` 为
`c957fa518b4c4222dc1faa16f684583f204944cc817dd681f5c44b5bf1eb9f3d`）。
上游 `core/src/context/base_instructions.rs` 逻辑未变，网关 `src/` 与 `tests/` 无需额外 API
适配。Rust 工具链仍为 1.99.1，`rust-toolchain.toml`、`Cargo.toml` 的 `rust-version` 及
`Dockerfile` 基础镜像无需更新。

## 验证

- `cargo fmt --all -- --check`：通过。
- `cargo check --workspace --all-targets --locked`：通过。
- `cargo clippy --workspace --all-targets --locked -- -D warnings`：通过。
- `python3 scripts/fetch-codex-baseline.py`：通过；CLI 版本/提交及三项官方资源校验通过。
- `python3 scripts/verify-codex-source.py`：通过；75 个 Codex Git 包、952 个共享 registry
  包、53 个未修改源码文件及 7 个原样上游集成测试已核验；SSE parser 未改动上游实现。
- `uv sync --locked --group live`：通过。
- `cargo test --workspace --locked`：386 passed，0 failed，12 ignored。
- `cargo test --locked --test gateway actual_ -- --ignored`：5 passed。
- `cargo test --locked --test source_audit -- --ignored`：1 passed。

容器镜像构建与冒烟测试交给 PR 的 GitHub Actions CI 在 amd64/arm64 上执行；凭据相关 live
测试未运行。官方客户端集成测试使用本地模拟上游 fixtures。
