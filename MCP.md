# Connect AI assistants to Keryx

Set up your assistant with the hosted service's HTTPS URL and API key. The operator runs the Keryx node and the MCP server. You can submit inference requests from Claude Code, Codex, VS Code with Copilot, Cursor, Cline, or Gemini CLI without installing a Keryx node.

Each account has a dedicated Keryx wallet managed by the operator. The hosting server handles the prompt and the response in plaintext. Requests to the Keryx network and responses from miners use the Keryx protocol's encryption. The service pays for requests with KRX deposited into the account's wallet. One KRX equals 100,000,000 sompi.

## Configure your MCP client

Ask the operator for your API key and the HTTPS URL ending in `/mcp`. Set `KERYX_API_KEY` in your environment when the client configuration references it. The Cline example uses a placeholder for the key in the client's local settings. Replace `https://api.example.org/mcp` with the service URL and merge the example with your existing settings.

| Client | Example configuration | Where to add it |
| --- | --- | --- |
| Claude Code | `configs/claude-code.json` | Project `.mcp.json` or `claude mcp add` |
| Codex CLI and editor extension | `configs/codex.toml` | `~/.codex/config.toml` |
| GitHub Copilot CLI | `configs/copilot.json` | `~/.copilot/mcp-config.json` or project `.mcp.json` |
| VS Code with Copilot | `configs/vscode.json` | `.vscode/mcp.json` |
| Cursor | `configs/cursor.json` | `~/.cursor/mcp.json` or project `.cursor/mcp.json` |
| Cline | `configs/cline.json` | Remote servers tab in Cline's MCP settings |
| Gemini CLI | `configs/gemini.json` | `~/.gemini/settings.json` |

## Submit an inference request

Ask your assistant “List the available Keryx models and their costs.” It calls `keryx_models`. Then ask “Show my Keryx account” to get the wallet's deposit address, network, and spending limits. Fund the wallet on the network shown in the account details.

For a first chat request, try “Use Keryx to get a second opinion on this function. Choose an available chat model, limit the response to 256 tokens, and spend at most 1.8 KRX.” The assistant calls `keryx_ask`, saves the returned request ID, and waits at least three seconds before calling `keryx_result`. The response becomes available after the network processes the request.

| Tool | Purpose |
| --- | --- |
| `keryx_models` | List models, availability, and the minimum cost in sompi |
| `keryx_account` | Get the account's deposit address, network, and spending limits |
| `keryx_ask` | Submit chat or a decision with `tier`, `request_key`, `max_cost_sompi`, and either `prompt` or `decision`. Use `model_id` from the catalog to pin the selected model. |
| `keryx_result` | Get the status and decrypted response for a request owned by the account |

If a submission times out, retry with the **same `request_key` and parameters**. The service reuses the signed transaction. A new key starts a new billable request. Reserved amounts count toward the UTC day when the request was created. A request the wallet could not prepare, for example on an unfunded wallet, releases its reservation. The wallet reserves inputs used in signed transactions to prevent concurrent reuse.

The endpoint uses MCP Streamable HTTP with JSON responses and supports protocol versions 2025-03-26, 2025-06-18, and 2025-11-25. Poll `keryx_result` for requests that take longer. Tests cover authentication, tool calls, retries, and account isolation through simulated MCP exchanges. Live validation in each client with a synced Keryx node and active miners is still pending.

### Decisions on H18

After H18 activates on the selected network, tiers 0 and 1 accept typed decisions. Use `decision` in `keryx_ask` or `POST /v1/agent/requests`. Omit `prompt` and `max_tokens`. The following example submits a two-option choice to an active tier 0 model.

```json
{
  "request_key": "review-queue-42",
  "tier": 0,
  "max_cost_sompi": 80000000,
  "decision": {
    "type": "choice",
    "state": "The report describes an intermittent display issue.",
    "instructions": "Choose the appropriate queue.",
    "options": [{ "key": "frontend" }, { "key": "infrastructure" }]
  }
}
```

Use `choice` for keyed options, `score` for levels with a description, and `yes_no` with the option keys `false` and `true` in that order. The result returns `answer.decision.selected_index`, the zero-based index of the highest score. `positions` and `scores` follow the supplied option order. Chat results still contain `answer.text`.

## Set up the hosted service

Build the API relay and the wallet component using the instructions in [README.md](README.md). On Windows x64, keep both executables together in `bin/windows-amd64`. On Linux x86-64, the build script places both binaries in `bin/linux-amd64`. The script requires Go 1.26 or later, Rust 1.96 or later, a C compiler, and network access to GitHub and the dependency registries. Run it from the repository root.

```bash
sh ./build-linux.sh
```

Use a synced Keryx node running `v1.6.9-PoM` with `--utxoindex`. The relay uses JSON wRPC and the wallet component uses Borsh wRPC by default. Keep the node's wRPC endpoints private.

| Network | JSON wRPC port | Borsh wRPC port |
| --- | --- | --- |
| Mainnet | `24110` | `23110` |
| Testnet-10 | `24210` | `23210` |

Set `KERYX_RPC_URL` for the relay and `KERYX_AGENT_RPC_URL` and `KERYX_AGENT_RPC_ENCODING` for the wallet component if you need to override the defaults.

### Create and fund an account

The examples create a mainnet account with spending limits of 3 KRX per request and 20 KRX per UTC day. The command prints the API key and public deposit address. Use lowercase letters, digits, and hyphens in the account name. Give the account holder the API key privately.

**Windows PowerShell**

```powershell
$env:KERYX_API_DATA_DIR = Join-Path $PWD 'keryx-service-mainnet'
.\bin\windows-amd64\keryx-agent-api.exe account-create user1 300000000 2000000000
$env:KERYX_TRUST_PROXY = '1'
.\bin\windows-amd64\keryx-agent-api.exe
```

**Linux**

```bash
export KERYX_API_DATA_DIR="$PWD/keryx-service-mainnet"
./bin/linux-amd64/keryx-agent-api account-create user1 300000000 2000000000
KERYX_TRUST_PROXY=1 ./bin/linux-amd64/keryx-agent-api
```

The wallet needs enough spendable KRX to cover the request cost and at least 0.2 KRX in change. The change returns to the account's wallet. The account holder can look up the deposit address with `keryx_account`. Protect and back up the service data directory so wallets and requests survive restarts and restores. The `wallets` directory contains the private keys. The file `accounts/<name>.json` contains the API key hash and spending limits. Set its `disabled` field to disable the account.

### Deposit accounts: the service never holds the funds

An account can also be paid from a deposit that stays under the user's control. The deposit address is the hash of a script with two branches:

- the **user key** withdraws the whole deposit at any time, to any address;
- the **service key** can only pay one inference request per transaction: one input, the change back to the same deposit address, the reward to the inference vault, and at most the per-request limit leaving the deposit.
- new deposits use script version 2, which needs the service float: the server refuses to open a deposit unless `KERYX_AGENT_FLOAT_KEY_FILE` is set. The version and the address are saved with each deposit, and a deposit that no longer rebuilds to its saved address is refused rather than used;
- when the operator sets a service float (`KERYX_AGENT_FLOAT_KEY_FILE`), the service key can also pay the last request of a deposit output worth exactly one request, which leaves no room for change: the float adds a second input and takes back at most what it added, and the whole output, at most the per-request limit, pays the request. A deposit of ten times the price of a request therefore pays ten requests.

The service therefore cannot move the funds anywhere else, and the user needs nobody's permission to take them back. The per-request limit is part of the script and cannot be raised later; the daily limit is enforced by the service. `keryx_account` reports `"wallet_custody": "user"` for these accounts.

A user opens the account from a wallet page, which calls `POST /v1/deposits`. The route is off unless the operator starts the server with `KERYX_DEPOSIT_SIGNUP=1`: it lets anyone create accounts, and the server is not yet hardened for that on the open internet.

```json
{
  "user_pubkey": "<32-byte x-only public key, hex>",
  "max_request_sompi": 500000000,
  "max_daily_sompi": 5000000000,
  "timestamp": 1797000000,
  "signature": "<schnorr signature, hex>"
}
```

The signature is a BIP-340 Schnorr signature by the user key over the SHA-256 of the text `KeryxDepositAuthV1|<network>|<user_pubkey>|<max_request_sompi>|<max_daily_sompi>|<timestamp>`. The timestamp must be within ten minutes of the server's time. The reply gives the account name, the API key (shown once), the deposit address, the service key and float key of that deposit, and its `script_version`; the page should rebuild the script from the two keys and the limit and check that it hashes to the returned address before funding it. Sending a newer signed request for the same key and limit replaces the API key and the daily limit; a signed request is never accepted twice.

A browser page on another origin must be listed in `KERYX_MCP_ORIGINS`. An operator can also create such an account on the server with `keryx-agent-api deposit-create NAME USER_PUBKEY MAX_REQUEST_SOMPI MAX_DAILY_SOMPI`.

What a deposit does not change: the service still reads prompts and answers in clear, and every deposit or withdrawal pays the network's minimum transaction fee. A stolen API key can spend the deposit on inference requests within the per-request and daily limits. A stolen service key is bound only by the script: one request per transaction, each within the per-request limit, with no limit on how many. Set the per-request limit to the price of the largest model you use.

### Publish the HTTPS endpoint

Configure the domain in the supplied `nginx.conf` and add the certificate as described in [README.md](README.md#publish-the-service-over-https). Share the public MCP URL, `https://YOUR_DOMAIN/mcp`, with users. For clients that send an `Origin` header, list the permitted origins in `KERYX_MCP_ORIGINS`, separated by commas. Desktop MCP clients typically omit that header.

## Hosted HTTP API

The same account can call the HTTP API with `Authorization: Bearer YOUR_API_KEY`.

| Route | Purpose |
| --- | --- |
| `GET /v1/account` | Get account information |
| `POST /v1/agent/requests` | Submit the same fields as `keryx_ask` |
| `GET /v1/agent/requests/{request_id}` | Get the result for a request owned by the account |

The server keeps a hosted request for 48 hours, and at most 4,096 of them at once across all accounts; it rejects new requests while that capacity is reached. After 48 hours a request's retry ID and its answer may no longer be available. The native relay tracks accepted requests for 48 hours.

## Client references

- [Claude Code MCP](https://code.claude.com/docs/en/mcp)
- [Codex MCP](https://developers.openai.com/codex/mcp)
- [VS Code and GitHub Copilot MCP configuration](https://code.visualstudio.com/docs/agents/reference/mcp-configuration)
- [Cursor MCP](https://cursor.com/docs/mcp)
- [Cline MCP](https://docs.cline.bot/mcp/mcp-overview)
- [Gemini CLI MCP](https://geminicli.com/docs/tools/mcp-server/)
