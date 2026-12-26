//! Pay-per-request with x402 (protocol version 2): a client without the gateway's API key pays
//! each request in USDC on Base or Solana, through a facilitator that verifies and settles the
//! payment. The gateway pays the Keryx request from its own wallet.
//!
//! Order: the payment is verified before anything is signed, and settled only once an answer
//! is in hand, so a client is never charged for a request that failed.
//!
//! One purchase is one Keryx request, collected once. A purchase is named by the client's
//! `payment-identifier` and its payer, or without an identifier by the payment itself. What was
//! collected is recorded with the Keryx request it paid for, and covers no other request.

use anyhow::{Context, Result, bail, ensure};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE},
};
use keryx_consensus_core::config::params::{
    INFERENCE_ANSWER_PRICE_FACTOR_H19, INFERENCE_PRICE_MIN_TOKENS_H19, INFERENCE_PRICES_H19,
};
use reqwest::Client;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as SyncMutex, Weak},
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, Semaphore},
    time::{sleep, timeout},
};

use self::{
    account::Account,
    chain::{Chain, Verdict},
    proof::Proof,
};
use super::ApiError;
use crate::store;

pub(super) mod account;
mod chain;
pub(super) mod proof;

pub(super) const REQUIRED_HEADER: &str = "payment-required";
pub(super) const SIGNATURE_HEADER: &str = "payment-signature";
pub(super) const RESPONSE_HEADER: &str = "payment-response";
const VERSION: u64 = 2;
const MAX_HEADER: usize = 64 * 1024;
/// USDC has 6 decimals on both networks.
const USDC_DECIMALS: u32 = 6;
/// x402 extension that carries an identifier chosen by the client for one logical request.
const PAYMENT_ID: &str = "payment-identifier";
/// Seconds a payment must outlive the preparation of its request and the longest wait for an
/// answer, to be collected after them.
const SETTLE_MARGIN: u64 = 30;
/// Pauses between tries of a settlement whose outcome is not known.
#[cfg(not(test))]
const SETTLE_PAUSES: [Duration; 3] = [Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(10)];
#[cfg(test)]
const SETTLE_PAUSES: [Duration; 3] = [Duration::from_millis(5); 3];
/// Payments checked with the facilitator at the same time, and how long another one waits.
const VERIFY_SLOTS: usize = 8;
const VERIFY_PATIENCE: Duration = Duration::from_secs(5);
/// How long nothing is sold once the facilitator turned the gateway itself away.
const CLOSED_FOR: Duration = Duration::from_secs(600);
/// How often the facilitator's fees are read again.
const FEES_EVERY: Duration = Duration::from_secs(3600);
/// Seconds a client's clock may be ahead.
const CLOCK_MARGIN: u64 = 600;
/// Answers a payer may leave uncollected within `UNPAID_WINDOW` before being refused.
const UNPAID_LIMIT: usize = 3;
const UNPAID_WINDOW: Duration = Duration::from_secs(24 * 3600);

/// Operator settings, read from the JSON file named by `KERYX_GATEWAY_X402_CONFIG`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// Base URL of the facilitator; PayAI by default.
    #[serde(default = "default_facilitator")]
    facilitator: String,
    /// Fixed USD price of one request, per model id (`keryx-t0` … `keryx-t8`), as a decimal string.
    /// Without it, each request costs its network price plus the facilitator's fee.
    prices_usd: Option<BTreeMap<String, String>>,
    /// USD fee of one settlement; read from the facilitator's price list by default.
    #[serde(default)]
    fees_usd: PerNetwork,
    /// Where USDC is received, per network.
    pay_to: PerNetwork,
    /// Seconds a signed payment stays valid.
    max_timeout_seconds: Option<u64>,
    /// Use Base Sepolia and Solana devnet instead of the main networks.
    #[serde(default)]
    testnet: bool,
    /// JSON-RPC nodes asked about a payment whose settlement is in doubt; public ones by default.
    #[serde(default)]
    rpc: PerNetwork,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PerNetwork {
    base: Option<String>,
    solana: Option<String>,
}

fn default_facilitator() -> String {
    "https://facilitator.payai.network".to_owned()
}

/// One network a client may pay on, with the fixed part of its payment requirements.
#[derive(Clone)]
struct Rail {
    network: &'static str,
    asset: &'static str,
    pay_to: String,
    extra: Value,
    /// Name of its transfers in the facilitator's price list.
    transfer: &'static str,
}

/// Settlement fee of each rail, in USDC units.
#[derive(Clone)]
struct Fees {
    now: Vec<u64>,
    /// The ones before: a payment signed as they changed is still taken.
    before: Vec<u64>,
}

pub(super) struct X402 {
    /// Fixed prices, in USDC units. `None` sells each request at its network price plus the fee.
    prices: Option<BTreeMap<u8, u64>>,
    rails: Vec<Rail>,
    fees: Arc<SyncMutex<Fees>>,
    timeout: u64,
    /// Seconds a new payment must still be valid for.
    validity: u64,
    verifying: Semaphore,
    till: Arc<Till>,
}

/// The facilitator and the record of what was collected.
struct Till {
    client: Client,
    facilitator: String,
    account: Option<Account>,
    /// When the facilitator last turned the gateway away: no credits left, or a bad API key.
    closed: SyncMutex<Option<Instant>>,
    chain: Chain,
    /// `Binding` of each payment key, written before the purchase is run.
    payments: PathBuf,
    /// `Sent` of each purchase whose settlement has no known outcome yet.
    settling: PathBuf,
    /// `Settled` of each purchase.
    settled: PathBuf,
    /// One per purchase being settled.
    locks: SyncMutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Answered requests each payer left uncollected, and since when.
    unpaid: SyncMutex<HashMap<String, (HashSet<String>, Instant)>>,
}

/// The purchase a payment was first presented for.
#[derive(Serialize, Deserialize)]
struct Binding {
    purchase: String,
    /// Digest of the payment as it was sent: a spent one must come back unchanged.
    payment: String,
    /// Digest of the identifier it came with.
    id: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Payment {
    payload: Value,
    requirements: Value,
    payer: Option<String>,
}

/// A payment sent for settlement, for the Keryx request `request`.
#[derive(Serialize, Deserialize)]
struct Sent {
    request: String,
    payment: Payment,
    /// Unix time of the first try.
    at: u64,
    /// The transaction the facilitator named without confirming it.
    transaction: Option<String>,
}

/// What was collected for the Keryx request `request`.
#[derive(Serialize, Deserialize)]
struct Settled {
    request: String,
    receipt: String,
}

/// The facilitator's answer to a settlement.
enum Outcome {
    Collected(String),
    /// Refused as it was checked, before anything was sent to the chain.
    Refused(String),
    /// Anything else, with the transaction it names.
    Doubtful(Option<String>),
}

/// How far a payment got.
enum Progress {
    Collected(String),
    /// It can no longer be collected. `blame` when the payer made it so.
    Lost { reply: Option<String>, blame: bool },
    Open,
}

/// An admitted payment.
pub(super) struct Verified {
    /// Purchase key, and idempotency key of the Keryx request.
    pub(super) key: String,
    /// Found valid by the facilitator, and settled once the answer is ready. `None` when a payment
    /// was already sent for this purchase: only its saved request may be answered.
    payment: Option<Payment>,
}

impl X402 {
    /// Reads the settings and asks the facilitator what it needs for Solana. `wait` is the longest
    /// time an answer is waited for.
    pub(super) async fn load(path: &str, data_dir: PathBuf, wait: Duration, account: Option<Account>) -> Result<Self> {
        let settings: Settings = serde_json::from_slice(
            &fs::read(path).with_context(|| format!("read the x402 settings at {path}"))?,
        )
        .context("parse the x402 settings")?;
        let [base_rpc, solana_rpc] = if settings.testnet {
            ["https://sepolia.base.org", "https://api.devnet.solana.com"]
        } else {
            ["https://base-rpc.publicnode.com", "https://api.mainnet-beta.solana.com"]
        };
        let base_rpc = settings.rpc.base.unwrap_or_else(|| base_rpc.to_owned());
        let solana_rpc = settings.rpc.solana.unwrap_or_else(|| solana_rpc.to_owned());
        ensure!(
            [&settings.facilitator, &base_rpc, &solana_rpc].into_iter().all(|url| {
                url.starts_with("https://")
                    || url.starts_with("http://127.0.0.1")
                    || url.starts_with("http://localhost")
            }),
            "the x402 facilitator and RPC nodes must be https URLs"
        );
        let validity = super::native::PREPARE_WAIT.as_secs() + wait.as_secs() + SETTLE_MARGIN;
        // As much again for the client to sign and send.
        let shortest = validity + SETTLE_MARGIN;
        let timeout = settings.max_timeout_seconds.unwrap_or(shortest.max(300));
        ensure!(
            (shortest..=3600).contains(&timeout),
            "max_timeout_seconds must be between {shortest} (KERYX_GATEWAY_WAIT_SECONDS plus a margin) and 3600"
        );
        let mut prices = settings.prices_usd.is_some().then(BTreeMap::new);
        for (model, usd) in settings.prices_usd.iter().flatten() {
            let tier = model
                .strip_prefix("keryx-t")
                .and_then(|tier| tier.parse::<u8>().ok())
                .with_context(|| format!("unknown model {model} in prices_usd"))?;
            let units = usdc_units(usd).with_context(|| format!("price of {model}"))?;
            prices.get_or_insert_default().insert(tier, units);
        }
        ensure!(
            prices.as_ref().is_none_or(|prices| !prices.is_empty()),
            "set at least one price in prices_usd, or leave it out to sell at the network's prices"
        );
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let facilitator = settings.facilitator.trim_end_matches('/').to_owned();
        let (base, solana) = if settings.testnet {
            (
                ("eip155:84532", "0x036CbD53842c5426634e7929541eC2318f3dCF7e", "USDC"),
                ("solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1", "4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU"),
            )
        } else {
            (
                ("eip155:8453", "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913", "USD Coin"),
                ("solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp", "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"),
            )
        };
        let mut rails = Vec::new();
        if let Some(pay_to) = settings.pay_to.base {
            ensure!(
                pay_to.len() == 42
                    && pay_to.starts_with("0x")
                    && pay_to[2..].bytes().all(|b| b.is_ascii_hexdigit()),
                "pay_to.base must be a 0x EVM address"
            );
            rails.push(Rail {
                network: base.0,
                asset: base.1,
                pay_to,
                // EIP-712 domain of the USDC contract, signed by the client.
                extra: json!({ "name": base.2, "version": "2", "assetTransferMethod": "eip3009" }),
                transfer: "eip3009",
            });
        }
        if let Some(pay_to) = settings.pay_to.solana {
            ensure!(
                (32..=44).contains(&pay_to.len())
                    && pay_to.bytes().all(|b| b.is_ascii_alphanumeric() && !b"0OIl".contains(&b)),
                "pay_to.solana must be a base58 Solana address"
            );
            // The facilitator pays the Solana fee and must be named in the requirements.
            let mut request = client.get(format!("{facilitator}/supported"));
            if let Some(account) = &account {
                request = request.bearer_auth(account.token(super::unix_now()));
            }
            let supported: Value = request
                .send()
                .await
                .context("reach the x402 facilitator")?
                .error_for_status()
                .context("the x402 facilitator refused the gateway; check its API key")?
                .json()
                .await
                .context("read the facilitator's supported networks")?;
            let kind = supported["kinds"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|kind| {
                    kind["x402Version"] == VERSION
                        && kind["scheme"] == "exact"
                        && kind["network"] == solana.0
                })
                .context("the facilitator does not settle Solana payments")?;
            let fee_payer = kind["extra"]["feePayer"]
                .as_str()
                .context("the facilitator names no Solana fee payer")?;
            let mut extra = json!({ "feePayer": fee_payer });
            if let Some(versions) = kind["extra"].get("transactionVersions") {
                extra["transactionVersions"] = versions.clone();
            }
            rails.push(Rail {
                network: solana.0,
                asset: solana.1,
                pay_to,
                extra,
                transfer: "svm_transfer",
            });
        }
        ensure!(!rails.is_empty(), "set pay_to.base, pay_to.solana or both");
        let set = |network: &str| match network.starts_with("solana:") {
            true => settings.fees_usd.solana.as_deref(),
            false => settings.fees_usd.base.as_deref(),
        };
        let now = if prices.is_some() {
            vec![0; rails.len()]
        } else if rails.iter().all(|rail| set(rail.network).is_some()) {
            rails
                .iter()
                .map(|rail| set(rail.network).and_then(fee_units).context("invalid amount in fees_usd"))
                .collect::<Result<_>>()?
        } else {
            listed_fees(&client, &facilitator, &rails).await.context(
                "read the settlement fees of the x402 facilitator; set fees_usd for each network if it lists none",
            )?
        };
        let listed = prices.is_none() && !rails.iter().all(|rail| set(rail.network).is_some());
        let fees = Arc::new(SyncMutex::new(Fees { before: now.clone(), now }));
        if listed {
            tokio::spawn(follow_fees(Arc::downgrade(&fees), client.clone(), facilitator.clone(), rails.clone()));
        }
        let till = Till {
            chain: Chain { client: client.clone(), base: base_rpc, solana: solana_rpc },
            client,
            facilitator,
            account,
            closed: SyncMutex::default(),
            payments: data_dir.join("x402-payments"),
            settling: data_dir.join("x402-settling"),
            settled: data_dir.join("x402-settled"),
            locks: SyncMutex::default(),
            unpaid: SyncMutex::default(),
        };
        for dir in [&till.payments, &till.settling, &till.settled] {
            fs::create_dir_all(dir)?;
        }
        Ok(Self {
            prices,
            rails,
            fees,
            timeout,
            validity,
            verifying: Semaphore::new(VERIFY_SLOTS),
            till: Arc::new(till),
        })
    }

    /// Fixed USD price of a model, for the model list.
    pub(super) fn price_usd(&self, tier: u8) -> Option<String> {
        self.prices.as_ref()?.get(&tier).map(|units| usd_text(*units))
    }

    /// What makes the price of a request to a model sold at its network price.
    pub(super) fn terms(&self, model_id: &str) -> Option<Value> {
        if self.prices.is_some() {
            return None;
        }
        let (_, price) = INFERENCE_PRICES_H19.iter().find(|(id, _)| hex::encode(id) == model_id)?;
        // The network counts in 1e-8 USD per 1 000 tokens.
        let million = price * 10;
        let fees: BTreeMap<_, _> =
            self.rails.iter().zip(self.fees().now).map(|(rail, fee)| (rail.network, usd_text(fee))).collect();
        Some(json!({
            "usd_per_million_prompt_tokens": usd_text(million),
            "usd_per_million_answer_tokens": usd_text(million * INFERENCE_ANSWER_PRICE_FACTOR_H19),
            "minimum_prompt_tokens": INFERENCE_PRICE_MIN_TOKENS_H19,
            "payment_fee_usd": fees,
        }))
    }

    /// Price of a request to `tier` before fees, in USDC units; `network` is what the network asks.
    pub(super) fn price(&self, tier: u8, network: Option<u64>) -> Result<u64, ApiError> {
        match &self.prices {
            Some(prices) => prices.get(&tier).copied(),
            None => network,
        }
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "model_not_for_sale",
                "This request cannot be paid for with x402 on this gateway.",
            )
        })
    }

    fn fees(&self) -> Fees {
        self.fees.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    fn requirements(&self, price: u64, fees: &[u64]) -> Vec<Value> {
        self.rails
            .iter()
            .zip(fees)
            .map(|(rail, fee)| {
                json!({
                    "scheme": "exact", "network": rail.network, "amount": (price + fee).to_string(),
                    "asset": rail.asset, "payTo": rail.pay_to,
                    "maxTimeoutSeconds": self.timeout, "extra": rail.extra,
                })
            })
            .collect()
    }

    /// The 402 reply listing what a request of this `price` costs on each network.
    fn payment_required(&self, price: u64, url: &str, reason: &'static str) -> ApiError {
        let accepts = self.requirements(price, &self.fees().now);
        let required = json!({
            "x402Version": VERSION,
            "error": reason,
            "resource": { "url": url, "description": "Keryx inference request", "mimeType": "application/json" },
            "accepts": accepts,
            "extensions": { PAYMENT_ID: {
                "info": { "required": false },
                "schema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "properties": {
                        "required": { "type": "boolean" },
                        "id": { "type": "string", "minLength": 16, "maxLength": 128 },
                    },
                    "required": ["required"],
                },
            } },
        });
        let mut error = ApiError::new(StatusCode::PAYMENT_REQUIRED, "payment_required", reason);
        error.payment_required = Some(STANDARD.encode(required.to_string()));
        error
    }

    /// Checks the client's payment against this request's price, then with the facilitator. `keeps`
    /// tells whether the Keryx request of a purchase is still kept.
    pub(super) async fn verify(
        &self,
        headers: &HeaderMap,
        price: u64,
        url: &str,
        keeps: impl Fn(&str) -> Result<bool, ApiError>,
    ) -> Result<Verified, ApiError> {
        let Some(signature) = headers.get(SIGNATURE_HEADER) else {
            return Err(self.payment_required(price, url, "Pay for this request with x402."));
        };
        let payload: Value = signature
            .to_str()
            .ok()
            .filter(|text| text.len() <= MAX_HEADER)
            .and_then(|text| STANDARD.decode(text).or_else(|_| URL_SAFE.decode(text)).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| ApiError::invalid("PAYMENT-SIGNATURE must be base64-encoded JSON."))?;
        if payload["x402Version"] != VERSION {
            return Err(self.payment_required(price, url, "Only x402 version 2 is accepted."));
        }
        let id = payment_id(&payload)?.map(str::to_owned);
        let accepted = &payload["accepted"];
        let network = accepted["network"].as_str().unwrap_or_default();
        if !self.rails.iter().any(|rail| rail.network == network) {
            return Err(self.payment_required(price, url, "The payment is not on one of the listed networks."));
        }
        let proof = Proof::read(network, &payload["payload"]).ok_or_else(|| {
            ApiError::invalid("The payment must be exactly an EIP-3009 authorization on Base, or a transaction on Solana.")
        })?;
        // A payment that may be spent already is not checked again: it only leads to the purchase
        // it was first presented for, whatever the prices are now.
        let resume = || match self.till.resume(&proof, id.as_deref())? {
            Some(key) if !keeps(&key)? => Err(answer_gone()),
            found => Ok(found.map(|key| Verified { key, payment: None })),
        };
        if let Some(verified) = resume()? {
            return Ok(verified);
        }
        // The client names the requirements it paid against: they must be exactly one of ours.
        let fees = self.fees();
        let requirements = self
            .requirements(price, &fees.now)
            .into_iter()
            .chain(self.requirements(price, &fees.before))
            .find(|ours| {
                ["scheme", "network", "amount", "asset", "payTo"]
                    .iter()
                    .all(|field| accepted[field] == ours[field])
            })
            .ok_or_else(|| {
                self.payment_required(price, url, "The payment does not match this request's price.")
            })?;
        let bound = self.till.binding(&proof.key)?.map(|bound| bound.purchase);
        // Once its Keryx request is made, a payment is taken as it is.
        let made = bound.as_deref().map(&keeps).transpose()?.unwrap_or(false);
        if let Some(end) = proof.valid_before
            && !made
        {
            let now = super::unix_now();
            if end < now + self.validity || end > now + self.timeout + CLOCK_MARGIN {
                return Err(self.payment_required(
                    price,
                    url,
                    "The payment must be valid for maxTimeoutSeconds, no less and no more.",
                ));
            }
        }
        if !made && self.till.closed() {
            return Err(payments_closed());
        }
        let mut payment = Payment { payload, requirements, payer: None };
        let reply = {
            let slot = timeout(VERIFY_PATIENCE, self.verifying.acquire()).await;
            let Ok(Ok(_slot)) = slot else {
                return Err(ApiError::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "gateway_busy",
                    "The gateway is checking other payments. Nothing was charged; retry shortly.",
                ));
            };
            self.till.call("verify", &payment).await
        }
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "facilitator_unavailable",
                "The x402 facilitator could not be reached. Nothing was charged.",
            )
        })?;
        if reply["isValid"] != true {
            // It may have been collected while it was being checked.
            if let Some(verified) = resume()? {
                return Ok(verified);
            }
            if self.till.closed() {
                return Err(payments_closed());
            }
            return Err(self.payment_required(price, url, "The facilitator refused the payment."));
        }
        // The check itself takes time.
        if !made && proof.valid_before.is_some_and(|end| end < super::unix_now() + self.validity) {
            return Err(self.payment_required(price, url, "The payment expires too soon. Sign a new one."));
        }
        // EVM addresses are the same in any case; Solana ones are not.
        payment.payer = reply["payer"].as_str().filter(|payer| !payer.is_empty()).map(|payer| {
            if payer.starts_with("0x") { payer.to_ascii_lowercase() } else { payer.to_owned() }
        });
        let purchase = match (bound, &id, &payment.payer) {
            (Some(purchase), _, _) => purchase,
            (None, None, _) => proof.key.clone(),
            (None, Some(id), Some(payer)) => key(&format!("{PAYMENT_ID}\0{payer}\0{id}")),
            (None, Some(_), None) => {
                return Err(ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    "payer_unknown",
                    "The facilitator did not name the payer, so the payment identifier cannot be used. Nothing was charged.",
                ));
            }
        };
        if payment.payer.as_deref().is_some_and(|payer| self.till.owes(payer)) && !keeps(&purchase)? {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "payer_refused",
                "Several answers to this payer could not be collected. Nothing was charged; retry in a day.",
            ));
        }
        let key = self.till.bind(&proof, id.as_deref(), purchase)?;
        Ok(Verified { payment: Some(payment), key })
    }

    /// Collects a purchase once the answer of the Keryx request `request` is ready. It is collected
    /// once, whichever payment is presented: later calls get the first settlement back. Runs to its
    /// end even if the client goes away, so that the outcome is always recorded.
    pub(super) async fn settle(&self, verified: Verified, request: &str) -> Result<String, ApiError> {
        let till = self.till.clone();
        let request = request.to_owned();
        tokio::spawn(async move { till.settle(&verified.key, verified.payment, request).await })
            .await
            .map_err(|_| ApiError::internal())?
    }
}

impl Till {
    fn binding(&self, payment: &str) -> Result<Option<Binding>, ApiError> {
        read(&self.payments.join(payment))
    }

    /// The purchase of a payment that was already sent for settlement, or whose purchase was
    /// settled with another one.
    fn resume(&self, proof: &Proof, id: Option<&str>) -> Result<Option<String>, ApiError> {
        let Some(bound) = self.binding(&proof.key)? else { return Ok(None) };
        if bound.id != id.map(key) {
            return Err(reused());
        }
        let started = bound.payment == proof.digest
            && (read::<Settled>(&self.settled.join(&bound.purchase))?.is_some()
                || read::<Sent>(&self.settling.join(&bound.purchase))?.is_some());
        Ok(started.then_some(bound.purchase))
    }

    /// Ties a payment to the first purchase it is presented for, and returns that purchase.
    fn bind(&self, proof: &Proof, id: Option<&str>, purchase: String) -> Result<String, ApiError> {
        let binding = Binding { purchase, payment: proof.digest.clone(), id: id.map(key) };
        let bytes = serde_json::to_vec(&binding).map_err(|_| ApiError::internal())?;
        if store::persist(&self.payments.join(&proof.key), &bytes).is_ok() {
            return Ok(binding.purchase);
        }
        // The same payment was presented at the same moment: the first one decides.
        let first = self.binding(&proof.key)?.ok_or_else(ApiError::internal)?;
        if first.id != binding.id {
            return Err(reused());
        }
        Ok(first.purchase)
    }

    fn unpaid(&self) -> std::sync::MutexGuard<'_, HashMap<String, (HashSet<String>, Instant)>> {
        self.unpaid.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn owes(&self, payer: &str) -> bool {
        self.unpaid()
            .get(payer)
            .is_some_and(|(requests, since)| requests.len() >= UNPAID_LIMIT && since.elapsed() < UNPAID_WINDOW)
    }

    fn mark(&self, payer: Option<&str>, request: &str, paid: bool) {
        let Some(payer) = payer else { return };
        let mut unpaid = self.unpaid();
        if paid {
            if let Some((requests, _)) = unpaid.get_mut(payer) {
                requests.remove(request);
            }
            return;
        }
        unpaid.retain(|_, (_, since)| since.elapsed() < UNPAID_WINDOW);
        let (requests, _) = unpaid.entry(payer.to_owned()).or_insert_with(|| (HashSet::new(), Instant::now()));
        requests.insert(request.to_owned());
    }

    async fn settle(&self, key: &str, mut payment: Option<Payment>, request: String) -> Result<String, ApiError> {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            locks.retain(|_, lock| Arc::strong_count(lock) > 1);
            locks.entry(key.to_owned()).or_default().clone()
        };
        let _guard = lock.lock().await;
        for dir in [&self.payments, &self.settling, &self.settled] {
            store::prune(dir, store::RETENTION);
        }
        let settled = self.settled.join(key);
        if let Some(done) = read::<Settled>(&settled)?.filter(|done| done.request == request) {
            return Ok(done.receipt);
        }
        // A payment whose outcome is unknown comes before any newer one, which is used only once
        // the first is known to be lost.
        let settling = self.settling.join(key);
        let mut earlier = read::<Sent>(&settling)?.filter(|sent| sent.request == request);
        let mut refusal = None;
        loop {
            let doubtful = earlier.is_some();
            let mut sent = match (earlier.take(), payment.take()) {
                (Some(sent), newer) => {
                    payment = newer;
                    sent
                }
                (None, Some(payment)) => {
                    let sent = Sent { request: request.clone(), payment, at: super::unix_now(), transaction: None };
                    write(&settling, &sent)?;
                    sent
                }
                (None, None) => return Err(refusal.unwrap_or_else(answer_gone)),
            };
            match self.pursue(&mut sent, doubtful, &settling).await? {
                Progress::Collected(receipt) => {
                    self.mark(sent.payment.payer.as_deref(), &request, true);
                    // Without this record the payment stays marked as sent, and is never replaced.
                    if write(&settled, &Settled { request, receipt: receipt.clone() }).is_ok() {
                        let _ = fs::remove_file(&settling);
                    }
                    return Ok(receipt);
                }
                Progress::Lost { reply, blame } => {
                    if blame {
                        self.mark(sent.payment.payer.as_deref(), &request, false);
                    }
                    let _ = fs::remove_file(&settling);
                    let mut error = ApiError::new(
                        StatusCode::PAYMENT_REQUIRED,
                        "payment_not_settled",
                        "The payment could not be collected; the answer is withheld.",
                    );
                    error.payment_response = reply;
                    refusal = Some(error);
                }
                Progress::Open => {
                    // Sent and not confirmed: counted until it is.
                    if sent.transaction.is_some() {
                        self.mark(sent.payment.payer.as_deref(), &request, false);
                    }
                    return Err(ApiError::new(
                        StatusCode::BAD_GATEWAY,
                        "settlement_unconfirmed",
                        "The settlement is not confirmed yet. Retry with the same payment, or with the same payment identifier: the request is not charged twice.",
                    ));
                }
            }
        }
    }

    /// Tries a payment until its outcome is known, or for a few tries. Once in doubt, only its
    /// chain tells whether it was collected.
    async fn pursue(&self, sent: &mut Sent, mut doubtful: bool, settling: &Path) -> Result<Progress, ApiError> {
        let mut pauses = SETTLE_PAUSES.iter();
        loop {
            if doubtful {
                let now = super::unix_now();
                let verdict = self.chain.verdict(&sent.payment, sent.at, sent.transaction.as_deref(), now).await;
                match verdict {
                    Verdict::Paid(transaction) => {
                        let receipt = json!({
                            "success": true, "transaction": transaction,
                            "network": sent.payment.requirements["network"], "payer": sent.payment.payer,
                        });
                        return Ok(Progress::Collected(STANDARD.encode(receipt.to_string())));
                    }
                    Verdict::Diverted => return Ok(Progress::Lost { reply: None, blame: true }),
                    Verdict::Expired => {
                        return Ok(Progress::Lost { reply: None, blame: sent.transaction.is_some() });
                    }
                    Verdict::Open => {}
                }
            }
            match self.collect(&sent.payment).await {
                Outcome::Collected(receipt) => return Ok(Progress::Collected(receipt)),
                Outcome::Refused(reply) if !doubtful => {
                    return Ok(Progress::Lost { reply: Some(reply), blame: true });
                }
                Outcome::Doubtful(Some(transaction)) => {
                    sent.transaction = Some(transaction);
                    write(settling, sent)?;
                }
                Outcome::Refused(_) | Outcome::Doubtful(None) => {}
            }
            doubtful = true;
            let Some(pause) = pauses.next().filter(|_| !self.closed()) else { return Ok(Progress::Open) };
            sleep(*pause).await;
        }
    }

    async fn collect(&self, payment: &Payment) -> Outcome {
        let Some(reply) = self.call("settle", payment).await else { return Outcome::Doubtful(None) };
        let transaction = reply["transaction"].as_str().filter(|transaction| !transaction.is_empty());
        let encoded = STANDARD.encode(reply.to_string());
        match reply["success"].as_bool() {
            Some(true) => Outcome::Collected(encoded),
            Some(false) if transaction.is_none() && refused_unsent(reply["errorReason"].as_str().unwrap_or_default()) => {
                Outcome::Refused(encoded)
            }
            _ => {
                eprintln!("keryx-gateway: x402 settlement not confirmed: {}", reply["errorReason"]);
                Outcome::Doubtful(transaction.map(str::to_owned))
            }
        }
    }

    fn closed(&self) -> bool {
        let closed = self.closed.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        closed.is_some_and(|since| since.elapsed() < CLOSED_FOR)
    }

    /// The facilitator's reply, or `None` when there is none to read.
    async fn call(&self, path: &str, payment: &Payment) -> Option<Value> {
        let body = json!({
            "x402Version": VERSION,
            "paymentPayload": payment.payload,
            "paymentRequirements": payment.requirements,
        });
        let mut request = self.client.post(format!("{}/{path}", self.facilitator)).json(&body);
        if let Some(account) = &self.account {
            request = request.bearer_auth(account.token(super::unix_now()));
        }
        let response = request.send().await.ok()?;
        let status = response.status();
        let bytes = crate::relay_body(response).await.ok()?;
        if turned_away(status, &bytes) {
            eprintln!(
                "keryx-gateway: the x402 facilitator refuses this gateway ({status}): out of credits, or a wrong API key. No sale for {} minutes.",
                CLOSED_FOR.as_secs() / 60
            );
            *self.closed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
        }
        serde_json::from_slice(&bytes).ok()
    }
}

/// A record still within its retention. One that cannot be read is an error, never an absence.
fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, ApiError> {
    store::fresh(path)
        .and_then(|text| Ok(text.map(|text| serde_json::from_str(&text)).transpose()?))
        .map_err(|error| {
            eprintln!("keryx-gateway: an x402 record cannot be read: {error:#}");
            ApiError::internal()
        })
}

fn write(path: &Path, record: &impl Serialize) -> Result<(), ApiError> {
    serde_json::to_vec(record)
        .map_err(anyhow::Error::from)
        .and_then(|bytes| store::replace(path, &bytes))
        .map_err(|_| ApiError::internal())
}

/// Whether the facilitator refuses the gateway rather than one payment.
fn turned_away(status: StatusCode, body: &[u8]) -> bool {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::PAYMENT_REQUIRED => true,
        StatusCode::FORBIDDEN => {
            let body = String::from_utf8_lossy(body);
            ["api_key", "exhausted"].iter().any(|reason| body.contains(reason))
        }
        _ => false,
    }
}

fn payments_closed() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "payments_unavailable",
        "This gateway cannot collect payments for now. Nothing was charged; retry later.",
    )
}

/// Whether a refusal without a transaction can only come from the checks made before sending. Any
/// other may hide a payment that was sent, and is looked up on the chain.
fn refused_unsent(reason: &str) -> bool {
    ["insufficient_balance", "insufficient_funds", "valid_before", "invalid_signature"]
        .iter()
        .any(|end| reason.ends_with(end))
}

fn reused() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "payment_reused",
        "This payment was first sent with another payment identifier. Send it unchanged.",
    )
}

/// The refusal of a spent payment whose request is no longer kept.
fn answer_gone() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "payment_spent",
        "This payment was already used, and its answer is no longer kept. Sign a new one.",
    )
}

fn key(text: &str) -> String {
    format!("x402-{}", hex::encode(Sha256::digest(text.as_bytes())))
}

/// The identifier the client chose for this request, if any.
fn payment_id(payload: &Value) -> Result<Option<&str>, ApiError> {
    let id = &payload["extensions"][PAYMENT_ID]["info"]["id"];
    if id.is_null() {
        return Ok(None);
    }
    id.as_str()
        .filter(|id| {
            (16..=128).contains(&id.len())
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        })
        .map(Some)
        .ok_or_else(|| {
            ApiError::invalid("The payment identifier must be 16 to 128 letters, digits, hyphens or underscores.")
        })
}

/// Serialization with sorted keys, so the same payment always gives the same key.
fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<_, _> = map.iter().map(|(k, v)| (k, canonical(v))).collect();
            let fields: Vec<_> = sorted
                .into_iter()
                .map(|(k, v)| format!("{}:{v}", Value::String(k.clone())))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(items) => format!("[{}]", items.iter().map(canonical).collect::<Vec<_>>().join(",")),
        other => other.to_string(),
    }
}

/// A decimal USD amount ("0.05") in USDC base units (50000).
fn usdc_units(usd: &str) -> Result<u64> {
    let (whole, fraction) = usd.split_once('.').unwrap_or((usd, ""));
    ensure!(
        !whole.is_empty()
            && whole.bytes().all(|b| b.is_ascii_digit())
            && fraction.bytes().all(|b| b.is_ascii_digit())
            && fraction.len() <= USDC_DECIMALS as usize,
        "{usd} is not a USD amount with at most {USDC_DECIMALS} decimals"
    );
    let units = whole
        .parse::<u64>()?
        .checked_mul(10u64.pow(USDC_DECIMALS))
        .and_then(|units| {
            units.checked_add(format!("{fraction:0<6}").parse::<u64>().ok()?)
        })
        .context("price too large")?;
    if units == 0 {
        bail!("a price must be above zero");
    }
    Ok(units)
}

/// USDC units of a settlement fee, rounded up. Unlike a price, it may be zero.
fn fee_units(usd: &str) -> Option<u64> {
    let units = usd.parse::<f64>().ok()? * 10f64.powi(USDC_DECIMALS as i32);
    // No settlement costs a dollar: such a list is wrong.
    (0.0..1_000_000.0).contains(&units).then(|| (units - 1e-6).ceil().max(0.0) as u64)
}

/// The fee of each rail in the facilitator's price list.
async fn listed_fees(client: &Client, facilitator: &str, rails: &[Rail]) -> Result<Vec<u64>> {
    let list: Value =
        client.get(format!("{facilitator}/pricing")).send().await?.error_for_status()?.json().await?;
    rails
        .iter()
        .map(|rail| {
            list["rates"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|rate| {
                    rate["scheme"] == "exact"
                        && rate["network"] == rail.network
                        && rate["transferMethod"] == rail.transfer
                })
                .and_then(|rate| fee_units(rate["usd"].as_str()?))
                .with_context(|| format!("no fee listed for {}", rail.network))
        })
        .collect()
}

/// Keeps the fees up to date for as long as they are used. A list that cannot be read changes nothing.
async fn follow_fees(fees: Weak<SyncMutex<Fees>>, client: Client, facilitator: String, rails: Vec<Rail>) {
    loop {
        sleep(FEES_EVERY).await;
        let Some(fees) = fees.upgrade() else { return };
        match listed_fees(&client, &facilitator, &rails).await {
            Ok(now) => {
                let mut fees = fees.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                fees.before = std::mem::replace(&mut fees.now, now);
            }
            Err(error) => eprintln!("keryx-gateway: the x402 settlement fees could not be read: {error:#}"),
        }
    }
}

fn usd_text(units: u64) -> String {
    let fraction = format!("{:06}", units % 1_000_000);
    let fraction = fraction.trim_end_matches('0');
    format!("{}.{fraction:0<2}", units / 1_000_000)
}

/// Absolute URL of the paid resource, as the client reached it; the bare path without a usable Host.
pub(super) fn resource_url(headers: &HeaderMap, path: &str) -> String {
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .filter(|host| {
            !host.is_empty()
                && host.len() <= 255
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
        });
    let Some(host) = host else {
        return path.to_owned();
    };
    let https = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|proto| proto.eq_ignore_ascii_case("https"));
    // Where a reverse proxy serves the gateway, such as `/x402`.
    let prefix = headers
        .get("x-forwarded-prefix")
        .and_then(|value| value.to_str().ok())
        .filter(|prefix| {
            prefix.len() <= 64
                && prefix.starts_with('/')
                && !prefix.ends_with('/')
                && prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_/".contains(&b))
        })
        .unwrap_or_default();
    format!("{}://{host}{prefix}{path}", if https { "https" } else { "http" })
}

/// Header value from base64 text; none for an empty one.
pub(super) fn header(value: &str) -> Option<HeaderValue> {
    if value.is_empty() {
        return None;
    }
    HeaderValue::from_str(value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_read_as_usdc_units() {
        assert_eq!(usdc_units("0.05").unwrap(), 50_000);
        assert_eq!(usdc_units("1").unwrap(), 1_000_000);
        assert_eq!(usdc_units("0.000001").unwrap(), 1);
        for bad in ["", "0", "0.0000001", "1e2", "-1", "0,05", ".5", "1.2.3"] {
            assert!(usdc_units(bad).is_err(), "{bad} was accepted");
        }
        for (usd, units) in [("0", 0), ("0.00133", 1_330), ("0.0000011", 2)] {
            assert_eq!(fee_units(usd), Some(units));
        }
        for bad in ["", "-0.1", "1", "NaN", "inf"] {
            assert_eq!(fee_units(bad), None, "{bad} was accepted");
        }
        assert_eq!(usd_text(50_000), "0.05");
        assert_eq!(usd_text(1_000_000), "1.00");
        assert_eq!(usd_text(1_250_000), "1.25");
    }

    #[test]
    fn the_resource_url_is_absolute_when_the_host_is_known() {
        let path = "/v1/chat/completions";
        let mut headers = HeaderMap::new();
        assert_eq!(resource_url(&headers, path), path);
        headers.insert("host", HeaderValue::from_static("127.0.0.1:8788"));
        assert_eq!(resource_url(&headers, path), "http://127.0.0.1:8788/v1/chat/completions");
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        headers.insert("host", HeaderValue::from_static("gw.example.com"));
        assert_eq!(resource_url(&headers, path), "https://gw.example.com/v1/chat/completions");
        headers.insert("x-forwarded-prefix", HeaderValue::from_static("/x402"));
        assert_eq!(resource_url(&headers, path), "https://gw.example.com/x402/v1/chat/completions");
        for bad in ["x402", "/x402/", "/a?b"] {
            headers.insert("x-forwarded-prefix", HeaderValue::from_static(bad));
            assert_eq!(resource_url(&headers, path), "https://gw.example.com/v1/chat/completions");
        }
        headers.insert("host", HeaderValue::from_static("evil.com/x?"));
        assert_eq!(resource_url(&headers, path), path);
    }

    #[test]
    fn payment_identifiers_are_checked() {
        let with = |id: Value| json!({ "extensions": { PAYMENT_ID: { "info": { "required": false, "id": id } } } });
        assert_eq!(payment_id(&json!({})).unwrap(), None);
        assert_eq!(payment_id(&with(Value::Null)).unwrap(), None);
        let id = "pay_7d5d747be160e280504c099d984bcfe0";
        assert_eq!(payment_id(&with(id.into())).unwrap(), Some(id));
        for bad in [json!("short"), json!("a".repeat(129)), json!("sixteen chars ok?"), json!(7)] {
            assert!(payment_id(&with(bad.clone())).is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn the_same_payment_gives_the_same_key_whatever_the_field_order() {
        let a: Value = serde_json::from_str(r#"{"b":1,"a":{"y":2,"x":[3,{"q":1,"p":2}]}}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{"a":{"x":[3,{"p":2,"q":1}],"y":2},"b":1}"#).unwrap();
        assert_eq!(canonical(&a), canonical(&b));
        let c: Value = serde_json::from_str(r#"{"a":{"x":[{"p":2,"q":1},3],"y":2},"b":1}"#).unwrap();
        assert_ne!(canonical(&a), canonical(&c));
    }
}
