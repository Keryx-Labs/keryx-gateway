mod content_guard;
mod decision;
mod deposit;
mod gateway;
mod node;
mod store;

use anyhow::{Context, Result, bail, ensure};
use keryx_consensus_core::config::params::is_decision_model;
use keryx_inference::{AiRequestPayload, PrivateRequestSecret, open_response};
use keryx_rpc_core::{RpcHash, RpcTransaction};
use keryx_wrpc_client::prelude::{NetworkId, NetworkType, WrpcEncoding};
use reqwest::{Client, Response, Url};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{env, fs::File, io::Read, path::PathBuf, time::Duration};
use zeroize::Zeroizing;

use decision::{DecisionInput, DecisionResult};
pub use gateway::run_gateway;
use node::Node;
use store::Store;

const USAGE: &str = "keryx-agent init\nkeryx-agent prepare TIER PROMPT_FILE MAX_COST_SOMPI [MAX_TOKENS]\nkeryx-agent prepare-decision TIER DECISION_JSON_FILE MAX_COST_SOMPI\nkeryx-agent export TRANSACTION_ID\nkeryx-agent submit TRANSACTION_ID\nkeryx-agent result TRANSACTION_ID";

struct Config {
    network: NetworkId,
    data_dir: PathBuf,
    rpc_url: String,
    encoding: WrpcEncoding,
}

impl Config {
    fn load() -> Result<Self> {
        let (network, default_borsh, default_json) =
            match env::var("KERYX_NETWORK").as_deref().unwrap_or("mainnet") {
                "mainnet" => (NetworkId::new(NetworkType::Mainnet), 23110, 24110),
                "testnet-10" => (
                    NetworkId::with_suffix(NetworkType::Testnet, 10),
                    23210,
                    24210,
                ),
                _ => bail!("KERYX_NETWORK must be mainnet or testnet-10"),
            };
        let (encoding, port) = match env::var("KERYX_AGENT_RPC_ENCODING")
            .as_deref()
            .unwrap_or("borsh")
        {
            "borsh" => (WrpcEncoding::Borsh, default_borsh),
            "json" => (WrpcEncoding::SerdeJson, default_json),
            _ => bail!("KERYX_AGENT_RPC_ENCODING must be borsh or json"),
        };
        let rpc_url =
            env::var("KERYX_AGENT_RPC_URL").unwrap_or_else(|_| format!("ws://127.0.0.1:{port}"));
        let data_dir = env::var_os("KERYX_AGENT_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("keryx-wallet-{network}")));
        Ok(Self {
            network,
            data_dir,
            rpc_url,
            encoding,
        })
    }
}

/// Bytes per token in tenths, for ordinary text.
const BYTES_PER_TOKEN_X10: usize = 23;

/// Tokens left for the prompt of `tier` under `max_tokens`.
pub(crate) fn prompt_tokens(tier: u8, max_tokens: u32) -> usize {
    keryx_consensus_core::config::params::safe_prompt_len(
        tier,
        max_tokens,
        keryx_consensus_core::config::params::Lineup::H18,
    )
    .unwrap_or_default() as usize
}

/// Longest chat prompt, in bytes, sent for `tier` under `max_tokens`.
pub(crate) fn chat_prompt_limit(tier: u8, max_tokens: u32) -> usize {
    prompt_tokens(tier, max_tokens) * BYTES_PER_TOKEN_X10 / 10
}

/// Whether a chat prompt fits `tier` under `max_tokens`, with `reserve` bytes to spare. A miner
/// drops a prompt over its context, after the request is paid.
pub(crate) fn chat_prompt_fits(prompt: &str, tier: u8, max_tokens: u32, reserve: usize) -> bool {
    prompt.len() + reserve <= chat_prompt_limit(tier, max_tokens)
        && token_estimate(prompt) + reserve <= prompt_tokens(tier, max_tokens)
}

/// Tokens a text takes at most, or close to it, with any model of the lineup. Weights are measured
/// on their tokenizers with random text of each kind.
pub(crate) fn token_estimate(text: &str) -> usize {
    let mut tenths = 0;
    let mut chars = text.chars().peekable();
    let mut previous = ' ';
    while let Some(c) = chars.next() {
        tenths += match c {
            'a'..='z' if previous.is_ascii_alphabetic() => 5,
            'A'..='Z' if previous.is_ascii_alphabetic() => 7,
            ' ' if chars.peek().is_some_and(char::is_ascii_alphabetic) => 0,
            ' ' if previous == ' ' => 3,
            '\0'..='\x7f' => 10,
            '\u{80}'..='\u{24f}' => 15,
            '\u{250}'..='\u{7ff}' => 10,
            '\u{3400}'..='\u{9fff}' => 21,
            '\u{800}'..='\u{ffff}' => 27,
            _ => 30,
        };
        previous = c;
    }
    tenths / 10
}

/// Longest encoded decision, in bytes, sent for the decision `tier`.
pub(crate) fn decision_prompt_limit(tier: u8) -> usize {
    keryx_consensus_core::config::params::safe_prompt_len(
        tier,
        0,
        keryx_consensus_core::config::params::Lineup::H18,
    )
    .unwrap_or_default() as usize
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RequestInput {
    tier: u8,
    prompt: Zeroizing<String>,
    max_tokens: u32,
    #[serde(rename = "max_cost_sompi")]
    max_cost: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) decision: Option<DecisionInput>,
    #[serde(skip)]
    augment: Option<gateway::Augment>,
}

impl RequestInput {
    pub(crate) fn tier(&self) -> u8 {
        self.tier
    }

    pub(crate) fn allowed(&self) -> bool {
        let parts: Vec<&str> = std::iter::once(self.prompt.as_str())
            .chain(self.decision.iter().flat_map(DecisionInput::text_parts))
            .collect();
        let text = Zeroizing::new(parts.join("\n"));
        !content_guard::is_blocked(&text, &[])
    }

    fn ensure_allowed(&self) -> Result<()> {
        ensure!(self.allowed(), content_guard::BLOCKED_MESSAGE);
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct LocalRequest {
    network: String,
    transaction_id: RpcHash,
    transaction: RpcTransaction,
    secret: Zeroizing<String>,
    cost_sompi: u64,
    #[serde(default)]
    prepare_key: Option<String>,
    #[serde(default)]
    prepare_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    web_sources: Option<Vec<gateway::WebSource>>,
}

#[derive(Serialize)]
struct PublicRequest<'a> {
    network: &'a str,
    transaction: &'a RpcTransaction,
}

impl LocalRequest {
    fn model_id(&self) -> Result<[u8; 32]> {
        let payload = AiRequestPayload::deserialize(&self.transaction.payload)
            .context("invalid saved AiRequest payload")?;
        Ok(payload.model_id)
    }

    fn public(&self) -> PublicRequest<'_> {
        PublicRequest {
            network: &self.network,
            transaction: &self.transaction,
        }
    }
}

#[derive(Deserialize)]
struct RelayStatus {
    network: String,
    transaction_id: RpcHash,
    state: String,
    answers: Vec<EncryptedAnswer>,
}

#[derive(Deserialize)]
struct EncryptedAnswer {
    transaction_id: RpcHash,
    accepting_block: RpcHash,
    escrow_key: RpcHash,
    #[serde(with = "hex::serde")]
    encrypted_body: Vec<u8>,
}

#[derive(Serialize)]
struct Answer {
    #[serde(flatten)]
    content: AnswerContent,
    transaction_id: String,
    accepting_block: String,
}

#[derive(Serialize)]
#[serde(untagged)]
enum AnswerContent {
    Chat {
        text: String,
        /// Tokens of the answer, when it carries them.
        #[serde(skip)]
        tokens: Option<u32>,
    },
    Decision { decision: DecisionResult },
}

/// Decoded plaintext of an answer without the token ids trailer: a decision, or chat text.
fn answer_content(decision: bool, body: &[u8]) -> Option<AnswerContent> {
    let (text, tokens) = match keryx_verifiable_inference::answer::decode(body) {
        Some((text, ids)) => (text, u32::try_from(ids.len()).ok()),
        None => (body, None),
    };
    if decision {
        return DecisionResult::decode(text).map(|decision| AnswerContent::Decision { decision });
    }
    Some(AnswerContent::Chat {
        text: String::from_utf8_lossy(text).into_owned(),
        tokens,
    })
}

/// The first answer that opens with this request's secret and that `accept` keeps.
fn decrypt(
    request: &LocalRequest,
    status: &RelayStatus,
    accept: impl Fn(&AnswerContent) -> bool,
) -> Result<Option<Answer>> {
    let secret = PrivateRequestSecret::from_hex(&request.secret)?;
    let decision = is_decision_model(&request.model_id()?);
    for answer in &status.answers {
        if let Ok(body) = open_response(
            &secret,
            &request.transaction_id.as_bytes(),
            &answer.escrow_key.as_bytes(),
            &answer.encrypted_body,
        ) {
            let Some(content) = answer_content(decision, &body).filter(&accept) else {
                continue;
            };
            return Ok(Some(Answer {
                content,
                transaction_id: answer.transaction_id.to_string(),
                accepting_block: answer.accepting_block.to_string(),
            }));
        }
    }
    Ok(None)
}

fn relay_base() -> Result<String> {
    let raw = env::var("KERYX_API_URL").unwrap_or_else(|_| "http://127.0.0.1:8787".to_owned());
    checked_base(&raw, "KERYX_API_URL")
}

/// Base URL of the explorer API: `KERYX_EXPLORER_URL`, or the public explorer of `network`.
pub(crate) fn explorer_base(network: NetworkId) -> Result<String> {
    let raw = env::var("KERYX_EXPLORER_URL").unwrap_or_else(|_| {
        if network.is_mainnet() {
            "https://keryx-labs.com"
        } else {
            "https://testnet.keryx-labs.com"
        }
        .to_owned()
    });
    checked_base(&raw, "KERYX_EXPLORER_URL")
}

fn checked_base(raw: &str, name: &str) -> Result<String> {
    let url = Url::parse(raw).with_context(|| format!("invalid {name}"))?;
    let local = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    ensure!(
        url.scheme() == "https" || (local && url.scheme() == "http"),
        "{name} must be an HTTPS URL or a local HTTP URL"
    );
    ensure!(
        url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "{name} must contain a host and a base path"
    );
    Ok(raw.trim_end_matches('/').to_owned())
}

fn relay_client() -> Result<Client> {
    Ok(Client::builder()
        .timeout(Duration::from_secs(28))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

async fn relay_body(mut response: Response) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 2 << 20,
            "relay response exceeded the 2 MiB limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn response_status(response: Response, request: &LocalRequest) -> Result<RelayStatus> {
    let code = response.status();
    let bytes = relay_body(response).await?;
    if !code.is_success() {
        let error: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        let label = error["error"]["code"].as_str().unwrap_or("relay_error");
        bail!("HTTP {code} from relay ({label})");
    }
    let status: RelayStatus = serde_json::from_slice(&bytes)?;
    ensure!(
        status.network == request.network && status.transaction_id == request.transaction_id,
        "the relay replied with a different transaction or network"
    );
    Ok(status)
}

pub async fn run_agent() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    if args[0] == "--version" {
        println!("Keryx agent 0.3.0");
        return Ok(());
    }
    let config = Config::load()?;
    // Stateless: checked before any wallet directory is opened.
    if args[0] == "deposit-auth" && args.len() == 6 {
        deposit::verify_auth(
            &config.network.to_string(),
            &args[1],
            args[2].parse().context("invalid cap")?,
            args[3].parse().context("invalid daily limit")?,
            args[4].parse().context("invalid timestamp")?,
            &args[5],
        )?;
        println!("{}", json!({"ok": true}));
        return Ok(());
    }
    let store = Store::open(&config.data_dir)?;
    match args[0].as_str() {
        "init" if args.len() == 1 => {
            let wallet = store.wallet(config.network, true)?;
            println!(
                "{}",
                json!({"network": config.network.to_string(), "funding_address": wallet.funding_address().to_string()})
            );
        }
        "deposit-info" if args.len() == 1 => {
            // Loading the wallet rebuilds the deposit from its terms and checks the saved address.
            let wallet = store.wallet(config.network, false)?;
            let deposit = wallet.deposit.as_ref().context("this wallet serves no deposit")?;
            println!(
                "{}",
                json!({
                    "network": config.network.to_string(),
                    "funding_address": deposit.address.to_string(),
                    "script_version": store.deposit_terms()?.version(),
                })
            );
        }
        "deposit-init" if args.len() == 3 => {
            // Every new deposit uses the current script, which needs the service float.
            let float = deposit::float_key()?
                .context("set KERYX_AGENT_FLOAT_KEY_FILE: new deposits need the service float")?;
            let mut terms = deposit::Terms {
                user_pubkey: args[1].to_ascii_lowercase(),
                cap_sompi: args[2].parse().context("invalid cap in sompi")?,
                float_pubkey: Some(hex::encode(keryx_inference::escrow_pubkey_of(&float)?)),
                script_version: Some(deposit::SCRIPT_VERSION),
                address: None,
            };
            // Creates the service key, checks the terms, then binds them to this wallet.
            let service = store.wallet(config.network, true)?;
            let built = deposit::Deposit::from_terms(
                &terms,
                &keryx_inference::escrow_pubkey_of(&service.key)?,
                config.network.into(),
            )?;
            terms.address = Some(built.address.to_string());
            store.set_deposit_terms(&terms)?;
            let wallet = store.wallet(config.network, false)?;
            let deposit = wallet.deposit.as_ref().context("the deposit was not saved")?;
            println!(
                "{}",
                json!({
                    "network": config.network.to_string(),
                    "funding_address": deposit.address.to_string(),
                    "user_pubkey": terms.user_pubkey,
                    "service_pubkey": hex::encode(keryx_inference::escrow_pubkey_of(&wallet.key)?),
                    "cap_sompi": terms.cap_sompi,
                    "float_pubkey": terms.float_pubkey,
                    "script_version": terms.version(),
                    "script": hex::encode(&deposit.script),
                })
            );
        }
        "prepare-job" if (2..=3).contains(&args.len()) => {
            let key = &args[1];
            ensure!(
                key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
                "expected a 64-character preparation key"
            );
            let mut bytes = Zeroizing::new(Vec::new());
            std::io::stdin().take(262_145).read_to_end(&mut bytes)?;
            ensure!(bytes.len() <= 262_144, "input too large");
            let input: RequestInput = serde_json::from_slice(&bytes)?;
            input.ensure_allowed()?;
            let expected_model = args
                .get(2)
                .map(|id| id.parse::<RpcHash>())
                .transpose()?
                .map(|hash| hash.as_bytes());
            let canonical = Zeroizing::new(serde_json::to_vec(&input)?);
            let fingerprint = hex::encode(Sha256::digest(&canonical));
            let request = match store.prepared(key)? {
                Some(saved) => {
                    ensure!(
                        saved.prepare_fingerprint.as_ref() == Some(&fingerprint),
                        "the preparation key belongs to a different request"
                    );
                    if let Some(model) = expected_model {
                        ensure!(
                            saved.model_id()? == model,
                            "the saved request uses a different model"
                        );
                    }
                    saved
                }
                None => {
                    let wallet = store.wallet(config.network, false)?;
                    let reserved = store.reserved(&config.network.to_string())?;
                    let node = Node::connect(&config, wallet).await?;
                    let mut request = node.prepare(&input, expected_model, &reserved, true).await?;
                    request.prepare_key = Some(key.clone());
                    request.prepare_fingerprint = Some(fingerprint);
                    store.save(&request)?;
                    request
                }
            };
            ensure!(
                request.network == config.network.to_string(),
                "the saved request belongs to a different network"
            );
            println!(
                "{}",
                json!({"network": request.network, "transaction_id": request.transaction_id.to_string(), "cost_sompi": request.cost_sompi})
            );
        }
        "decode" if args.len() == 2 => {
            let request = store.get(&args[1])?;
            let mut bytes = Vec::new();
            std::io::stdin()
                .take((2 << 20) + 1)
                .read_to_end(&mut bytes)?;
            ensure!(bytes.len() <= 2 << 20, "input too large");
            let status: RelayStatus = serde_json::from_slice(&bytes)?;
            ensure!(
                status.network == request.network
                    && status.transaction_id == request.transaction_id,
                "unexpected network or request ID"
            );
            println!(
                "{}",
                json!({"transaction_id": status.transaction_id.to_string(), "state": status.state, "answer": decrypt(&request, &status, |_| true)?})
            );
        }
        command @ ("prepare" | "prepare-decision")
            if args.len() == 4 || (command == "prepare" && args.len() == 5) =>
        {
            let mut prompt = Zeroizing::new(String::new());
            let file = File::open(&args[2]).context("open the inference input file")?;
            let (decision, max_tokens) = if command == "prepare-decision" {
                let mut bytes = Zeroizing::new(Vec::new());
                file.take(262_145).read_to_end(&mut bytes)?;
                ensure!(bytes.len() <= 262_144, "decision file exceeds 256 KiB");
                (Some(serde_json::from_slice(&bytes)?), 0)
            } else {
                file.take(65_537).read_to_string(&mut prompt)?;
                ensure!(prompt.len() <= 65_536, "prompt file exceeds 64 KiB");
                let limit = args
                    .get(4)
                    .map_or(Ok(256), |arg| arg.parse().context("invalid token limit"))?;
                (None, limit)
            };
            let input = RequestInput {
                tier: args[1].parse().context("invalid model tier")?,
                prompt,
                max_cost: args[3].parse().context("invalid spending cap in sompi")?,
                max_tokens,
                decision,
                augment: None,
            };
            input.ensure_allowed()?;
            let wallet = store.wallet(config.network, false)?;
            let reserved = store.reserved(&config.network.to_string())?;
            let node = Node::connect(&config, wallet).await?;
            let request = node.prepare(&input, None, &reserved, true).await?;
            store.save(&request)?;
            println!(
                "{}",
                json!({"network": request.network, "transaction_id": request.transaction_id.to_string(), "cost_sompi": request.cost_sompi})
            );
        }
        command @ ("export" | "submit" | "result") if args.len() == 2 => {
            let request = store.get(&args[1])?;
            ensure!(
                request.network == config.network.to_string(),
                "select the network of the local request"
            );
            if command == "export" {
                println!("{}", serde_json::to_string(&request.public())?);
                return Ok(());
            }
            let base = relay_base()?;
            let client = relay_client()?;
            let reply = if command == "submit" {
                client
                    .post(format!("{base}/v1/requests"))
                    .json(&request.public())
                    .send()
                    .await?
            } else {
                client
                    .get(format!("{base}/v1/requests/{}", request.transaction_id))
                    .send()
                    .await?
            };
            let status = response_status(reply, &request).await?;
            let answer = decrypt(&request, &status, |_| true)?;
            println!(
                "{}",
                json!({
                    "network": status.network, "transaction_id": status.transaction_id.to_string(), "state": status.state,
                    "answer": answer,
                })
            );
        }
        _ => bail!("{USAGE}"),
    }
    Ok(())
}

#[cfg(test)]
mod prompt_size_tests {
    use super::*;

    #[test]
    fn dense_text_is_counted_by_its_tokens() {
        // Most tokens measured for 12,000 bytes of each, over the chat models of the lineup.
        let repeated = |unit: &str| unit.repeat(12_000 / unit.len());
        for (text, measured) in [
            (repeated("8274619305"), 12_000),
            (repeated("4821.0935,17.2204\n"), 11_900),
            (repeated("a b "), 6_000),
            (repeated("a\n\n\tb "), 10_000),
            (repeated("#$%^&*()[]{}"), 11_500),
        ] {
            assert!(token_estimate(&text) * 100 >= measured * 98, "{:?}", &text[..20]);
        }
        let digits = "7".repeat(40_000);
        assert!(digits.len() < chat_prompt_limit(2, 256));
        assert!(!chat_prompt_fits(&digits, 2, 256, 0));
        assert!(chat_prompt_fits(&digits[..30_000], 2, 256, 0));
        // Ordinary text keeps most of the room.
        let words = "The quick brown fox jumps over the lazy dog near the river bank. ".repeat(920);
        assert!(words.len() > 59_000 && chat_prompt_fits(&words, 2, 256, 256));
    }
}
