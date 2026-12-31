# Codex API Gateway

A gateway that uses your ChatGPT subscription through the Codex Rust libraries.

Supports Responses, streaming, WebSocket, images, files, search and Realtime.
Built on Codex **0.180.0** and Rust **1.99.1**.

The gateway loads your account's model catalog at startup, including
`gpt-6-sol` and `gpt-6-luna` when available. Restart to refresh the catalog;
see [model discovery and fallback behavior](docs/models.md).

## Run

Start the gateway with a writable data directory:

```sh
mkdir -p "$HOME/.codex"
export CODEX_GATEWAY_API_KEY='your-gateway-key'

docker run -d --name codex-api --restart unless-stopped \
  --user "$(id -u):$(id -g)" \
  -p 127.0.0.1:8080:8080 \
  -e CODEX_GATEWAY_API_KEY \
  -v "$HOME/.codex:/data" \
  ghcr.io/reonokiy/codex-api:latest
```

With no login in `/data`, `docker logs -f codex-api` shows two ways to sign in:
a Codex device login link and code, and a
[Sign in with ChatGPT](#sign-in-with-chatgpt) link. Complete either one and the
gateway starts. Existing credentials are reused. See
[login details](docs/common.md#startup-login).

Or run from source with the same login and environment variable:

```sh
cargo run --locked --release -- --listen 127.0.0.1:8080
```

The request size limit defaults to 64 MiB. Override it with `CODEX_GATEWAY_MAX_REQUEST_BYTES=67108864`
(pass it with Docker `-e`) or add `--max-request-bytes 67108864` to the executable
arguments. See [request limits](docs/common.md).

By default, only basic inference endpoints are exposed. Account, history,
workspace, auth, file storage, Realtime and arbitrary proxy routes return 403.
To enable the full API, pass `--restricted-api` or set
`CODEX_GATEWAY_RESTRICTED_API=true`
(Docker: `-e CODEX_GATEWAY_RESTRICTED_API=true`). See the
[allowed endpoints and account API audit](docs/restricted-api.md).

## Use

Generate text with the official OpenAI Python SDK:

```sh
export CODEX_GATEWAY_API_KEY='your-gateway-key'
uv run --locked python examples/generate.py
```

The [runnable example](examples/generate.py) defaults to
`http://127.0.0.1:8080/v1` and `gpt-6-sol`. Set `OPENAI_BASE_URL` or
`OPENAI_MODEL` to change them. The actual API call is:

```python
from openai import OpenAI

client = OpenAI(base_url="http://127.0.0.1:8080/v1", api_key="your-gateway-key")
response = client.responses.create(model="gpt-6-sol", input="Hello")
print(response.output_text)
```

Use Responses instead of Chat Completions. Supported parameters and account
requirements vary by endpoint; see the [API reference](docs/index.md).

### Sign in with ChatGPT

With this login, Responses and models go through your ChatGPT plan on
`api.openai.com`, and a Codex login is only needed for usage and other account
APIs. Open the link the gateway prints, then send the address the browser ends on
to `/siwc/callback`; `siwc login` and `siwc import` also work. See
[Sign in with ChatGPT](docs/siwc.md).

### Claude Code through Magpie

Magpie converts Claude Code's Anthropic requests to this gateway's Responses API.
Use the Responses endpoint rather than Chat Completions:

```sh
magpie provider add "Nokiy Codex" id=nokiy-codex \
  responses=https://api.internal.nokiy.net/codex/v1 \
  key="$CODEX_GATEWAY_API_KEY" models=gpt-6.1-sol,gpt-6-astra,gpt-6-sol,gpt-6-luna
magpie provider test nokiy-codex gpt-6.1-sol
magpie claude nokiy-codex/gpt-6.1-sol
magpie serve
```

Keep Magpie running while Claude Code uses it. Switch models with
`magpie claude nokiy-codex/<model>` or Claude Code's `/model` picker.
Magpie's `max_output_tokens` hint is accepted but does not enforce a generation
limit; see [the request contract](docs/responses.md).

- [Connect another Codex](docs/native.md#connect-another-codex)
- [Standalone search](docs/search.md)
- [OAuth audio transcription](docs/platform.md#oauth-audio-transcription)
- [Image generation](docs/images-generations.md) and [editing](docs/images-edits.md)
- [Authentication and limits](docs/common.md)
- [OTLP usage, TTFB, TTFT, TPS and request duration](docs/usage-telemetry.md)

## Test

Complete the [one-time setup](docs/e2e.md), then run:

```sh
cargo test-all
```

This includes real subscription E2E and consumes usage.
For local Rust tests: `cargo test --workspace --locked`.
For official clients against local fixtures: `cargo setup && cargo test --locked --test gateway actual_ -- --ignored`.
For real SDK calls: `cargo e2e real_subscription_openai_sdk`; for another actual Codex CLI: `cargo e2e real_subscription_codex_cli`.
SDK cases use pytest and pytest-asyncio; Cargo manages gateway fixtures and invokes pytest.
The simplest real generation test is
[`test_generate_text`](tests/sdk/test_live.py), which calls `responses.create`
and checks the returned text. Against a gateway already running locally:

```sh
CODEX_GATEWAY_LIVE_URL=http://127.0.0.1:8080 \
  uv run --locked pytest tests/sdk/test_live.py::test_generate_text --live-sdk -v
```

This uses the `CODEX_GATEWAY_API_KEY` exported above. `cargo e2e real_subscription_openai_sdk` also includes
this test and starts the gateway automatically.
See [SDK coverage and parameter limitations](docs/sdk-compatibility.md).

Apache-2.0 · [Third-party notices](NOTICE)
