# Agent frameworks

Each framework reaches Keryx through a running `keryx-gateway` (see [the ElizaOS example](elizaos/README.md) to start one). Set two variables before running an example:

A gateway that accepts x402 payments needs no API key: wrap the framework's HTTP client with an x402 client (for example `@x402/fetch` in Node), which pays each request in USDC when the gateway answers `402 Payment Required`. See [the README](../README.md#pay-per-request-with-x402).

```sh
export KERYX_GATEWAY_URL=http://127.0.0.1:8788/v1
export KERYX_GATEWAY_API_KEY=<the gateway's KERYX_GATEWAY_API_KEY>
```

`KERYX_MODEL` selects the chat tier (`keryx-t2` by default; `GET /v1/models` lists the active ones). Every answer is a paid Keryx request: the examples disable client retries, because a retry without the same `Idempotency-Key` pays for a new request.

| Framework | Install | Run | Tested with |
| --- | --- | --- | --- |
| OpenAI Agents SDK | `pip install openai-agents` | `python openai-agents/agent.py "your question"` | openai-agents 0.26.2 |
| LangGraph | `pip install langchain-openai langgraph` | `python langgraph/agent.py "your question"` | langgraph 1.2.25, langchain-openai 1.7.4 |
| CrewAI | `pip install crewai` | `python crewai/crew.py "your task"` | crewai 1.6.1 |
| Mastra | `npm install @mastra/core @ai-sdk/openai-compatible` | `node mastra/agent.mjs "your question"` | @mastra/core 1.87.0, @ai-sdk/openai-compatible 2.0.96 (Node 24); @mastra/core 0.24.9, @ai-sdk/openai-compatible 1.0.65 (Node 20) |
| OpenClaw | `npm install -g openclaw` | `openclaw agent exec --config openclaw/openclaw.json5 "your task"` | openclaw 2026.12.2 (Node 24) |
| ElizaOS | see [elizaos/README.md](elizaos/README.md) | | @elizaos/plugin-openai |

Notes per framework:

- **OpenAI Agents SDK** uses the Responses API by default; the gateway serves Chat Completions, so the example wraps the client in `OpenAIChatCompletionsModel`. Tracing is disabled, as it would upload traces to OpenAI.
- **CrewAI** needs `provider="openai"` with the bare model name. With `openai/keryx-t2`, CrewAI does not recognize the model and requires LiteLLM. Set `CREWAI_DISABLE_TELEMETRY=true` to keep CrewAI from sending telemetry.
- **Mastra 1.x** needs Node 22.13 or later and `@ai-sdk/openai-compatible` 2.x; Mastra 0.24 needs `@ai-sdk/openai-compatible` 1.x. The same code runs on both.
- **OpenClaw** needs Node 24.16 or later. `openclaw/openclaw.json5` declares the gateway as an `openai-completions` provider and reads `KERYX_GATEWAY_URL` and `KERYX_GATEWAY_API_KEY`. Keep `maxTokens` within the gateway's limit of 4096: OpenClaw otherwise asks for 8192 or more and the gateway refuses the request. An OpenClaw turn sends about 37 KB of system prompt and tool definitions, which the miner processes before answering: expect a longer wait than a plain chat call. `--local-model-lean` trims it to about 33 KB. `agent exec` gives the model shell and file tools inside `--cwd`; add `--config-override '{"tools":{"deny":["exec"]}}'` to keep it from running commands.

## Decisions

`decide/decide.py` calls `POST /v1/decide` with the standard library only and prints the selected option, its probability and the request transaction. A framework uses it as a tool: wrap the call in a function and give it to the agent.

## Tests

Each example runs against a synthetic gateway from the `agent` directory, where the command starts:

```sh
cd agent
KERYX_SMOKE_COMMAND="python ../examples/openai-agents/agent.py" cargo test framework_example -- --ignored
```

Set `KERYX_SMOKE_EXPECT` to the text the command must print when it differs from the synthetic chat reply (for `decide.py`: `sell (73%)`).
