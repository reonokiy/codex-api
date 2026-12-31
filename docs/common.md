# Common rules

See [header handling](headers.md) for the shared client-header cleanup and
per-route credential rules.

Send `Authorization: Bearer <CODEX_GATEWAY_API_KEY>` to subscription adapters. They use the gateway’s ChatGPT credentials upstream. Native routes that need independent credentials use `X-Codex-Gateway-Authorization: Bearer <gateway-key>` alongside upstream `Authorization`; see [native routing](native.md). `/healthz` and expiring [transfer URLs](transfers.md) do not require a gateway Bearer header. Authentication is optional only when no gateway key is configured on loopback.

Use `Content-Type: application/json` unless an endpoint documents multipart or WebSocket transport. Use HTTPS/WSS outside a trusted local connection.

| Limit | Default |
| --- | --- |
| Request body / WebSocket message and frame | 64 MiB; `--max-request-bytes` |
| Decoded native zstd request | Same as `--max-request-bytes` |
| Buffered tool response / HTTP Responses event stream | 64 MiB |
| Upstream model catalog | 16 MiB |
| Concurrent generation/native requests or WebSocket connections | 4; `--max-concurrency` |
| Request deadline / streaming idle timeout | 300 seconds; `--timeout-seconds` |

Set `CODEX_GATEWAY_MAX_REQUEST_BYTES` or `--max-request-bytes` to a positive
byte count (the CLI flag takes precedence). For example, `67108864` allows
64 MiB HTTP bodies, decoded zstd bodies, and WebSocket messages/frames.
Multipart overhead counts toward the HTTP limit. Restart to apply changes.
The upstream model catalog and buffered response limits are independent;
upstream service limits still apply.

Models and health checks do not occupy generation slots. Images, standalone search, uploads and native routes share slots with Responses. Signed transfers have separate limits. WebSocket slots last for the connection lifetime.

## Startup login

A gateway needs one login: Codex (`auth.json`) or
[Sign in with ChatGPT](siwc.md) (`siwc.json`). With either in `CODEX_HOME` it
starts and asks for nothing. With neither, it offers both in its logs at once,
and the first one completed starts it.

For Codex it uses the pinned Codex library's device code flow. The login URL and
one-time code appear in container logs; no browser, shell or inbound callback is
needed in the container. Enable device code login in your ChatGPT security settings
or workspace permissions first; see [OpenAI's authentication guide](https://developers.openai.com/codex/auth).

A device code lasts 10 minutes; the gateway then prints a new one. If the Codex
flow fails, for example because device code login is not enabled, the gateway
logs why and asks for a new code a minute later; Sign in with ChatGPT stays
available meanwhile.

While it waits, the gateway serves only the
[Sign in with ChatGPT callback](siwc.md#in-the-gateway) and answers 503 to
everything else, `/healthz` included. In Kubernetes, give a startup probe enough
time for someone to sign in, so liveness checks do not interrupt. Read the
instructions with `kubectl logs -f deployment/codex-api -n codex-api`.

Mount a writable PVC at `/data` and allow UID/GID `65532:65532` to write there.
The default file credential store saves `/data/auth.json`; explicitly configured
Codex credential stores and authentication restrictions remain respected.
Existing credentials are reused, and an existing invalid file is not replaced
automatically. Run one replica with the `Recreate` update strategy.

Token refresh uses Codex's `AuthManager`, including proactive checks when
credentials are requested, authentication-error recovery, and persistence of
refreshed tokens. Revoked or expired refresh tokens require a new login.

## Errors

Gateway errors use this shape; `message` describes the failure:

```json
{"error":{"type":"invalid_request_error","code":"invalid_request_error","message":"...","param":null}}
```

| Status | Meaning |
| --- | --- |
| 400 | Invalid or unsupported request |
| 401 | Missing/wrong gateway key or unavailable subscription credentials |
| 403 | Endpoint disabled by [restricted-api mode](restricted-api.md) |
| 404 | Unknown endpoint |
| 413 | Request size limit exceeded; some JSON extractor failures use 400 |
| 415 | Unsupported media type or native content encoding |
| 429 | All generation slots occupied (`gateway_busy`), or upstream rate limit |
| 502 | Upstream transport, parsing or incomplete-stream failure |
| 504 | Gateway deadline exceeded |

Upstream HTTP failures preserve their status and body, which may be non-JSON, plus headers such as `Retry-After`; transparent native routes preserve all end-to-end headers. Once SSE or WebSocket starts, failures are conveyed as events or connection closure; HTTP 200 alone does not mean generation succeeded.

Public adapters reject unsupported parameters instead of silently pretending to implement them. Native Responses preserves unknown protocol fields; native images/search use the pinned Codex types. Compatibility targets Codex **0.180.0**, not every OpenAI service or future Codex release.
