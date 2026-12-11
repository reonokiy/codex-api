# Codex 0.177.1 upgrade validation

核验日期：2026-12-11。由 0.171.0 升级至当日最新的官方稳定版
[rust-v0.177.1](https://github.com/openai/codex/releases/tag/rust-v0.177.1)，
固定提交 `68bee04c62461278e97c4b88a9b04770aaa8539b`。

## 改动

更新所有 Codex 依赖、Cargo.lock、运行时版本与当前版本文档。
共享 registry 依赖按上游 Cargo.lock 对齐；crossterm、tokio-tungstenite 和
tungstenite patch 同步到上游新 revision。Rust 工具链仍为 1.99.1。
官方 CLI、bwrap 和 Code Mode host 的下载地址与 SHA-256 均已更新并实测校验。

刷新 vendored codex-api 源码和上游集成测试，迁移并重新生成 raw-transport.patch。
上游移除了 Realtime 会话配置中的 voice 字段，补丁随之删除显式语音参数，
网关扩展测试不再设置语音；客户端自带的 Realtime 会话仍原样转发 voice。
vendored crate 补充上游新增的测试依赖 log 和 tracing-subscriber。

网关适配三处上游 API 变化：
- Responses 请求选项新增 `tool_results`，网关传空列表，与上游默认行为一致。
- 模型的 `instructions_template` 改为缓存字符串类型，读取方式随之调整，内容不变。
- 上游删除了 `HttpClientFactory::has_chatgpt_cookies`。网关从不配置额外的 ChatGPT
  cookie，该值恒为 false，因此从音频调试日志中移除这一字段。

`core/context/base_instructions.rs` 在两个版本间未变，lite 指令改写仍与上游一致。

## 验证

- `cargo fmt --all -- --check`：通过。
- `cargo clippy --workspace --all-targets --locked -- -D warnings`：通过。
- `python3 scripts/fetch-codex-baseline.py`：官方版本及三个发布资源校验通过。
- `python3 scripts/verify-codex-source.py`：通过。
- `cargo test --workspace --locked`：全部通过。
- `cargo test --locked --test gateway actual_ -- --ignored`：5 passed。
- `cargo test --locked --test source_audit -- --ignored`：1 passed。

源码审计确认 72 个 Codex git 包、943 个共享 registry 包、51 个未修改源码文件、
7 个原样上游集成测试。仍仅修改六个上游文件，另加 raw.rs 和网关集成测试；
SSE parser 与 0.177.1 上游一致。

本机无 Docker，镜像构建与容器冒烟测试由 CI 在 amd64 和 arm64 上完成。
凭据相关 live 测试未运行；客户端测试使用本地模拟上游。
