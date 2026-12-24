/**
 * Keryx wallet cryptography — fully client-side.
 *
 * Key derivation:  BIP-39 → BIP-32 → secp256k1 (path m/44'/111111'/0'/0/index)
 * Address format:  keryx:<custom-bech32(version=0 || pubkey_x_32bytes)>
 * Transaction sig: Schnorr over Blake2b-256(key="TransactionSigningHash", sighash_preimage)
 */

import { mnemonicToSeedSync, generateMnemonic, validateMnemonic } from "@scure/bip39";
import { wordlist } from "@scure/bip39/wordlists/english.js";
import { HDKey } from "@scure/bip32";
import { secp256k1, schnorr } from "@noble/curves/secp256k1.js";
import { blake2b } from "@noble/hashes/blake2.js";

// ── Constants ────────────────────────────────────────────────────────────────

const SUBNETWORK_ID_NATIVE = "0000000000000000000000000000000000000000";
export const SUBNETWORK_ID_AI_REQUEST = "0300000000000000000000000000000000000000";
const TX_VERSION = 0;
const MAX_SEQUENCE = BigInt("18446744073709551615"); // u64::MAX
const SIG_HASH_ALL = 0x01;

// Kaspa coin type in BIP-44 (registered as 111111)
const DERIVATION_PATH = "m/44'/111111'/0'/0";

// Coinbase outputs are spendable after COINBASE_MATURITY DAA scores.
// Keryx at 10 BPS: BPS × 100s = 1000 DAA scores.
const COINBASE_MATURITY = 1000;

// Blake2b key for transaction signing hash
const SIGNING_HASH_KEY = new TextEncoder().encode("TransactionSigningHash");

// ── Keryx custom Bech32 ───────────────────────────────────────────────────────

const CHARSET = "qpzry9x8gf2tvdw0s3jn54khce6mua7l";
const REV_CHARSET: number[] = new Array(123).fill(100);
for (let i = 0; i < CHARSET.length; i++) {
  REV_CHARSET[CHARSET.charCodeAt(i)] = i;
}

function polymod(values: Uint8Array): bigint {
  let c = 1n;
  for (const d of values) {
    const c0 = c >> 35n;
    c = ((c & 0x07ffffffffn) << 5n) ^ BigInt(d);
    if (c0 & 0x01n) c ^= 0x98f2bc8e61n;
    if (c0 & 0x02n) c ^= 0x79b76d99e2n;
    if (c0 & 0x04n) c ^= 0xf33e5fb3c4n;
    if (c0 & 0x08n) c ^= 0xae2eabe2a8n;
    if (c0 & 0x10n) c ^= 0x1e4f43e470n;
  }
  return c ^ 1n;
}

function checksumInput(fiveBitPayload: Uint8Array, prefix: string): Uint8Array {
  const prefixBytes = new TextEncoder().encode(prefix).map((c) => c & 0x1f);
  // prefix bytes + 0 separator + payload + 8 zero bytes for checksum
  const buf = new Uint8Array(prefixBytes.length + 1 + fiveBitPayload.length + 8);
  buf.set(prefixBytes, 0);
  buf[prefixBytes.length] = 0;
  buf.set(fiveBitPayload, prefixBytes.length + 1);
  // last 8 bytes remain 0 (checksum placeholder)
  return buf;
}

function conv8to5(payload: Uint8Array): Uint8Array {
  const bitLen = payload.length * 8;
  const outLen = Math.ceil(bitLen / 5);
  const out = new Uint8Array(outLen);
  let buff = 0;
  let bits = 0;
  let idx = 0;
  for (const b of payload) {
    buff = (buff << 8) | b;
    bits += 8;
    while (bits >= 5) {
      bits -= 5;
      out[idx++] = (buff >> bits) & 0x1f;
    }
  }
  if (bits > 0) out[idx] = (buff << (5 - bits)) & 0x1f;
  return out;
}

function conv5to8(payload: Uint8Array): Uint8Array {
  const out = new Uint8Array(Math.floor((payload.length * 5) / 8));
  let buff = 0;
  let bits = 0;
  let idx = 0;
  for (const b of payload) {
    buff = (buff << 5) | b;
    bits += 5;
    while (bits >= 8) {
      bits -= 8;
      out[idx++] = (buff >> bits) & 0xff;
    }
  }
  return out;
}

/** Address prefix of the network this build targets. Unset means mainnet. */
export const ADDRESS_PREFIX: string = (() => {
  const net = (process.env.KERYX_NETWORK ?? "").toLowerCase();
  if (net === "" || net === "mainnet" || net === "keryx-mainnet") return "keryx";
  // Network ids carry a suffix (testnet-10, keryx-testnet-10). An unknown value must never
  // silently fall back to mainnet addresses.
  if (net.includes("testnet")) return "keryxtest";
  if (net.includes("simnet")) return "keryxsim";
  if (net.includes("devnet")) return "keryxdev";
  throw new Error(`Unknown KERYX_NETWORK: ${process.env.KERYX_NETWORK}`);
})();

/** True when this build targets a testnet. Hardfork gates differ per network. */
export const IS_TESTNET: boolean = ADDRESS_PREFIX === "keryxtest";

/** Encode [version(1 byte) + pubkeyBytes(32 bytes)] into a Keryx address string. */
export function encodeKeryxAddress(version: number, pubkeyBytes: Uint8Array, prefix = ADDRESS_PREFIX): string {
  const raw = new Uint8Array(1 + pubkeyBytes.length);
  raw[0] = version;
  raw.set(pubkeyBytes, 1);

  const fiveBit = conv8to5(raw);
  const checksumBuf = checksumInput(fiveBit, prefix);
  const checksum = polymod(checksumBuf);

  // Checksum: take be bytes [3..8] of u64, convert to 5-bit groups (5 bytes → 8 chars)
  const csBytes = new Uint8Array(5);
  let tmp = checksum;
  for (let i = 4; i >= 0; i--) {
    csBytes[i] = Number(tmp & 0xffn);
    tmp >>= 8n;
  }
  const csFiveBit = conv8to5(csBytes).slice(0, 8);

  const chars: string[] = [];
  for (const b of fiveBit) chars.push(CHARSET[b]);
  for (const b of csFiveBit) chars.push(CHARSET[b]);

  return `${prefix}:${chars.join("")}`;
}

// ── Key derivation ───────────────────────────────────────────────────────────

export function createMnemonic(): string {
  return generateMnemonic(wordlist, 256); // 24 words
}

export function isValidMnemonic(mnemonic: string): boolean {
  return validateMnemonic(mnemonic, wordlist);
}

export interface WalletKey {
  address: string;
  privateKeyHex: string;
  publicKeyHex: string; // 33-byte compressed
}

export function deriveKey(mnemonic: string, index = 0): WalletKey {
  const seed = mnemonicToSeedSync(mnemonic);
  const root = HDKey.fromMasterSeed(seed);
  const child = root.derive(`${DERIVATION_PATH}/${index}`);

  if (!child.privateKey || !child.publicKey) {
    throw new Error("Key derivation failed");
  }

  // Keryx uses Schnorr: address payload = 32-byte x-coordinate (compressed pubkey, drop prefix byte)
  const pubkeyX = child.publicKey.slice(1); // drop 0x02/0x03 prefix byte
  const address = encodeKeryxAddress(0, pubkeyX);

  return {
    address,
    privateKeyHex: bytesToHex(child.privateKey),
    publicKeyHex: bytesToHex(child.publicKey),
  };
}

// ── P2PK script helpers ───────────────────────────────────────────────────────

const OP_DATA_32 = 0x20;
const OP_DATA_65 = 0x41;
const OP_CHECKSIG = 0xac;
const OP_CSV = 0xb1;

/** Builds the 34-byte P2PK scriptPublicKey for a 32-byte pubkey x-coordinate. */
/** Domain separator of the escrow delegation signature — mirrors the node's constant. */
const ESCROW_DELEGATION_DOMAIN = "KeryxEscrowDelegationV1";

/**
 * Signs the H6 escrow delegation: a schnorr signature by this wallet's key over
 * blake2b-256(domain || escrow_pubkey). The miner announces it as `/esig:` next to its
 * `/escrow:` key; past the H6 gate a block without a valid pair is invalid.
 *
 * Returns the 128-hex cert. The escrow pubkey is the 64-hex the miner prints at startup —
 * a public value, so nothing secret is exchanged in either direction.
 */
export function signEscrowDelegation(escrowPubkeyHex: string, privateKeyHex: string): string {
  const escrowPubkey = escrowPubkeyHex.trim().toLowerCase();
  if (!/^[0-9a-f]{64}$/.test(escrowPubkey)) {
    throw new Error("The escrow key must be 64 hex characters — copy the line the miner prints at startup.");
  }
  const message = blake2b
    .create({ dkLen: 32 })
    .update(new TextEncoder().encode(ESCROW_DELEGATION_DOMAIN))
    .update(hexToBytes(escrowPubkey))
    .digest();
  const signature = schnorr.sign(message, hexToBytes(privateKeyHex));
  return bytesToHex(signature);
}

export function buildP2PKScript(pubkeyX: Uint8Array): Uint8Array {
  const script = new Uint8Array(34);
  script[0] = OP_DATA_32;
  script.set(pubkeyX, 1);
  script[33] = OP_CHECKSIG;
  return script;
}

/**
 * Builds the CSV P2PK escrow script for OPoI inference reward.
 * Format: <seq_len> <seq_bytes_LE> OP_CSV OP_DATA_32 <pubkey_32> OP_CHECKSIG
 * Mirrors Rust build_escrow_script() in keryx-miner-hardfork/src/escrow.rs
 */
/** H8 keyless reward vault (OP_RETURN "aivault"): from the routing gate, an AiRequest locks
 *  its reward here and the coinbase mints it to the first accepted responder. */
export const INFERENCE_VAULT_SCRIPT_HEX = "6a0761697661756c74";
export function buildEscrowScript(pubkeyHex: string, challengeWindow = 36_000): string {
  const pubkey = hexToBytes(pubkeyHex); // 32-byte x-coordinate

  // Minimal little-endian encoding of challengeWindow
  const seqBytes: number[] = [];
  let n = challengeWindow;
  while (n > 0) {
    seqBytes.push(n & 0xff);
    n = Math.floor(n / 256);
  }

  const script = new Uint8Array(1 + seqBytes.length + 1 + 1 + 32 + 1);
  let i = 0;
  script[i++] = seqBytes.length;           // OpData<seq_len>
  for (const b of seqBytes) script[i++] = b;
  script[i++] = OP_CSV;
  script[i++] = OP_DATA_32;
  script.set(pubkey, i); i += 32;
  script[i++] = OP_CHECKSIG;
  return bytesToHex(script);
}

/** Builds the 66-byte P2PK signatureScript: OP_DATA_65 + <sig64> + <hashType>. */
function buildSigScript(sig: Uint8Array, hashType: number): Uint8Array {
  const script = new Uint8Array(66);
  script[0] = OP_DATA_65;
  script.set(sig, 1);
  script[65] = hashType;
  return script;
}

/**
 * Derives the scriptPublicKey hex from a Keryx address string.
 *
 * The address is fully checked first: network prefix, characters, length and checksum. A single
 * mistyped character would otherwise pay another key or script, with no way back.
 */
export function addressToScriptHex(address: string): string {
  const colonIdx = address.indexOf(":");
  if (colonIdx === -1) throw new Error("Invalid address: missing prefix");
  const prefix = address.slice(0, colonIdx);
  if (prefix !== ADDRESS_PREFIX) {
    throw new Error(`This address belongs to another network (expected ${ADDRESS_PREFIX}:…)`);
  }
  const encoded = address.slice(colonIdx + 1);
  if (encoded.length <= 8) throw new Error("Invalid address: too short");

  // Decode charset to 5-bit values (the last 8 characters are the checksum).
  const fiveBit = new Uint8Array(encoded.length - 8);
  for (let i = 0; i < encoded.length - 8; i++) {
    const v = REV_CHARSET[encoded.charCodeAt(i)];
    if (v === undefined || v === 100) throw new Error(`Invalid character in address: ${encoded[i]}`);
    fiveBit[i] = v;
  }

  const raw = conv5to8(fiveBit); // [version(1)] + [payload]
  // The version byte selects the script: a wrong guess would send funds to a script nobody can spend.
  const version = raw[0];
  if (version !== ADDRESS_VERSION_PUBKEY && version !== ADDRESS_VERSION_SCRIPT_HASH) {
    throw new Error("Unsupported address type");
  }
  if (raw.length !== 33) throw new Error("Invalid address: wrong length");
  const payload = raw.slice(1, 33);
  // Re-encoding checks the checksum and that the text is the one canonical form of this payload.
  if (encodeKeryxAddress(version, payload, prefix) !== address) {
    throw new Error("Invalid address: the checksum does not match. Check every character.");
  }
  const script = version === ADDRESS_VERSION_PUBKEY ? buildP2PKScript(payload) : buildP2SHScript(payload);
  return bytesToHex(script);
}

export const ADDRESS_VERSION_PUBKEY = 0;
export const ADDRESS_VERSION_SCRIPT_HASH = 8;
const OP_BLAKE2B = 0xaa;
const OP_EQUAL = 0x87;

/** Builds the 35-byte P2SH scriptPublicKey for the blake2b-256 hash of a redeem script. */
export function buildP2SHScript(scriptHash: Uint8Array): Uint8Array {
  const script = new Uint8Array(35);
  script[0] = OP_BLAKE2B;
  script[1] = OP_DATA_32;
  script.set(scriptHash, 2);
  script[34] = OP_EQUAL;
  return script;
}

// ── Sighash computation (Kaspa/Keryx protocol) ───────────────────────────────

export interface UtxoForSigning {
  amount_sompi: number;
  script_version: number;
  script_public_key: string; // hex
}

export interface InputForSigning {
  transaction_id: string; // hex, 32 bytes
  index: number;
  sequence: bigint;
  sig_op_count: number;
  utxo: UtxoForSigning;
}

export interface OutputForSigning {
  amount: number;
  script_version: number;
  script_public_key: string; // hex
}

export interface TxForSigning {
  version: number;
  inputs: InputForSigning[];
  outputs: OutputForSigning[];
  lock_time: bigint;
  subnetwork_id: string; // hex, 20 bytes
  gas: bigint;
  payload: Uint8Array;
}

// Keyed Blake2b-256 hasher (key = "TransactionSigningHash")
function newSigningHasher() {
  return blake2b.create({ key: SIGNING_HASH_KEY, dkLen: 32 });
}

function hashSigningHash(data: Uint8Array): Uint8Array {
  const h = newSigningHasher();
  h.update(data);
  return h.digest();
}

function u16LE(n: number): Uint8Array {
  const b = new Uint8Array(2);
  new DataView(b.buffer).setUint16(0, n, true);
  return b;
}
function u32LE(n: number): Uint8Array {
  const b = new Uint8Array(4);
  new DataView(b.buffer).setUint32(0, n, true);
  return b;
}
function u64LE(n: bigint): Uint8Array {
  const b = new Uint8Array(8);
  new DataView(b.buffer).setBigUint64(0, n, true);
  return b;
}

/**
 * Converts a sompi amount to bigint for u64 serialization, refusing values
 * that may already have lost integer precision as a JS number (> 2^53 − 1,
 * ≈ 90M KRX). Amounts arrive as JSON numbers from the API, so past that
 * threshold the value could be silently wrong — better to refuse to sign.
 */
function toU64(n: number, label: string): bigint {
  if (!Number.isSafeInteger(n) || n < 0) {
    throw new Error(`${label} (${n}) outside JS safe-integer range — refusing to sign a possibly corrupted amount`);
  }
  return BigInt(n);
}
function varBytes(data: Uint8Array): Uint8Array {
  // length as u64 LE + bytes
  const lenBytes = u64LE(BigInt(data.length));
  const out = new Uint8Array(8 + data.length);
  out.set(lenBytes, 0);
  out.set(data, 8);
  return out;
}

function previousOutputsHash(tx: TxForSigning): Uint8Array {
  const h = newSigningHasher();
  for (const inp of tx.inputs) {
    h.update(hexToBytes(inp.transaction_id));
    h.update(u32LE(inp.index));
  }
  return h.digest();
}

function sequencesHash(tx: TxForSigning): Uint8Array {
  const h = newSigningHasher();
  for (const inp of tx.inputs) {
    h.update(u64LE(inp.sequence));
  }
  return h.digest();
}

function sigOpCountsHash(tx: TxForSigning): Uint8Array {
  const h = newSigningHasher();
  for (const inp of tx.inputs) {
    h.update(new Uint8Array([inp.sig_op_count]));
  }
  return h.digest();
}

function outputsHash(tx: TxForSigning): Uint8Array {
  const h = newSigningHasher();
  for (const out of tx.outputs) {
    h.update(u64LE(toU64(out.amount, "output amount")));
    h.update(u16LE(out.script_version));
    h.update(varBytes(hexToBytes(out.script_public_key)));
  }
  return h.digest();
}

function payloadHash(tx: TxForSigning): Uint8Array {
  // Native subnetwork + empty payload → ZERO_HASH
  if (tx.subnetwork_id === SUBNETWORK_ID_NATIVE && tx.payload.length === 0) {
    return new Uint8Array(32);
  }
  const h = newSigningHasher();
  h.update(varBytes(tx.payload));
  return h.digest();
}

/** Computes the Schnorr signature hash for input[inputIndex] with SIG_HASH_ALL. */
export function calcSchnorrSigHash(tx: TxForSigning, inputIndex: number): Uint8Array {
  const inp = tx.inputs[inputIndex];
  const h = newSigningHasher();

  h.update(u16LE(tx.version));
  h.update(previousOutputsHash(tx));
  h.update(sequencesHash(tx));
  h.update(sigOpCountsHash(tx));

  // This input's outpoint
  h.update(hexToBytes(inp.transaction_id));
  h.update(u32LE(inp.index));

  // This input's UTXO scriptPublicKey
  h.update(u16LE(inp.utxo.script_version));
  h.update(varBytes(hexToBytes(inp.utxo.script_public_key)));

  // Amount + sequence + sig_op_count for this input
  h.update(u64LE(toU64(inp.utxo.amount_sompi, "input UTXO amount")));
  h.update(u64LE(inp.sequence));
  h.update(new Uint8Array([inp.sig_op_count]));

  h.update(outputsHash(tx));
  h.update(u64LE(tx.lock_time));
  h.update(hexToBytes(tx.subnetwork_id));
  h.update(u64LE(tx.gas));
  h.update(payloadHash(tx));
  h.update(new Uint8Array([SIG_HASH_ALL]));

  return h.digest();
}

// ── Transaction building & signing ────────────────────────────────────────────

export interface Utxo {
  address: string;
  transaction_id: string;
  index: number;
  amount_sompi: number;
  script_version: number;
  script_public_key: string;
  block_daa_score: number;
  is_coinbase: boolean;
}

export interface BuildTxResult {
  tx: SignedTx;
  totalIn: number;
  totalOut: number;
  fee: number;
}

export interface SignedTx {
  version: number;
  inputs: TxInputSigned[];
  outputs: TxOutputSigned[];
  lock_time: number;
  subnetwork_id: string;
  gas: number;
  payload: string;
}

export interface TxInputSigned {
  transaction_id: string;
  index: number;
  signature_script: string; // hex
  sequence: string; // u64 as string (for JSON)
  sig_op_count: number;
}

export interface TxOutputSigned {
  amount: number;
  script_version: number;
  script_public_key: string; // hex
}

/**
 * Builds and signs a P2PK transaction.
 *
 * @param utxos       Available UTXOs for the sender address
 * @param recipient   Keryx address of the recipient
 * @param amountSompi Amount to send (excluding fee)
 * @param feeSompi    Fee in sompi
 * @param changeAddr  Keryx address for change (usually same as sender)
 * @param privateKeyHex Sender's private key (32-byte hex)
 * @param publicKeyHex  Sender's compressed public key (33-byte hex)
 */
export function buildAndSignTx(
  utxos: Utxo[],
  recipient: string,
  amountSompi: number,
  feeSompi: number,
  changeAddr: string,
  privateKeyHex: string,
  publicKeyHex: string,
  currentDaaScore = 0,
  payloadHex = "",
  subnetworkId = SUBNETWORK_ID_NATIVE
): BuildTxResult {
  // A NaN amount or fee passes every comparison below and would drop the change output.
  if (!Number.isSafeInteger(amountSompi) || amountSompi <= 0) throw new Error("Invalid amount");
  if (!Number.isSafeInteger(feeSompi) || feeSompi < 0) throw new Error("Invalid fee");
  const needed = amountSompi + feeSompi;

  // Sort UTXOs: largest first, so a big send pulls from the fewest inputs and
  // keeps the tx well under the node's standard mass limit (a fragmented wallet
  // would otherwise need hundreds of small inputs and be rejected).
  // block_daa_score === 0 means unconfirmed (mempool) — skip to avoid orphan rejection.
  const sorted = [...utxos]
    .filter((u) => u.block_daa_score > 0)
    .sort((a, b) => b.amount_sompi - a.amount_sompi);

  const selected: Utxo[] = [];
  let totalIn = 0;
  for (const u of sorted) {
    // Skip coinbase outputs that have not yet reached maturity.
    if (u.is_coinbase && currentDaaScore > 0 && u.block_daa_score + COINBASE_MATURITY > currentDaaScore) continue;
    selected.push(u);
    totalIn += u.amount_sompi;
    if (totalIn >= needed) break;
  }

  if (totalIn < needed) {
    throw new Error(
      `Insufficient funds: have ${totalIn} sompi, need ${needed} sompi (amount + fee)`
    );
  }

  // Guard the sum itself: change is derived from it, and a change value
  // corrupted by float imprecision could still look like a valid integer.
  toU64(totalIn, "total input sum");

  const change = totalIn - amountSompi - feeSompi;

  // Build outputs
  const outputs: TxOutputSigned[] = [
    {
      amount: amountSompi,
      script_version: 0,
      script_public_key: addressToScriptHex(recipient),
    },
  ];
  if (change > 0) {
    outputs.push({
      amount: change,
      script_version: 0,
      script_public_key: addressToScriptHex(changeAddr),
    });
  }

  const paid = totalIn - outputs.reduce((sum, o) => sum + o.amount, 0);
  if (paid !== feeSompi) throw new Error(`Refusing to sign: the outputs leave a fee of ${paid} sompi, not ${feeSompi}`);

  // Build unsigned inputs
  const payloadBytes = payloadHex ? hexToBytes(payloadHex) : new Uint8Array(0);

  const txForSigning: TxForSigning = {
    version: TX_VERSION,
    inputs: selected.map((u) => ({
      transaction_id: u.transaction_id,
      index: u.index,
      sequence: MAX_SEQUENCE,
      sig_op_count: 1,
      utxo: {
        amount_sompi: u.amount_sompi,
        script_version: u.script_version,
        script_public_key: u.script_public_key,
      },
    })),
    outputs: outputs.map((o) => ({
      amount: o.amount,
      script_version: o.script_version,
      script_public_key: o.script_public_key,
    })),
    lock_time: 0n,
    subnetwork_id: subnetworkId,
    gas: 0n,
    payload: payloadBytes,
  };

  const privKey = hexToBytes(privateKeyHex);

  // Sign each input
  const signedInputs: TxInputSigned[] = selected.map((u, i) => {
    const sigHash = calcSchnorrSigHash(txForSigning, i);
    const sig = schnorr.sign(sigHash, privKey);
    const sigScript = buildSigScript(sig, SIG_HASH_ALL);

    return {
      transaction_id: u.transaction_id,
      index: u.index,
      signature_script: bytesToHex(sigScript),
      sequence: MAX_SEQUENCE.toString(),
      sig_op_count: 1,
    };
  });

  return {
    tx: {
      version: TX_VERSION,
      inputs: signedInputs,
      outputs,
      lock_time: 0,
      subnetwork_id: subnetworkId,
      gas: 0,
      payload: payloadHex,
    },
    totalIn,
    totalOut: amountSompi,
    fee: feeSompi,
  };
}

// ── Utilities ─────────────────────────────────────────────────────────────────

/** Lowercase hex of `bytes`. */
export function bytesToHex(bytes: Uint8Array): string {
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

export function hexToBytes(hex: string): Uint8Array {
  if (hex.length % 2 !== 0) throw new Error("Invalid hex string");
  const out = new Uint8Array(hex.length / 2);
  for (let i = 0; i < out.length; i++) {
    out[i] = parseInt(hex.slice(i * 2, i * 2 + 2), 16);
  }
  return out;
}

const STORAGE_MASS_PARAMETER = 1_000_000_000_000; // 1e12 — KRX uses 8 decimals like KAS
const MASS_BUDGET = 80_000; // headroom below the 100_000 standard storage-mass limit

/**
 * Whether a request leaving `changeSompi` next to an `escrowSompi` vault stays under the storage-mass budget.
 * `freeVault`: from H19 the node does not charge the reward vault.
 */
export function inferenceChangeFits(changeSompi: number, escrowSompi: number, freeVault = false): boolean {
  const escrowMass = escrowSompi > 0 && !freeVault ? STORAGE_MASS_PARAMETER / escrowSompi : 0;
  return changeSompi > 0 && STORAGE_MASS_PARAMETER / changeSompi + escrowMass <= MASS_BUDGET;
}

/**
 * Inputs of an inference request: mature confirmed UTXOs, largest first, pooled until the change
 * output is large enough for the storage mass to stay under the standard limit.
 *
 * KIP-9 storage mass = C·max(0, Σ 1/output − inputTerm); the input term only lowers it, so
 * Σ C/output is a safe upper bound. A single coinbase UTXO barely covering a large reward
 * (e.g. 3.55 KRX paying a 3.5 KRX escrow) leaves a dust change whose 1/value blows the mass
 * past the node's standard limit.
 */
export function selectInferenceUtxos(utxos: Utxo[], feeSompi: number, escrowSompi: number, currentDaaScore = 0, freeVault = false): Utxo[] {
  // block_daa_score === 0 means unconfirmed (mempool change of a just-broadcast TX) — spending
  // it would orphan-reject.
  const candidates = utxos
    .filter(
      (u) =>
        u.block_daa_score > 0 &&
        !(u.is_coinbase && currentDaaScore > 0 && u.block_daa_score + COINBASE_MATURITY > currentDaaScore)
    )
    .sort((a, b) => b.amount_sompi - a.amount_sompi);

  const selected: Utxo[] = [];
  let totalIn = 0;
  for (const c of candidates) {
    selected.push(c);
    totalIn += c.amount_sompi;
    if (inferenceChangeFits(totalIn - feeSompi - escrowSompi, escrowSompi, freeVault)) break;
  }
  return selected;
}

/**
 * Builds and signs an AI inference request transaction.
 *
 * Outputs: change → self, escrow → miner (the inference reward, if a miner is known).
 * Pools the largest UTXOs until the change output is large enough that the KIP-0009
 * storage mass stays under the node's standard limit — a single UTXO barely covering a
 * high reward (e.g. a 3.55 KRX coinbase paying a 3.5 KRX Qwen3 reward) would leave a dust
 * change and be rejected. As a last resort a dust change is folded into the fee.
 */
export function buildInferenceTx(
  utxos: Utxo[],
  selfAddr: string,
  feeSompi: number,
  privateKeyHex: string,
  currentDaaScore = 0,
  payloadHex = "",
  subnetworkId = SUBNETWORK_ID_NATIVE,
  escrowOptions?: { pubkeyHex: string; amountSompi: number; vault?: boolean; freeVault?: boolean },
  // Inputs already chosen with `selectInferenceUtxos`, spent exactly in this order. A sealed
  // request is bound to its first input, so its inputs are fixed before the payload exists.
  preselected?: Utxo[]
): BuildTxResult {
  // Never build an AiRequest without an escrow output. The consensus rule ties the miner's
  // reward to output[1] (a CSV P2PK escrow); a subnet-0x03 request with no escrow declares
  // `inference_reward` in its payload yet locks nothing, so the reward silently leaks to the
  // fee and no miner can ever claim it. This guard protects every caller — the infer UI (whose
  // button gate can race the capabilities poll) and any script importing this lib — rather than
  // relying on each caller to check. See the escrow-less-request investigation.
  if (subnetworkId === SUBNETWORK_ID_AI_REQUEST && !(escrowOptions && escrowOptions.amountSompi > 0)) {
    throw new Error(
      "refusing to build an AiRequest without an escrow output: no active miner resolved for this model"
    );
  }

  const escrowSompi = escrowOptions?.amountSompi ?? 0;
  const totalNeeded = feeSompi + escrowSompi;
  const freeVault = !!(escrowOptions?.vault && escrowOptions.freeVault);
  const escrowMass = escrowSompi > 0 && !freeVault ? STORAGE_MASS_PARAMETER / escrowSompi : 0;

  const selected = preselected ?? selectInferenceUtxos(utxos, feeSompi, escrowSompi, currentDaaScore, freeVault);
  const totalIn = selected.reduce((sum, u) => sum + u.amount_sompi, 0);

  if (totalIn <= totalNeeded) {
    throw new Error(
      `Insufficient funds: need more than ${totalNeeded} sompi across your UTXOs (have ${totalIn})`
    );
  }

  let amountBack = totalIn - totalNeeded;
  const payloadBytes = payloadHex ? hexToBytes(payloadHex) : new Uint8Array(0);
  const selfScript = addressToScriptHex(selfAddr);

  // Last resort: if even pooling every UTXO leaves a dust change that would breach the mass
  // limit, fold it into the fee and omit the change output. The escrow (claimed by SPK, not
  // by output index) stays correct, and a single output keeps the storage mass negligible.
  const dropChange = escrowSompi > 0 && STORAGE_MASS_PARAMETER / amountBack + escrowMass > MASS_BUDGET;
  const foldedToFee = dropChange ? amountBack : 0;
  if (dropChange) amountBack = 0;

  // change → user (unless folded), then escrow → miner (if provided)
  const outputs: TxOutputSigned[] = [];
  if (!dropChange) {
    outputs.push({ amount: amountBack, script_version: 0, script_public_key: selfScript });
  }
  if (escrowOptions) {
    outputs.push({
      amount: escrowSompi,
      script_version: 0,
      // Post-H8 the reward locks in the keyless vault; pre-gate it locks to the designated
      // miner's CSV escrow.
      script_public_key: escrowOptions.vault ? INFERENCE_VAULT_SCRIPT_HEX : buildEscrowScript(escrowOptions.pubkeyHex),
    });
  }

  const txForSigning: TxForSigning = {
    version: TX_VERSION,
    inputs: selected.map((u) => ({
      transaction_id: u.transaction_id,
      index: u.index,
      sequence: MAX_SEQUENCE,
      sig_op_count: 1,
      utxo: {
        amount_sompi: u.amount_sompi,
        script_version: u.script_version,
        script_public_key: u.script_public_key,
      },
    })),
    outputs: outputs.map((o) => ({ amount: o.amount, script_version: o.script_version, script_public_key: o.script_public_key })),
    lock_time: 0n,
    subnetwork_id: subnetworkId,
    gas: 0n,
    payload: payloadBytes,
  };

  const privKey = hexToBytes(privateKeyHex);
  const signedInputs = selected.map((u, i) => {
    const sigHash = calcSchnorrSigHash(txForSigning, i);
    const sig = schnorr.sign(sigHash, privKey);
    const sigScript = buildSigScript(sig, SIG_HASH_ALL);
    return {
      transaction_id: u.transaction_id,
      index: u.index,
      signature_script: bytesToHex(sigScript),
      sequence: MAX_SEQUENCE.toString(),
      sig_op_count: 1,
    };
  });

  return {
    tx: {
      version: TX_VERSION,
      inputs: signedInputs,
      outputs,
      lock_time: 0,
      subnetwork_id: subnetworkId,
      gas: 0,
      payload: payloadHex,
    },
    totalIn,
    totalOut: amountBack + escrowSompi,
    fee: feeSompi + foldedToFee,
  };
}

/** An AiRequestPart: no input, no output, no fee; the payload is the part. */
export function buildRequestPartTx(payloadHex: string, subnetworkId: string) {
  return { version: TX_VERSION, inputs: [], outputs: [], lock_time: 0, subnetwork_id: subnetworkId, gas: 0, payload: payloadHex };
}

/**
 * Encodes an AI inference request as a hex string to embed in a TX payload.
 * Format: "KRX:AI:1:" + JSON({"m": model, "n": max_tokens, "p": prompt})
 */
export function encodeAiPayload(prompt: string, model = "tinyllama-1.1b", maxTokens = 128): string {
  const json = JSON.stringify({ m: model, n: maxTokens, p: prompt });
  const bytes = new TextEncoder().encode(`KRX:AI:1:${json}`);
  return bytesToHex(bytes);
}

export function sompiToKrx(sompi: number): string {
  return (sompi / 1e8).toFixed(8).replace(/\.?0+$/, "") || "0";
}

export function krxToSompi(krx: string): number {
  return Math.round(parseFloat(krx) * 1e8);
}

/**
 * Encodes an AI inference request in the binary AiRequestPayload format.
 * Layout: [model_id: 32] [max_tokens: 4 LE] [inference_reward: 8 LE] [priority_fee: 8 LE] [prompt…]
 * Used for non-TinyLlama models that require explicit model routing.
 */
export function encodeBinaryAiPayload(
  prompt: string,
  modelIdHex: string,
  maxTokens = 128,
  inferenceRewardSompi = 0,
  priorityFeeSompi = 30_000_000
): string {
  const promptBytes = new TextEncoder().encode(prompt);
  const buf = new ArrayBuffer(32 + 4 + 8 + 8 + promptBytes.length);
  const view = new DataView(buf);
  const modelId = hexToBytes(modelIdHex);
  new Uint8Array(buf).set(modelId, 0);
  view.setUint32(32, maxTokens, true);
  view.setBigUint64(36, toU64(inferenceRewardSompi, "inference reward"), true);
  view.setBigUint64(44, toU64(priorityFeeSompi, "priority fee"), true);
  new Uint8Array(buf).set(promptBytes, 52);
  return bytesToHex(new Uint8Array(buf));
}

/**
 * Address of a P2PK scriptPublicKey (`20 <32-byte pubkey> ac`, schnorr — or the `21 <33> ab`
 * ECDSA form) or of a P2SH one (`aa 20 <32-byte hash> 87`). Null for any other script: the
 * caller shows the raw script instead of guessing.
 */
export function scriptHexToAddress(scriptHex: string): string | null {
  const hex = scriptHex.trim().toLowerCase();
  if (/^20[0-9a-f]{64}ac$/.test(hex)) {
    return encodeKeryxAddress(0, hexToBytes(hex.slice(2, 66)));
  }
  if (/^21[0-9a-f]{66}ab$/.test(hex)) {
    return encodeKeryxAddress(1, hexToBytes(hex.slice(2, 68)));
  }
  if (/^aa20[0-9a-f]{64}87$/.test(hex)) {
    return encodeKeryxAddress(ADDRESS_VERSION_SCRIPT_HASH, hexToBytes(hex.slice(4, 68)));
  }
  return null;
}
