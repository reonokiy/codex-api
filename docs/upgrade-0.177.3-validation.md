# Codex 0.177.3 upgrade validation

核验日期：2026-12-12。由 0.177.1 升级至当日最新的官方稳定版
[rust-v0.177.3](https://github.com/openai/codex/releases/tag/rust-v0.177.3)，
固定提交 `58a34cdec07973026e933ce8ee6d436df11d22b9`。

## 改动

更新所有 Codex 依赖、`Cargo.lock`、运行时版本常量与当前版本文档。
共享 registry 依赖和补丁 fork 与 0.177.3 上游锁文件完全一致，无额外漂移；Rust 工具链仍为 1.99.1。
官方 CLI、bwrap 和 Code Mode host 的下载地址与 SHA-256 均已更新并实测校验。

0.177.1 到 0.177.3 的上游变更主要为向内置模型目录、Bedrock 和 Vertex AI 加入
`gpt-6.3-astra`（并设为内置默认模型）以及 Windows CI 脚本调整。
上游 `codex-api` 源码、`core/src/context/base_instructions.rs` 和网关调用的 API 均未变更，
vendored `codex-api` 清单同步版本号与依赖提交，`vendor/raw-transport.patch` 与
`src/lite_instructions.rs` 无需改动。

## 验证

- `cargo fmt --all -- --check`：通过。
- `cargo check --workspace --all-targets --locked`：通过。
- `cargo clippy --workspace --all-targets --locked -- -D warnings`：通过。
- `python3 scripts/fetch-codex-baseline.py`：官方版本及三个发布资源校验通过。
- `python3 scripts/verify-codex-source.py`：通过。
- `uv sync --locked --group live`：通过。
- `cargo test --workspace --locked`：375 passed，0 failed，12 ignored。
- `cargo test --locked --test gateway actual_ -- --ignored`：5 passed。
- `cargo test --locked --test source_audit -- --ignored`：1 passed。
- `docker build -t codex-api:upgrade-0.177.3 .`：通过。
- `python3 scripts/smoke-container.py codex-api:upgrade-0.177.3`：通过。
  镜像大小 104.4 MiB；启动、健康检查中的版本与提交、鉴权、模型目录、工具和受限路由均通过。

源码审计确认 72 个 Codex git 包、943 个共享 registry 包、51 个未修改源码文件、
7 个原样上游集成测试。仍仅修改六个上游文件，另加 `raw.rs` 和网关集成测试；
SSE parser 与 0.177.3 上游一致。

凭据相关 live 测试未运行；客户端测试使用本地模拟上游，容器使用模拟凭据。
镜像仅在本机构建，未发布或部署。
