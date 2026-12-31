# Sign in with ChatGPT

The gateway can send its data requests through
[Sign in with ChatGPT plan usage](https://developers.openai.com/siwc/token-sharing-open-source):
an OAuth login whose access token goes to `api.openai.com/v1`, instead of the
Codex login on `chatgpt.com/backend-api/codex`. Read OpenAI's
[terms](https://openai.com/policies/sign-in-with-chatgpt-terms) first; they
limit who may use a login and for what.

## Sign in

The login is stored in `CODEX_HOME/siwc.json` (`/data/siwc.json` in the image).

### In the gateway

A gateway needs one login, either this one or the Codex one. With `siwc.json` or
`auth.json` present it starts and serves, and asks for nothing.

With neither, it asks for both at once in `docker logs -f codex-api`: the Codex
[device code](common.md#startup-login) and an address for Sign in with ChatGPT.
Complete either one and the gateway starts.

For Sign in with ChatGPT, open the address in any browser and sign in. OpenAI
only redirects to `http://127.0.0.1:1455`, so unless the gateway runs on the same
machine as the browser, the final page fails to load. Copy its full address and
send it to the gateway:

```sh
curl -H "Authorization: Bearer $CODEX_GATEWAY_API_KEY" \
  --data-raw 'http://127.0.0.1:1455/auth/callback?code=...' \
  http://127.0.0.1:8080/siwc/callback
```

The answer names the account, or says why the address did not do; the printed
address stays valid until one does. Until a login is there, `/siwc/callback` is
all the gateway serves: every other request, `/healthz` included, answers 503.

The gateway also asks, while it keeps running, when the stored Sign in with
ChatGPT login is refused for good: the refresh token was revoked, expired or used
elsewhere. It prints a new address at the first request that finds out, and
requests that need the login answer 401 until the callback arrives.

To add this login to a gateway that has a Codex login, use the command below.

### With the command

```sh
docker run -it --rm -v "$HOME/.codex:/data" --user "$(id -u):$(id -g)" \
  ghcr.io/reonokiy/codex-api:latest siwc login
```

It prints the same address; paste the callback address into the terminal. There
is no device code flow for Sign in with ChatGPT.

Import a login made elsewhere, either OpenAI's
[credential record](https://developers.openai.com/siwc/token-sharing-open-source/sign-in)
or the pi agent's `auth.json` after `Sign in with ChatGPT`:

```sh
docker run -i --rm -v "$HOME/.codex:/data" --user "$(id -u):$(id -g)" \
  ghcr.io/reonokiy/codex-api:latest siwc import < auth.json
```

A gateway that is serving Sign in with ChatGPT reads `siwc.json` for each
request, so it picks up either command's result at once. Restart one that
started without `siwc.json`, or that is still waiting for its first login.

Refresh tokens are single use: each refresh returns a replacement and the old
one stops working. After importing, let only the gateway use that login, and
remove it from where it came from. Run one gateway per `siwc.json`.

### Which account

`siwc.json` keeps the `email` and `name` from the ID token, and the gateway logs
them at startup and after signing in. A login stored without them gets them at
its next refresh, when OpenAI returns an ID token with it.

## What uses which login

With `siwc.json` present:

| Sign in with ChatGPT | Codex login (`auth.json`) |
| --- | --- |
| `/v1/responses`, `/codex/responses`, `/backend-api/codex/responses` (HTTP and WebSocket) | Usage, limits and every other account API |
| `/v1/responses/compact` and its aliases | Images, search, audio transcription |
| `/v1/models` and its aliases | Files, realtime, native proxy routes |
| | Responses requests that Sign in with ChatGPT refuses (below) |

The Codex login is optional. Without it the gateway starts on `siwc.json` alone
and the account APIs answer 401. What only the Codex login can serve (a request
Sign in with ChatGPT refuses, images, search) answers 429 `insufficient_quota`,
so that a caller with several gateways tries another. A WebSocket that sends such
a request is closed with code 1009, on which Codex repeats the turn over HTTP.
With it, use the same ChatGPT account so the usage APIs describe the account that
serves the requests.

Sign in with ChatGPT refuses some things the Codex login accepts, so a request
with any of them goes out on the Codex login:

- the hosted `image_generation` tool, declared in `tools` or in a Responses Lite
  `additional_tools` item;
- `encrypted_content` in an `agent_message` or a `function_call_output`. New
  conversations get no encrypted agent messages (below).

Codex keeps these items in the conversation history, so every later request of
that conversation goes out on the Codex login too. A WebSocket connection moves
to the Codex login at the first such request and stays there. If that request
continues a response (`previous_response_id`), which the Codex login has not
seen, the gateway answers `previous_response_not_found` and the client sends the
full history. The gateway logs each move with what caused it.

Sign in with ChatGPT also refuses some input items that it can be told another
way. Requests with these stay on Sign in with ChatGPT:

- `configuration_update` items change the reasoning effort in the middle of a
  conversation. The gateway takes them out and sends the last one's effort as the
  request's `reasoning.effort`. On a WebSocket, a frame that continues such a
  response gets the same effort;
- an `agent_message` in plain text becomes a user message that says who sent it
  to whom;
- an `image_generation_call` becomes a user message with the image.

### Multi-agent messages

Codex marks the `message` parameter of `spawn_agent`, `send_message` and
`followup_task` as `encrypted`. The API then returns that argument encrypted, and
the agent that receives the message has it in its history from then on. With
`siwc.json` present the gateway asks for plain text instead, on both logins:

- it takes the mark off. The API refuses those tools without it in the namespace
  `collaboration`, so upstream the namespace is called `subagents`, in the tools,
  in earlier calls and in Codex's note on how to address the tools;
- in the response the calls are in `collaboration` again, with an empty
  `encrypted_function_args`, which tells Codex that the message is plain text;
- a client with its own `tool_namespace` does not look at that field and sends
  the text back as `encrypted_content`. The gateway makes it `input_text`.

A conversation whose history has encrypted arguments keeps the marked tools: the
model cannot read those arguments without them. Its agents still get encrypted
messages, and so need the Codex login.

Apart from that and [what is sent](#what-is-sent), request and response bodies
and `usage` (including cached and cache-write tokens) pass through as they do on
the Codex login.

## What is sent

A request on Sign in with ChatGPT carries only what the pi agent sends too. This
covers Responses over HTTP and WebSocket, compaction and the model catalog.
Requests on the Codex login go out as described elsewhere.

- Headers: `authorization`, `session-id`, `x-client-request-id`, pi's
  `user-agent` (`pi/1.12.0 (linux; node/v24.24.0; x64)`), and the plain HTTP
  ones: `host`, `accept`, `accept-encoding`, `content-type`, `content-length`,
  `content-encoding` (the body stays zstd-compressed) and those of the WebSocket
  handshake. All others are dropped, among them `originator`, `version`,
  `thread-id`, `openai-beta`, `traceparent`, `x-codex-*`, `x-openai-*` and
  `x-stainless-*`. `x-codex-turn-state` still reaches the client, but is not sent
  back.
- Body: `client_metadata` is taken out, the `ws_request_header_*` entries of a
  WebSocket frame with it, and so is each input item's
  `internal_chat_message_metadata_passthrough`.
- Ids: the client's `session-id`, `x-client-request-id` and `prompt_cache_key`
  are not sent as they are. Each is replaced with a UUID made from the id and a
  seed by HMAC-SHA256. The same id always gives the same result, so a
  conversation keeps its cache and its session. A version 7 UUID keeps its time
  and stays version 7, anything else comes out as version 4. A session id the
  gateway makes itself is version 7, and `x-client-request-id` is the session id
  when the client sent none. An answer can name the replacement, in
  `response.prompt_cache_key`.
- Item ids: where an input item's `id` ends in a UUID, as those Codex makes do
  (`msg_…`, `at_…`, `fco_…`), the UUID is replaced the same way and the prefix
  stays. The ids OpenAI makes have no UUID and go back unchanged, as do
  `call_id` and `previous_response_id`; the upstream refuses encrypted content
  under another id.

The seed is `--siwc-seed` or `CODEX_GATEWAY_SIWC_SEED`, `0` unless set. It is no
secret. Gateways with different seeds send different ids for the same one.
Changing the seed changes every id, which costs a running conversation its cache
once.

## Differences from the Codex login

These come from the upstream:

- Usage limits use their own error codes, for example
  `subscription_sharing_usage_limit_exceeded`.
  Over HTTP the gateway answers a spent allowance with status 429, as the Codex
  login does, although the upstream reports it inside a 200 stream. A WebSocket
  receives the upstream's error frames.
- Responses carry no `x-codex-*` rate limit headers.
- Parameters such as `temperature`, `top_p`, `metadata`, `user` and
  `previous_response_id` over HTTP are rejected, so a native client that sends
  them gets that error. The public `/v1/responses` adapter does not send any of
  them upstream.

## Errors

A `401` with `Sign in with ChatGPT is unavailable` means the login could not be
refreshed; the reason is in the gateway log. If the login is refused for good,
the log also has the address to [sign in](#in-the-gateway) again.

`POST /siwc/callback` answers 409 when no sign-in is waiting and 400 when the
address does not sign in. The model catalog is read once at startup: after a
refused login it is the list bundled with Codex until a restart.
