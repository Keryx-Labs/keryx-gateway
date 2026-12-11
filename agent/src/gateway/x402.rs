//! Pay-per-request with x402 (protocol version 2): a client without the gateway's API key pays
//! each request in USDC on Base or Solana, through a facilitator that verifies and settles the
//! payment. The gateway pays the Keryx request from its own wallet.
//!
//! Order: the payment is verified before anything is signed, and settled only once an answer
//! is in hand, so a client is never charged for a request that failed.

use anyhow::{Context, Result, bail, ensure};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE},
};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::PathBuf, time::Duration};

use super::ApiError;

pub(super) const REQUIRED_HEADER: &str = "payment-required";
pub(super) const SIGNATURE_HEADER: &str = "payment-signature";
pub(super) const RESPONSE_HEADER: &str = "payment-response";
const VERSION: u64 = 2;
const MAX_HEADER: usize = 64 * 1024;
/// USDC has 6 decimals on both networks.
const USDC_DECIMALS: u32 = 6;

/// Operator settings, read from the JSON file named by `KERYX_GATEWAY_X402_CONFIG`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// Base URL of the facilitator; PayAI by default.
    #[serde(default = "default_facilitator")]
    facilitator: String,
    /// USD price of one request, per model id (`keryx-t0` … `keryx-t7`), as a decimal string.
    prices_usd: BTreeMap<String, String>,
    /// Where USDC is received, per network.
    pay_to: PayTo,
    /// Seconds a signed payment stays valid.
    #[serde(default = "default_timeout")]
    max_timeout_seconds: u64,
    /// Use Base Sepolia and Solana devnet instead of the main networks.
    #[serde(default)]
    testnet: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PayTo {
    base: Option<String>,
    solana: Option<String>,
}

fn default_facilitator() -> String {
    "https://facilitator.payai.network".to_owned()
}

fn default_timeout() -> u64 {
    300
}

/// One network a client may pay on, with the fixed part of its payment requirements.
#[derive(Clone)]
struct Rail {
    network: &'static str,
    asset: &'static str,
    pay_to: String,
    extra: Value,
}

pub(super) struct X402 {
    client: Client,
    facilitator: String,
    prices: BTreeMap<u8, u64>,
    rails: Vec<Rail>,
    timeout: u64,
    settled_dir: PathBuf,
}

/// A payment the facilitator found valid, waiting for the answer before it is settled.
pub(super) struct Verified {
    payload: Value,
    requirements: Value,
    /// Idempotency key of the Keryx request: one payment, one request.
    pub(super) key: String,
}

impl X402 {
    /// Reads the settings and asks the facilitator what it needs for Solana.
    pub(super) async fn load(path: &str, data_dir: PathBuf) -> Result<Self> {
        let settings: Settings = serde_json::from_slice(
            &fs::read(path).with_context(|| format!("read the x402 settings at {path}"))?,
        )
        .context("parse the x402 settings")?;
        ensure!(
            settings.facilitator.starts_with("https://")
                || settings.facilitator.starts_with("http://127.0.0.1")
                || settings.facilitator.starts_with("http://localhost"),
            "the x402 facilitator must be an https URL"
        );
        ensure!(
            (30..=3600).contains(&settings.max_timeout_seconds),
            "max_timeout_seconds must be between 30 and 3600"
        );
        let mut prices = BTreeMap::new();
        for (model, usd) in &settings.prices_usd {
            let tier = model
                .strip_prefix("keryx-t")
                .and_then(|tier| tier.parse::<u8>().ok())
                .with_context(|| format!("unknown model {model} in prices_usd"))?;
            prices.insert(tier, usdc_units(usd).with_context(|| format!("price of {model}"))?);
        }
        ensure!(!prices.is_empty(), "set at least one price in prices_usd");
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
            });
        }
        if let Some(pay_to) = settings.pay_to.solana {
            ensure!(
                (32..=44).contains(&pay_to.len())
                    && pay_to.bytes().all(|b| b.is_ascii_alphanumeric() && !b"0OIl".contains(&b)),
                "pay_to.solana must be a base58 Solana address"
            );
            // The facilitator pays the Solana fee and must be named in the requirements.
            let supported: Value = client
                .get(format!("{facilitator}/supported"))
                .send()
                .await
                .context("reach the x402 facilitator")?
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
            });
        }
        ensure!(!rails.is_empty(), "set pay_to.base, pay_to.solana or both");
        let settled_dir = data_dir.join("x402-settled");
        fs::create_dir_all(&settled_dir)?;
        Ok(Self {
            client,
            facilitator,
            prices,
            rails,
            timeout: settings.max_timeout_seconds,
            settled_dir,
        })
    }

    /// USD price of a model, for the model list.
    pub(super) fn price_usd(&self, tier: u8) -> Option<String> {
        self.prices.get(&tier).map(|units| usd_text(*units))
    }

    fn requirements(&self, tier: u8) -> Result<Vec<Value>, ApiError> {
        let amount = self.prices.get(&tier).ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "model_not_for_sale",
                "This model cannot be paid for with x402 on this gateway.",
            )
        })?;
        Ok(self
            .rails
            .iter()
            .map(|rail| {
                json!({
                    "scheme": "exact", "network": rail.network, "amount": amount.to_string(),
                    "asset": rail.asset, "payTo": rail.pay_to,
                    "maxTimeoutSeconds": self.timeout, "extra": rail.extra,
                })
            })
            .collect())
    }

    /// The 402 reply listing what a request for `tier` costs on each network.
    pub(super) fn payment_required(&self, tier: u8, url: &str, reason: &'static str) -> ApiError {
        let accepts = match self.requirements(tier) {
            Ok(accepts) => accepts,
            Err(error) => return error,
        };
        let required = json!({
            "x402Version": VERSION,
            "error": reason,
            "resource": { "url": url, "description": "Keryx inference request", "mimeType": "application/json" },
            "accepts": accepts,
        });
        let mut error = ApiError::new(StatusCode::PAYMENT_REQUIRED, "payment_required", reason);
        error.payment_required = Some(STANDARD.encode(required.to_string()));
        error
    }

    /// Checks the client's payment against this request's price, then with the facilitator.
    pub(super) async fn verify(
        &self,
        headers: &HeaderMap,
        tier: u8,
        url: &str,
    ) -> Result<Verified, ApiError> {
        let Some(signature) = headers.get(SIGNATURE_HEADER) else {
            return Err(self.payment_required(tier, url, "Pay for this request with x402."));
        };
        let payload: Value = signature
            .to_str()
            .ok()
            .filter(|text| text.len() <= MAX_HEADER)
            .and_then(|text| STANDARD.decode(text).or_else(|_| URL_SAFE.decode(text)).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| ApiError::invalid("PAYMENT-SIGNATURE must be base64-encoded JSON."))?;
        if payload["x402Version"] != VERSION {
            return Err(self.payment_required(tier, url, "Only x402 version 2 is accepted."));
        }
        // The client names the requirements it paid against: they must be exactly one of ours.
        let accepted = &payload["accepted"];
        let requirements = self
            .requirements(tier)?
            .into_iter()
            .find(|ours| {
                ["scheme", "network", "amount", "asset", "payTo"]
                    .iter()
                    .all(|field| accepted[field] == ours[field])
            })
            .ok_or_else(|| {
                self.payment_required(tier, url, "The payment does not match this request's price.")
            })?;
        let key = format!(
            "x402-{}",
            hex::encode(Sha256::digest(canonical(&payload["payload"]).as_bytes()))
        );
        // A payment already collected is not checked again: its retry returns the saved answer.
        if !self.settled_dir.join(&key).exists() {
            let reply = self.call("verify", &payload, &requirements).await?;
            if reply["isValid"] != true {
                return Err(self.payment_required(tier, url, "The facilitator refused the payment."));
            }
        }
        Ok(Verified {
            payload,
            requirements,
            key,
        })
    }

    /// Collects a verified payment once its answer is ready. A payment is settled once: a retry
    /// of the same payment gets the first settlement back.
    pub(super) async fn settle(&self, verified: &Verified) -> Result<String, ApiError> {
        let saved = self.settled_dir.join(&verified.key);
        if let Ok(header) = fs::read_to_string(&saved) {
            return Ok(header);
        }
        let reply = self
            .call("settle", &verified.payload, &verified.requirements)
            .await?;
        let header = STANDARD.encode(reply.to_string());
        if reply["success"] != true {
            let mut error = ApiError::new(
                StatusCode::PAYMENT_REQUIRED,
                "payment_not_settled",
                "The payment could not be collected; the answer is withheld.",
            );
            error.payment_response = Some(header);
            return Err(error);
        }
        let _ = crate::store::replace(&saved, header.as_bytes());
        Ok(header)
    }

    async fn call(&self, path: &str, payload: &Value, requirements: &Value) -> Result<Value, ApiError> {
        let unavailable = || {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "facilitator_unavailable",
                "The x402 facilitator could not be reached. Nothing was charged.",
            )
        };
        let body = json!({ "x402Version": VERSION, "paymentPayload": payload, "paymentRequirements": requirements });
        let response = self
            .client
            .post(format!("{}/{path}", self.facilitator))
            .json(&body)
            .send()
            .await
            .map_err(|_| unavailable())?;
        let bytes = crate::relay_body(response).await.map_err(|_| unavailable())?;
        serde_json::from_slice(&bytes).map_err(|_| unavailable())
    }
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
    format!("{}://{host}{path}", if https { "https" } else { "http" })
}

/// Header value from base64 text.
pub(super) fn header(value: &str) -> Option<HeaderValue> {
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
        headers.insert("host", HeaderValue::from_static("evil.com/x?"));
        assert_eq!(resource_url(&headers, path), path);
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
