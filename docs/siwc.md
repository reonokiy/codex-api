# Sign in with ChatGPT

The gateway can send its data requests through
[Sign in with ChatGPT plan usage](https://developers.openai.com/siwc/token-sharing-open-source):
an OAuth login whose access token goes to `api.openai.com/v1`, instead of the
Codex login on `chatgpt.com/backend-api/codex`. Read OpenAI's
[terms](https://openai.com/policies/sign-in-with-chatgpt-terms) first; they
limit who may use a login and for what.

## Sign in

The login is stored in `CODEX_HOME/siwc.json` (`/data/siwc.json` in the image).
Restart the gateway after signing in or importing.

Interactive:

```sh
docker run -it --rm -v "$HOME/.codex:/data" --user "$(id -u):$(id -g)" \
  ghcr.io/reonokiy/codex-api:latest siwc login
```

Open the printed address in any browser. OpenAI only redirects to
`http://127.0.0.1:1455`, so on a remote gateway the final page fails to load:
copy its full address from the browser and paste it into the terminal. There is
no device code flow for Sign in with ChatGPT.

Import a login made elsewhere, either OpenAI's
[credential record](https://developers.openai.com/siwc/token-sharing-open-source/sign-in)
or the pi agent's `auth.json` after `Sign in with ChatGPT`:

```sh
docker run -i --rm -v "$HOME/.codex:/data" --user "$(id -u):$(id -g)" \
  ghcr.io/reonokiy/codex-api:latest siwc import < auth.json
```

Refresh tokens are single use: each refresh returns a replacement and the old
one stops working. After importing, let only the gateway use that login, and
remove it from where it came from. Run one gateway per `siwc.json`.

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

Apart from that, request and response bodies, `usage` (including cached and
cache-write tokens), `prompt_cache_key`, session headers and `x-codex-turn-state`
pass through as they do on the Codex login.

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
refreshed; the reason is in the gateway log. Sign in again.
