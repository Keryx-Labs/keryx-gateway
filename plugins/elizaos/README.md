# @keryx/plugin-keryx

ElizaOS plugin that serves the agent's text models from Keryx miners. Each call is a sealed Keryx request, signed with the agent's own key and paid in KRX from its own wallet; nothing else holds the funds. No node or gateway is needed: the plugin reads the network and broadcasts through the public explorer API.

## Settings

| Variable | Default | Purpose |
| --- | --- | --- |
| `KERYX_PRIVATE_KEY` | | Wallet key, 32 bytes of hex (or `KERYX_MNEMONIC`) |
| `KERYX_MNEMONIC` | | Wallet seed phrase, first account |
| `KERYX_NETWORK` | `mainnet` | `mainnet` or `testnet-10` |
| `KERYX_API_URL` | `https://keryx-labs.com` | Explorer API (`https://testnet.keryx-labs.com` on testnet) |
| `KERYX_SMALL_TIER` | `2` | Chat tier of the small, medium and planner models |
| `KERYX_LARGE_TIER` | `6` | Chat tier of the large models |
| `KERYX_MAX_COST_SOMPI` | `400000000` | Highest cost of one request (4 KRX) |
| `KERYX_DAILY_LIMIT_SOMPI` | none | Highest total per UTC day, counted by this process |
| `KERYX_TIMEOUT_SECONDS` | `180` | Wait for an answer |

Fund the wallet's address with KRX before the first call. The plugin follows the network: from the First Contact upgrade (mainnet DAA 189,350,000) it uses the new models, and a request costs more with a longer prompt or a higher `maxTokens`.

## Use

```ts
import { keryxPlugin } from "@keryx/plugin-keryx";
// character.plugins: ["@keryx/plugin-keryx"], or runtime.registerPlugin(keryxPlugin)
```

Keryx has no embedding model: keep a local embedding plugin for the agent's memory.

### Decisions

Tiers 0 (Kev-4B), 1 (GLiDE-9B) and, from First Contact, 3 (Cerno-27B) answer typed decisions with a probability per option:

```ts
import { keryxClient } from "@keryx/plugin-keryx";

const outcome = await keryxClient(runtime).decide(1, {
  kind: "choice",
  state: "BTC fell 4% in an hour.",
  instructions: "Pick the action.",
  options: [{ key: "hold", description: "" }, { key: "sell", description: "Close the position" }],
});
// outcome.selected: { index, key, description, probability }; outcome.receipt.requestTransactionId
```

`kind` is `choice`, `score` or `yesno` (options default to `false`, `true`).

## Notes

- A call that times out stays paid; its request transaction is in the error message.
- Requests are refused before payment when they contain sexual content involving minors.
- Every receipt carries the request transaction ID, the responding miner and the block, checkable on the explorer.

## Development

```sh
npm install && npm run build
```

`scripts/smoke.mjs` runs the plugin in an ElizaOS runtime. The gateway's test `elizaos_plugin_pays_seals_and_opens_requests` serves a synthetic explorer API that checks every signature with the node's consensus code and answers as a miner:

```sh
cd ../../agent
KERYX_PLUGIN_SMOKE_SCRIPT=$PWD/../plugins/elizaos/scripts/smoke.mjs cargo test elizaos_plugin -- --ignored
```

`src/vendor` holds copies of the site's `src/app/lib` files; keep them in sync with the site.
