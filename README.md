# Keryx Gateway

Keryx Gateway lets AI agents use the open models served by Keryx miners. Every answer is a paid request on the Keryx network: the prompt travels sealed to the miners, and the reply comes back with an on-chain receipt.

The repository holds three programs.

| Program | What it is for | Who holds the wallet |
| --- | --- | --- |
| `keryx-gateway` | An OpenAI-compatible HTTP API: chat, tool calling and typed decisions. Run it on your own machine, or host it and sell its requests for USDC with x402. No Keryx node to run. | You, or the operator who sells the requests |
| `keryx-agent-api` | A hosted service for many agents: an account per agent with spending limits, an HTTP API, and a relay for signed requests. Needs a Keryx node. | The operator, or each user through a deposit only they can withdraw |
| `keryx-agent` | The wallet component behind both, and a command-line client. | You, on your machine |

Most users only need `keryx-gateway`. An agent that holds USDC rather than KRX can use a gateway that accepts [x402 payments](#pay-per-request-with-x402), with no account. Operators who want to serve many agents from one place, each with its own account and limits, run `keryx-agent-api`; see [Hosted accounts for agents](#hosted-accounts-for-agents).

## Download

Each [release](https://github.com/Keryx-Labs/keryx-gateway/releases) carries a package for Linux x86-64, Windows x64, macOS Apple silicon and macOS Intel. A package holds the three programs, this README, `MCP.md`, an nginx configuration, the client configs and `SHA256SUMS`. Check the binaries against `SHA256SUMS` before the first run.

The macOS binaries are not signed. After unpacking, clear the quarantine flag with `xattr -dr com.apple.quarantine .` from the package folder.

To build the programs yourself, see [Build from source](#build-from-source).

## Quick start with the gateway

The commands below are for Linux and macOS, run from the package folder. On Windows, use the `.exe` programs and set variables with `$env:NAME = 'value'` in PowerShell.

**1. Create the wallet and fund it.**

```bash
export KERYX_AGENT_DATA_DIR="$PWD/keryx-wallet-mainnet"
./keryx-agent init
```

`init` prints the wallet address. Send KRX to it. The wallet needs the cost of a request plus at least 0.2 KRX for the change output, which returns to the wallet. Keep the `keryx-wallet-mainnet` folder private and backed up: it holds the wallet key and the secrets that open the answers.

**2. Start the gateway.**

```bash
export KERYX_GATEWAY_API_KEY='choose-a-private-token'
export KERYX_GATEWAY_MAX_COST_SOMPI=500000000
export KERYX_GATEWAY_DAILY_LIMIT_SOMPI=5000000000
./keryx-gateway
```

One KRX is 100,000,000 sompi, so this allows 5 KRX per request and 50 KRX per UTC day. The gateway listens on `http://127.0.0.1:8788`. It reaches Keryx through the public explorer API, so no node is needed.

**3. Ask a question.**

```bash
curl http://127.0.0.1:8788/v1/chat/completions \
  -H "Authorization: Bearer choose-a-private-token" \
  -H "Content-Type: application/json" \
  -d '{"model": "keryx-t2", "messages": [{"role": "user", "content": "Explain proof-of-work in one sentence."}]}'
```

The reply follows the OpenAI Chat Completions format, with one more field, `keryx`, the receipt of the request. An answer typically arrives in 4 to 8 seconds.

Any OpenAI client works by setting its base URL to `http://127.0.0.1:8788/v1` and its API key to the gateway token.

## Models

`GET /v1/models` lists the chat models of the network, with their cost and the number of miners serving each. A higher tier is a larger model and costs more. The models below are those of the First Contact upgrade (mainnet DAA 189,350,000); the gateway follows the network and switches on its own.

| Model | Use | Route |
| --- | --- | --- |
| `keryx-t0`, `keryx-t1`, `keryx-t3` | Typed decisions | `POST /v1/decide` |
| `keryx-t2`, `keryx-t4` to `keryx-t8` | Chat and tool calling | `POST /v1/chat/completions` |

Before First Contact, only tiers 0 and 1 answer decisions, chat runs from tier 2 to tier 7, and each tier has a flat price.

### Cost of a request

From First Contact, prices are set in USD and paid in KRX at the network's rate, updated every hour. A request pays for:

- its prompt, counted in tokens, with a minimum of 1,000;
- the `max_tokens` it asks for, each counted as 6 prompt tokens, whether or not the answer uses them.

| Tier | USD per million tokens |
| --- | --- |
| 0 | 0.005 |
| 1 | 0.008 |
| 2 | 0.010 |
| 3 | 0.013 |
| 4 | 0.016 |
| 5 | 0.017 |
| 6 | 0.019 |
| 7 | 0.022 |
| 8 | 0.025 |

`cost_sompi` in `GET /v1/models` is the cost of a prompt of up to 1,000 tokens with `max_tokens` at 256. The exact cost of a request is in its receipt. The gateway counts tokens with a margin of about a fifth. The context is 64k tokens, shared by the prompt and the answer; a prompt that does not fit is refused before payment.

## Chat

`POST /v1/chat/completions` accepts a model and text messages and returns one assistant reply.

- `max_tokens` or `max_completion_tokens` sets the answer length. The default is 256 and the limit is 4096.
- `stream: true` returns the answer as server-sent events. The network delivers a complete answer, so the text arrives in one piece rather than word by word.
- Sampling is controlled by the miner. Only one choice is returned (`n` above 1 is refused).
- Every prompt starts with the current UTC date.

### Tool calling

Tool calling follows the OpenAI format: `tools`, `tool_choice` (`auto`, `none`, `required` or a named function), `parallel_tool_calls`, assistant `tool_calls` and `tool` messages, and the older `functions` and `function_call`. The model is asked to reply with a JSON tool call, and the gateway returns it as `tool_calls` with `finish_reason: "tool_calls"`. An answer that names an unknown tool, or is not valid JSON, comes back as plain text. So does a tool call quoted in the middle of an answer. An answer stopped by the token limit has `finish_reason: "length"`.

Each step of a tool loop is a separate paid request.

### Web search

`KERYX_GATEWAY_WEB` attaches web search results to the prompt: `off` (default), `auto` (only messages that need current information) or `on` (every message). A request that carries `web_search_options` always searches. Results are given to the model as untrusted text, but a model can still be misled by a page: check tool calls that follow a search. The sources come back as `url_citation` annotations and in `keryx.web_sources`.

The search query goes in clear to `KERYX_GATEWAY_WEB_ENDPOINT` (default `https://keryx-labs.com/web/search`). The query is built from the last user message, and for a short message it is the whole message: do not ask for a search on text that must stay private. Without a search, nothing leaves the machine in clear. When a request asks for a search and the search returns nothing, the gateway answers `503 web_search_unavailable` before anything is paid.

## Decisions

`POST /v1/decide` asks a decision model to pick among options and returns a probability for each one. A program can act on the result without parsing free text.

```bash
curl http://127.0.0.1:8788/v1/decide \
  -H "Authorization: Bearer choose-a-private-token" \
  -H "Content-Type: application/json" \
  -d '{"model": "keryx-t1", "type": "choice",
       "state": "The server disk is 97% full and writes are failing.",
       "options": [{"key": "wait", "description": "do nothing"},
                   {"key": "cleanup", "description": "free disk space now"},
                   {"key": "reboot", "description": "reboot the server"}]}'
```

| Field | Required | Values |
| --- | --- | --- |
| `type` | yes | `yes_no`, `choice` or `score` |
| `state` | yes | The situation to judge |
| `instructions` | no | How to decide |
| `options` | for `choice` and `score` | A list of `key` and `description`. A `choice` option needs a key, a `score` option a description. `yes_no` defaults to `false` then `true`. |
| `model` | no | `keryx-t0`, `keryx-t1` (default) or, from First Contact, `keryx-t3` |

The response holds `selected` and `options`, each with its `index`, `key`, `description`, `score` and `probability`, and the `keryx` receipt.

## The receipt

Every successful answer carries a `keryx` object.

| Field | Meaning |
| --- | --- |
| `network` | `mainnet` or `testnet-10` |
| `model_id` | Hash of the model that answered |
| `request_transaction_id` | The sealed request on Keryx |
| `response_transaction_id` | The miners' answer. `null` when the gateway reads through the explorer API, which does not provide it. |
| `accepting_block` | The block that accepted the answer |
| `cost_sompi` | What the request cost |

## What you trust

- **The explorer API, by default.** With no node configured, the gateway learns from the explorer API which miners serve a model and seals the prompt to the keys it lists, then reads the answers from it. A compromised API could add a key of its own, read the prompts and supply answers. Set `KERYX_AGENT_RPC_URL` to a Keryx node you run to remove that trust.
- **The miners of the tier.** The prompt is sealed to the miners serving the model, so each of them can read it. The gateway returns the first answer that opens and has the right form; it does not compare the miners' answers or check their signatures. A decision an agent acts on is therefore one miner's answer.
- **This machine.** The wallet key and, for at least 48 hours, each request with the secret that opens its answers, are files in the wallet folder.

## Spending protection and retries

- **Per-request cap.** A request that costs more than `KERYX_GATEWAY_MAX_COST_SOMPI` is refused with `402 spending_limit`, before anything is signed.
- **Daily cap.** Once `KERYX_GATEWAY_DAILY_LIMIT_SOMPI` would be exceeded for the UTC day, requests are refused with `429 daily_limit_reached`.
- **Refused before payment.** A wrong token, an unknown model, a malformed request or a cap that would be exceeded costs nothing.
- **No double payment.** Send an `Idempotency-Key` header with each request. If the answer is late, the gateway returns `504 keryx_request_pending` with the request transaction ID; repeating the same request with the same key returns the saved answer without paying again, including after a gateway restart. The same key with a different request is refused with `409 idempotency_conflict`. A retry without the key is a new paid request. A new request the network refuses is set aside: its inputs are free again, and its cost stays counted for the day. When Keryx pauses requests, the gateway answers `503 keryx_requests_paused`: nothing is spent, and the same key can be used again later. Saved requests and answers are kept for at least 48 hours, then removed the next time a request is signed.

The gateway handles the requests of one agent. It prepares one request at a time from its wallet; calls sent at the same moment can be refused with `429 gateway_busy` or `422 preparation_failed`, and can be sent again.

## Pay per request with x402

A gateway can also sell its requests to agents that hold no KRX. With x402 enabled, a request sent without the API key is answered with `402 Payment Required` and the price in USDC, on Base and on Solana. The agent signs a USDC payment and sends the request again with it; any x402 client library does this on its own. The gateway checks the payment, pays the Keryx request from its own wallet, and collects the USDC only once the answer is ready: a request that fails is never charged. An agent that disconnects after sending its request is still charged once the answer is ready, and gets that answer by retrying. Retrying with the same payment returns the same answer and is not charged twice. The operator's API key keeps working without payment.

If the connection drops, an agent may not know whether it paid, and its x402 client signs a new payment when it tries again. To make that retry safe, the gateway supports the x402 [`payment-identifier`](https://docs.x402.org/extensions/payment-identifier) extension: the agent picks one identifier per request and sends it with every attempt. The same identifier from the same payer returns the saved answer, and the new payment is not collected. The same identifier with a different request is refused with `409 idempotency_conflict`. Identifiers are kept for 48 hours. Without one, a retry signed as a new payment is a new purchase.

Payments are verified and settled by a facilitator, [PayAI](https://facilitator.payai.network) by default, which pays the network fees and charges a small [fee per settlement](https://facilitator.payai.network/pricing), taken from credits. A receiving address starts with 1,000 free credits, worth $1 of fees. To go on after them, buy credits on [PayAI](https://merchant.payai.network/top-up) and set the API key of the account in `PAYAI_API_KEY_ID` and `PAYAI_API_KEY_SECRET`. When the credits run out, the gateway stops selling instead of answering for free. Set `KERYX_GATEWAY_X402_CONFIG` to a JSON file:

```json
{
  "pay_to": {
    "base": "0xYourBaseAddress",
    "solana": "YourSolanaAddress"
  }
}
```

| Field | Meaning |
| --- | --- |
| `pay_to` | Where USDC is received. Give `base`, `solana` or both; each given network is offered to agents. |
| `prices_usd` | Optional. A fixed price per request instead of the network's, per model, in USD: `{ "keryx-t2": "0.03" }`. No fee is added to it, and a model left out cannot be paid for. |
| `fees_usd` | Optional. The settlement fee added to a request, as `base` and `solana` amounts in USD. By default it is read every hour from the facilitator's price list. |
| `facilitator` | Optional. Another x402 facilitator URL. |
| `max_timeout_seconds` | Optional, default 300, or more when `KERYX_GATEWAY_WAIT_SECONDS` is above 180. How long a signed payment stays valid. At least the wait plus 120 seconds. |
| `rpc` | Optional. The JSON-RPC nodes used for that check, as `base` and `solana` URLs. Free public nodes by default; they limit requests, so set your own for real traffic. |
| `testnet` | Optional. `true` uses Base Sepolia and Solana devnet, for tests with free test USDC. |

Each request costs exactly its Keryx price in dollars, which depends on the model, the prompt and `max_tokens`, plus what the facilitator charges to settle the payment on the chosen network. The `402` reply gives that amount before anything is signed, and `GET /v1/models` lists what it is made of without a key. The text the gateway may add, the date and web results, is counted at its largest size. Use `KERYX_GATEWAY_MAX_COST_SOMPI` to refuse requests that cost your wallet more KRX than you accept. A refused request is not charged. The per-request cap and the daily limit still apply to every request. A conversation paid this way is limited to one byte per token of the model's context, about 64 KB, so that it can never be too long for the miners once the gateway has paid for it. The daily limit is required with x402, and shared with the operator's own requests: a payment can turn out to be uncollectable after the Keryx request is paid, and this limit caps what such requests can cost. A payer with three uncollected answers in a day is refused.

If the facilitator does not say clearly whether it collected a payment, the gateway looks the payment up on Base or Solana. It collects another payment for the same request only once the first is known to be lost. Until then it answers `502 settlement_unconfirmed`, and the agent can retry.

## Gateway settings

| Variable | Default and usage |
| --- | --- |
| `KERYX_GATEWAY_API_KEY` | Required. The bearer token clients must send. |
| `KERYX_GATEWAY_MAX_COST_SOMPI` | Required. The most one request may cost. |
| `KERYX_GATEWAY_DAILY_LIMIT_SOMPI` | No limit; required with x402. The most the gateway may spend per UTC day. |
| `KERYX_AGENT_DATA_DIR` | `keryx-wallet-<network>`. The wallet folder. |
| `KERYX_NETWORK` | `mainnet`. Set it to `testnet-10` for testnet. |
| `KERYX_GATEWAY_ADDR` | `127.0.0.1:8788`. The listen address. |
| `KERYX_GATEWAY_WAIT_SECONDS` | `120`. How long to wait for an answer, from 3 to 600. |
| `KERYX_GATEWAY_WEB` | `off`. `auto` or `on` to attach web search results. |
| `KERYX_GATEWAY_WEB_ENDPOINT` | `https://keryx-labs.com/web/search`. |
| `KERYX_GATEWAY_X402_CONFIG` | Unset. A JSON file that enables payment per request with x402; see above. |
| `KERYX_EXPLORER_URL` | `https://keryx-labs.com` on mainnet, `https://testnet.keryx-labs.com` on testnet-10. |
| `KERYX_AGENT_RPC_URL` | Unset. Set it to reach Keryx through your own node instead of the explorer API. |
| `KERYX_API_URL` | Unset. Set it to submit through a Keryx relay (`keryx-agent-api`). Not available from First Contact yet. |

The gateway listens on the local interface only. To reach it from another machine, put it behind an HTTPS reverse proxy and keep the token private. A proxy that serves it under a path, such as `/x402`, should send that path in `X-Forwarded-Prefix`, so that x402 clients get the right address.

## Agent frameworks

These frameworks have been run against the gateway on mainnet. Each links to a short example in [examples/](examples/README.md).

| Framework | Example |
| --- | --- |
| OpenClaw | `examples/openclaw/openclaw.json5` |
| OpenAI Agents SDK | `examples/openai-agents/agent.py`, and `agent_tool.py` for a tool loop |
| LangGraph | `examples/langgraph/agent.py` |
| CrewAI | `examples/crewai/crew.py` |
| Mastra | `examples/mastra/agent.mjs` |
| ElizaOS | [examples/elizaos](examples/elizaos/README.md), or the [plugin that needs no gateway](plugins/elizaos/README.md) |

The examples disable client retries, because a retry without the same `Idempotency-Key` pays for a new request.

## Hosted accounts for agents

`keryx-agent-api` gives each agent an account with an API key and spending limits per request and per day. An account is paid either from a wallet the operator holds, or from a KRX deposit that only its owner can withdraw: the service can spend it on inference requests only. Each request is charged its exact price at the current KRX rate.

The agent submits a request with `POST /v1/agent/requests` (a `request_key` that makes retries safe, the `tier`, a spending cap `max_cost_sompi`, and a `prompt` or a `decision`), then reads the answer with `GET /v1/agent/requests/{request_id}`. `GET /v1/account` shows the deposit, its balance and the limits. [MCP.md](MCP.md) describes the HTTP API in full, the same tools over MCP, and how to run the service.

## Run the hosted service

This part is for operators of `keryx-agent-api`.

The server needs a synced Keryx node running `v1.7.0-PoM` with `--utxoindex`, listening for JSON wRPC on `127.0.0.1:24110` (add `--rpclisten-json=127.0.0.1:24110` to the node's command if needed). It listens for HTTP on `127.0.0.1:8787`.

```bash
KERYX_TRUST_PROXY=1 ./keryx-agent-api
curl http://127.0.0.1:8787/v1/models
```

| Variable | Default and usage |
| --- | --- |
| `KERYX_NETWORK` | `mainnet`. Set it to `testnet-10` for testnet. |
| `KERYX_RPC_URL` | `ws://127.0.0.1:24110` on mainnet and `ws://127.0.0.1:24210` on testnet-10. Use the JSON wRPC port. |
| `KERYX_API_PORT` | `8787`. Update `nginx.conf` if you change this port. |
| `KERYX_API_DATA_DIR` | `keryx-relay-mainnet` or `keryx-relay-testnet-10`. Holds request tracking, accounts and their wallets. |
| `KERYX_DEPOSIT_SIGNUP` | `0`. Set it to `1` to let anyone open a deposit account online (`POST /v1/deposits`). |
| `KERYX_TRUST_PROXY` | `0`. Set it to `1` behind the supplied `nginx.conf` so the server rate-limits by the client IP that nginx reports. Leave it at `0` when clients reach the server directly. |

### Publish the service over HTTPS

Point a domain to the host, install nginx and certbot, allow inbound TCP on ports 80 and 443, and keep the node's wRPC listeners on the local interface. Copy the supplied `nginx.conf`, set your domain in `server_name`, then let certbot add the certificate and its renewal:

```bash
sudo cp nginx.conf /etc/nginx/sites-available/keryx-agent-api
sudo ln -s /etc/nginx/sites-available/keryx-agent-api /etc/nginx/sites-enabled/
sudo nginx -t && sudo systemctl reload nginx
sudo certbot --nginx -d api.example.org
```

From another connection, check `https://api.example.org/healthz` and `https://api.example.org/v1/models`. For continuous operation, run the server as a host service. To create accounts, follow [MCP.md](MCP.md#set-up-the-hosted-service).

### Native API

Besides hosted accounts, the server relays requests that the caller has signed itself. The wallet stays on the caller's machine.

| Route | Purpose |
| --- | --- |
| `GET /v1/models` | List models, eligible miners and the minimum cost in sompi |
| `POST /v1/requests` | Submit an encrypted, signed Keryx `AiRequest` transaction |
| `GET /v1/requests/{transaction_id}` | Get the request status and the encrypted Keryx responses |
| `GET /openapi.json` | The OpenAPI specification |

`keryx-agent` is the supplied client for this API:

```bash
export KERYX_API_URL=https://api.example.org
./keryx-agent init
printf '%s\n' 'Explain the role of Proof-of-Model in two sentences.' > prompt.txt
./keryx-agent prepare 2 prompt.txt 180000000 128
./keryx-agent submit TRANSACTION_ID
./keryx-agent result TRANSACTION_ID
```

`prepare` takes the tier, the prompt file, the maximum cost in sompi and the token limit. It encrypts, signs and saves the transaction locally, and prints its ID. `submit` broadcasts it and `result` shows the decrypted answer once available. If a submission's outcome is uncertain, run `submit` again with the same transaction ID: the signed transaction is reused.

For a decision, save a `decision` object ([example](MCP.md#decisions)) to `decision.json` and run `keryx-agent prepare-decision 0 decision.json 80000000`, then the same `submit` and `result`. `keryx-agent export TRANSACTION_ID` prints the JSON that an HTTP integration can POST to `/v1/requests`.

| Client variable | Default and usage |
| --- | --- |
| `KERYX_NETWORK` | `mainnet`. Use the same network as the server. |
| `KERYX_API_URL` | `http://127.0.0.1:8787`. Use the public HTTPS URL for a remote server. |
| `KERYX_AGENT_RPC_URL` | `ws://127.0.0.1:23110` on mainnet and `ws://127.0.0.1:23210` on testnet-10 with Borsh. |
| `KERYX_AGENT_RPC_ENCODING` | `borsh`. Set it to `json` for a JSON wRPC listener. |
| `KERYX_AGENT_DATA_DIR` | `keryx-wallet-<network>`. |

### Request tracking and limits

HTTP `202` means the server processed the submission. `broadcast_unconfirmed` means the node may have received the transaction, `submitted` that the node saw it. `confirmed` and `answered` use the virtual chain and a ten-confirmation threshold.

The server tracks up to 4,096 requests: an accepted request for 48 hours, an unconfirmed submission for one hour. Wait at least three seconds between result checks. Requests are rate-limited by IP address; the server returns `429` or `503` when a limit is reached.

## Build from source

Install Go 1.26 or later, Rust 1.96 or later and a C compiler.

On Linux x86-64, run `sh ./build-linux.sh` from the repository root. The three programs are built into `bin/linux-amd64/`.

On Windows x64, install the Visual Studio C++ Build Tools and run these commands in PowerShell from the repository root.

```powershell
New-Item -ItemType Directory -Force -Path bin/windows-amd64 | Out-Null
Push-Location relay
go build -mod=readonly -trimpath -o ../bin/windows-amd64/keryx-agent-api.exe .
Pop-Location
cargo build --locked --release --manifest-path agent/Cargo.toml
Copy-Item agent/target/release/keryx-agent.exe bin/windows-amd64/
Copy-Item agent/target/release/keryx-gateway.exe bin/windows-amd64/
```

The Rust programs use the Keryx `v1.7.0-PoM` libraries and download their dependencies from GitHub and crates.io.

### Tests

```text
cd relay
go test -mod=readonly ./...

cd agent
cargo test --locked
```

The automated tests use synthetic requests, answers and node replies. Each framework example can also be run against a synthetic gateway; see [examples/README.md](examples/README.md#tests).

## Repository layout

| Path | Content |
| --- | --- |
| `agent/` | Rust source of `keryx-gateway` and `keryx-agent` |
| `relay/` | Go source of `keryx-agent-api` and its OpenAPI specification |
| `examples/` | Agent framework examples |
| `plugins/elizaos/` | ElizaOS plugin that pays Keryx requests from the agent's own wallet |
| `configs/` | MCP client configuration examples |
| `nginx.conf` | HTTPS reverse proxy configuration |

## References

- [Keryx inference protocol and encryption](https://keryx-labs.com/whitepaper)
- [Keryx node release used as the protocol reference](https://github.com/Keryx-Labs/keryx-node/releases/tag/v1.7.0-PoM)
