import { isBlockedMinorSexual, BLOCKED_MINOR_MESSAGE } from "./vendor/contentGuard.js";
import {
  decodeDecisionAnswer, DecisionKind, DecisionOption, encodeDecisionRequest, MAX_DECISION_OPTIONS, probabilities,
} from "./vendor/decision.js";
import { announcedTokens, isH18Active, isH19Active, lineupAt, requestPriceH19, TierModel } from "./vendor/lineup.js";
import {
  cohortSeed, compressBytes, deriveRequestSecret, hexToBytes, maxPrivatePromptLen, maxRequestPayloadLen,
  openResponseInflated, openResponseText, requestPartPayloadHex, sealRecipients, sealRequest, sealRequestInParts,
  SUBNETWORK_ID_AI_REQUEST_PART,
} from "./vendor/privateInference.js";
import { decisionTokenEstimate, tokenEstimate } from "./vendor/tokenEstimate.js";
import {
  buildInferenceTx, buildP2PKScript, buildRequestPartTx, inferenceChangeFits, scriptHexToAddress, selectInferenceUtxos,
  SUBNETWORK_ID_AI_REQUEST, Utxo,
} from "./vendor/wallet.js";
import { schnorr } from "@noble/curves/secp256k1.js";

const PRIORITY_FEE_SOMPI = 30_000_000;
const CONTEXT_TOKENS = 32_768;
const DEFAULT_TOKENS = 2_048;
const CAP_TOKENS_H19 = 4_096;
const CONTEXT_MARGIN_TOKENS = 512;
const BYTES_PER_TOKEN = 3;
const SEAL_TAG_LEN = 16;
/** A request that misses a part is cancelled within a minute. */
const PART_ATTEMPTS = 4;
const POLL_MS = 3_000;

export interface KeryxClientConfig {
  /** Explorer API base, e.g. https://keryx-labs.com */
  apiUrl: string;
  privateKeyHex: string;
  /** Highest cost of one request, in sompi. */
  maxCostSompi: number;
  /** Highest total spent per UTC day by this process, in sompi. */
  dailyLimitSompi?: number;
  timeoutMs?: number;
}

export interface KeryxReceipt {
  requestTransactionId: string;
  responder: string;
  blockHash: string;
  costSompi: number;
  model: string;
}

export interface DecisionInput {
  kind: DecisionKind;
  state: string;
  instructions?: string;
  options?: DecisionOption[];
}

export interface DecisionOutcome {
  selected: { index: number; key: string; description: string; probability: number };
  options: { index: number; key: string; description: string; score: number; probability: number }[];
  receipt: KeryxReceipt;
}

/** What a request asks of its model. */
interface Body {
  bytes: Uint8Array;
  /** Prompt tokens and answer tokens, once the model is known. */
  budget: (model: TierModel, h19: boolean) => { prompt: number; answer: number };
}

interface SealedResponse { responder_pubkey: string; body: string; block_hash: string }

/** Pays for Keryx requests from a local key through the public explorer API. */
export class KeryxClient {
  readonly address: string;
  private readonly spent = new Set<string>();
  private spending = { day: -1, sompi: 0 };

  constructor(private readonly config: KeryxClientConfig) {
    const key = hexToBytes(config.privateKeyHex);
    if (key.length !== 32) throw new Error("KERYX_PRIVATE_KEY must be 32 bytes of hex");
    const address = scriptHexToAddress(Buffer.from(buildP2PKScript(schnorr.getPublicKey(key))).toString("hex"));
    if (!address) throw new Error("invalid Keryx key");
    this.address = address;
  }

  /** Sends a sealed text request to a chat tier and returns the first answer that opens. */
  async ask(tier: number, prompt: string, maxTokens?: number, signal?: AbortSignal): Promise<{ text: string; receipt: KeryxReceipt }> {
    if (isBlockedMinorSexual(prompt)) throw new Error(BLOCKED_MINOR_MESSAGE);
    const bytes = new TextEncoder().encode(prompt);
    const sent = await this.send(tier, false, {
      bytes,
      budget: (model, h19) => {
        const context = (h19 && model.context) || CONTEXT_TOKENS;
        const tokens = h19 ? tokenEstimate(prompt) : Math.ceil(bytes.length / BYTES_PER_TOKEN);
        const left = context - tokens - (h19 ? CONTEXT_MARGIN_TOKENS : 128);
        if (h19 && left < 1) throw new Error("the prompt exceeds the model context");
        const limit = h19 ? Math.min(CAP_TOKENS_H19, left) : Math.max(256, Math.min(DEFAULT_TOKENS, left));
        return { prompt: tokens, answer: Math.max(1, Math.min(limit, maxTokens ?? DEFAULT_TOKENS)) };
      },
    });
    const { body, responder, block } = await this.wait(sent.txId, signal, (b, r) => openResponseText(sent.secret, sent.txId, r, b));
    return { text: body, receipt: this.receipt(sent, responder, block) };
  }

  /** Sends a typed decision to a decision tier. */
  async decide(tier: number, input: DecisionInput, signal?: AbortSignal): Promise<DecisionOutcome> {
    const options = input.options ?? (input.kind === "yesno" ? [{ key: "false", description: "" }, { key: "true", description: "" }] : []);
    if (options.length === 0 || options.length > MAX_DECISION_OPTIONS) throw new Error("provide 1 to 255 decision options");
    const text = [input.state, input.instructions ?? "", ...options.flatMap((o) => [o.key, o.description])].join("\n");
    if (isBlockedMinorSexual(text)) throw new Error(BLOCKED_MINOR_MESSAGE);
    const request = { kind: input.kind, state: input.state, instructions: input.instructions ?? "", options };
    const sent = await this.send(tier, true, {
      bytes: encodeDecisionRequest(request),
      budget: (model, h19) => {
        const prompt = h19 ? decisionTokenEstimate(request, tier) : 0;
        if (h19 && prompt > model.context! - CONTEXT_MARGIN_TOKENS) throw new Error("the decision exceeds the model context");
        return { prompt, answer: 0 };
      },
    });
    const { body, responder, block } = await this.wait(sent.txId, signal, async (b, r) => {
      const answer = decodeDecisionAnswer(await openResponseInflated(sent.secret, sent.txId, r, b));
      if (!answer || answer.scores.length !== options.length) throw new Error("bad decision answer");
      return answer;
    });
    const p = probabilities(body.scores);
    const rows = options.map((o, index) => ({ index, key: o.key, description: o.description, score: body.scores[index], probability: p[index] }));
    const best = rows.reduce((a, b) => (b.score > a.score ? b : a));
    const { score: _, ...selected } = best;
    return { selected, options: rows, receipt: this.receipt(sent, responder, block) };
  }

  private async send(tier: number, decision: boolean, body: Body) {
    const [all, info, live] = await Promise.all([
      this.get<Utxo[]>(`/api/v1/addresses/${encodeURIComponent(this.address)}/utxos?limit=400`),
      this.get<{ last_daa_score: number }>("/api/v1/info"),
      this.get<{ cohort: { tier: number; model_id: string; escrow_pubkey: string }[]; window: { tier: number; model_id: string; escrow_pubkey: string }[] }>("/api/v1/ai/providers"),
    ]);
    const daa = info.last_daa_score;
    if (!isH18Active(daa)) throw new Error("the H18 models are not active on this network yet");
    const h19 = isH19Active(daa);
    const model = lineupAt(daa)[tier];
    if (!model || model.decision !== decision) throw new Error(`tier ${tier} is not a ${decision ? "decision" : "chat"} tier`);
    const { prompt: promptTokens, answer: maxTokens } = body.budget(model, h19);
    let bytes = body.bytes;
    if (h19) {
      const packed = await compressBytes(bytes);
      if (packed.length < bytes.length) bytes = packed;
      if (bytes.length + SEAL_TAG_LEN > 2 * model.context!) throw new Error("the prompt does not fit the request, even compressed");
    }
    const announced = announcedTokens(model, promptTokens, maxTokens);
    const { reward, fee } = h19
      ? requestPriceH19(model, bytes.length, announced, maxTokens, await this.rate())
      : { reward: Math.round(model.minKrx * 1e8), fee: PRIORITY_FEE_SOMPI };
    const cost = reward + fee;
    this.checkBudget(tier, cost);
    const serves = (p: { tier: number; model_id: string }) => p.tier === tier && p.model_id === model.id;
    const cohort = live.cohort.filter(serves).map((p) => p.escrow_pubkey);
    if (cohort.length === 0) throw new Error(`no miner serves tier ${tier} right now`);
    const utxos = all.filter((u) => !this.spent.has(`${u.transaction_id}:${u.index}`));
    const inputs = selectInferenceUtxos(utxos, fee, reward, daa, h19);
    const totalIn = inputs.reduce((s, u) => s + u.amount_sompi, 0);
    if (!inferenceChangeFits(totalIn - cost, reward, h19)) throw new Error(`the wallet ${this.address} needs more confirmed KRX`);
    const seed = cohortSeed(inputs[0].transaction_id, inputs[0].index);
    const recipients = sealRecipients(seed, cohort, live.window.filter(serves).map((p) => p.escrow_pubkey));
    const room = maxPrivatePromptLen(recipients.length, maxRequestPayloadLen(inputs.length, h19), h19);
    if (!h19 && bytes.length > room) {
      if (!decision) bytes = await compressBytes(bytes);
      if (bytes.length > room) throw new Error("the prompt does not fit the request, even compressed");
    }
    const secret = deriveRequestSecret(this.config.privateKeyHex, seed);
    const args = {
      modelIdHex: model.id, maxTokens, inferenceRewardSompi: reward, priorityFeeSompi: fee, prompt: bytes,
      recipientsHex: recipients, secret, schedule: 2 as const,
    };
    const { payloadHex, parts } = h19 && bytes.length > room
      ? sealRequestInParts({ ...args, promptTokens: announced })
      : { payloadHex: sealRequest(h19 ? { ...args, promptTokens: announced } : args), parts: [] };
    const built = buildInferenceTx(utxos, this.address, fee, this.config.privateKeyHex, daa,
      payloadHex, SUBNETWORK_ID_AI_REQUEST, { pubkeyHex: "", amountSompi: reward, vault: true, freeVault: h19 }, inputs);
    this.checkBudget(tier, cost);
    const { transaction_id: txId } = await this.post<{ transaction_id: string }>("/api/v1/broadcast", built.tx);
    for (const i of built.tx.inputs) this.spent.add(`${i.transaction_id}:${i.index}`);
    this.spending.sompi += cost;
    for (const [index, data] of parts.entries()) await this.sendPart(txId, index, data);
    return { txId, secret, cost, model: model.name };
  }

  private checkBudget(tier: number, cost: number) {
    if (cost > this.config.maxCostSompi) throw new Error(`this tier ${tier} request costs ${cost} sompi, above KERYX_MAX_COST_SOMPI`);
    const day = Math.floor(Date.now() / 86_400_000);
    if (this.spending.day !== day) this.spending = { day, sompi: 0 };
    if (this.config.dailyLimitSompi !== undefined && this.spending.sompi + cost > this.config.dailyLimitSompi) {
      throw new Error("KERYX_DAILY_LIMIT_SOMPI is reached");
    }
  }

  private async rate(): Promise<number> {
    const { active, rate } = await this.get<{ active: boolean; rate: number }>("/api/v1/krx-rate");
    if (!active || !(rate > 0)) throw new Error("the network has no KRX rate yet");
    return rate;
  }

  private async sendPart(txId: string, index: number, data: Uint8Array) {
    const tx = buildRequestPartTx(requestPartPayloadHex(txId, index, data), SUBNETWORK_ID_AI_REQUEST_PART);
    for (let attempt = 1; ; attempt++) {
      try {
        await this.post("/api/v1/broadcast", tx);
        return;
      } catch (error) {
        if (attempt >= PART_ATTEMPTS) throw new Error(`part ${index + 1} of the prompt of request ${txId} was refused: ${error}`);
        await new Promise((resolve) => setTimeout(resolve, 1_000));
      }
    }
  }

  private async wait<T>(txId: string, signal: AbortSignal | undefined, open: (body: Uint8Array, responder: string) => T | Promise<T>) {
    const deadline = Date.now() + (this.config.timeoutMs ?? 180_000);
    while (Date.now() < deadline) {
      signal?.throwIfAborted();
      const result = await this.get<{ sealed_responses?: SealedResponse[] }>(`/api/v1/inference/${txId}`).catch(() => null);
      for (const r of result?.sealed_responses ?? []) {
        try {
          return { body: await open(hexToBytes(r.body), r.responder_pubkey), responder: r.responder_pubkey, block: r.block_hash };
        } catch {
          // Not an answer this key opens; try the next one.
        }
      }
      await new Promise((resolve) => setTimeout(resolve, POLL_MS));
    }
    throw new Error(`no Keryx answer yet for request ${txId}; it stays paid, check it on the explorer`);
  }

  private receipt(sent: { txId: string; cost: number; model: string }, responder: string, blockHash: string): KeryxReceipt {
    return { requestTransactionId: sent.txId, responder, blockHash, costSompi: sent.cost, model: sent.model };
  }

  private async get<T>(path: string): Promise<T> {
    const res = await fetch(this.config.apiUrl + path, { redirect: "error" });
    if (!res.ok) throw new Error(`Keryx API ${res.status} (${path})`);
    return (await res.json()) as T;
  }

  private async post<T>(path: string, body: unknown): Promise<T> {
    const res = await fetch(this.config.apiUrl + path, {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body), redirect: "error",
    });
    if (!res.ok) {
      const detail = await res.text().catch(() => "");
      throw new Error(`Keryx API ${res.status} (${path}) ${detail.slice(0, 200)}`);
    }
    return (await res.json()) as T;
  }
}
