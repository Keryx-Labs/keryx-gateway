# Keryx Gateway and ElizaOS

The demo makes one text call through ElizaOS's published OpenAI plugin. The Rust gateway accepts the OpenAI Chat Completions format, prepares and signs the sealed request with the shared H18 wallet, submits it through the public explorer API, and polls it until the encrypted answer opens. Set `KERYX_AGENT_RPC_URL` to submit and read blocks through a trusted node instead, or `KERYX_API_URL` to go through a Keryx relay.

## Run the gateway

Use the testnet-10 network with an H18 chat provider on it. No node is needed: the gateway uses `https://testnet.keryx-labs.com` (or `https://keryx-labs.com` on mainnet). The explorer API gives no response transaction ID, so `keryx.response_transaction_id` is `null` in this mode. Run these PowerShell commands from the repository root.

```powershell
$env:KERYX_NETWORK = 'testnet-10'
$env:KERYX_AGENT_DATA_DIR = Join-Path (Get-Location) 'keryx-wallet-gateway-testnet-10'
cargo run --locked --manifest-path agent/Cargo.toml --bin keryx-agent -- init
```

Fund the returned demo wallet address with testnet KRX. The wallet needs enough spendable funds for the request plus the change output described in the [gateway quick start](../../README.md#quick-start-with-the-gateway). Set a private gateway token and the maximum cost in sompi. This example allows up to 1.8 KRX per request, the minimum cost of tier 2.

```powershell
$env:KERYX_GATEWAY_API_KEY = 'replace-with-your-private-demo-token'
$env:KERYX_GATEWAY_MAX_COST_SOMPI = '180000000'
cargo run --locked --manifest-path agent/Cargo.toml --bin keryx-gateway
```

The gateway defaults to `127.0.0.1:8788` and holds the demo wallet's local lock for its lifetime. Set `KERYX_GATEWAY_ADDR` to choose a different listen address. `KERYX_GATEWAY_WAIT_SECONDS` controls the wait for an answer and defaults to 120 seconds. `KERYX_GATEWAY_DAILY_LIMIT_SOMPI` caps the total spent per UTC day.

Every chat prompt starts with the current UTC date. `KERYX_GATEWAY_WEB` adds web search results: `off` (default), `auto` (messages that need current information) or `on` (every message). A request with `web_search_options` always searches, and is refused with `503 web_search_unavailable`, before anything is paid, when the search returns no results. The search query goes in clear to `KERYX_GATEWAY_WEB_ENDPOINT` (default `https://keryx-labs.com/web/search`); the prompt stays sealed. Sources come back in `message.annotations` (`url_citation`) and `keryx.web_sources`.

Tool calling follows the OpenAI format: `tools`, `tool_choice` (`auto`, `none`, `required` or a named function), `parallel_tool_calls`, assistant `tool_calls` and `tool` messages, and the older `functions` / `function_call`. The model is asked to reply with a JSON tool call; the gateway returns it as `tool_calls` with `finish_reason: "tool_calls"`. An answer that names an unknown tool or is not valid JSON comes back as plain text.

## Run the ElizaOS demo

In another terminal, set `OPENAI_API_KEY` to the gateway token. The included script uses the published ElizaOS model plugin at version 2.0.5.

```powershell
$env:OPENAI_BASE_URL = 'http://127.0.0.1:8788/v1'
$env:OPENAI_API_KEY = 'replace-with-your-private-demo-token'
$env:OPENAI_SMALL_MODEL = 'keryx-t2'
Set-Location examples/elizaos
npm ci --ignore-scripts
npm run demo -- 'Explain what a Keryx inference receipt shows.'
```

The script prints the assistant's text and the Keryx request transaction ID. For an interrupted call, set `KERYX_DEMO_REQUEST_KEY` to the key printed by the script and rerun the same prompt and model. The same key and request reuse the signed transaction, including after a gateway restart.

## HTTP surface

| Route | Behavior |
| --- | --- |
| `GET /v1/models` | Lists the active H18 chat tiers as `keryx-t2` through `keryx-t7` with their costs and provider counts |
| `POST /v1/chat/completions` | Accepts a model and text messages and returns one assistant reply after confirmation |
| `POST /v1/decide` | Accepts a typed decision for `keryx-t0` or `keryx-t1` and returns the selected option with a probability per option |

All routes use a bearer token. Chat uses `max_tokens` or `max_completion_tokens`, defaults to 256, and preserves text message order. The miner controls sampling. The response includes a `keryx` receipt with the network, model ID, cost, request and response transaction IDs, and accepting block.

A decision has a `type` (`choice`, `score` or `yes_no`), a `state`, optional `instructions` and `options` (`key` and `description`). `model` defaults to `keryx-t1`. A `choice` option needs a key, a `score` option a description; `yes_no` options default to `false` then `true`. The response holds `selected` and `options`, each with its `index`, `key`, `description`, `score` and `probability` (softmax of the scores), and the `keryx` receipt.

```json
{"type": "choice", "state": "BTC fell 4% in an hour.", "instructions": "Pick the action.",
 "options": [{"key": "hold"}, {"key": "sell", "description": "Close the position"}]}
```

Pass an `Idempotency-Key` header to reuse the same signed transaction if a request is interrupted. When the wait expires, the gateway returns `keryx_request_pending` with the transaction ID and retry key in the response headers. A new key prepares a new paid request.

The local smoke test calls the real ElizaOS plugin over HTTP with synthetic inference. A separate local test verifies signing, decryption, and transaction reuse after a restart against a simulated node and relay. Funded network validation is pending.
