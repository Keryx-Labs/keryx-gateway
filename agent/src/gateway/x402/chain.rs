//! Looks a payment up on its chain when the facilitator's word leaves its outcome in doubt.

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::Client;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;

use super::{
    Payment,
    proof::{Authorization, message_of, solana_message},
};

const AUTHORIZATION_USED: &str = "0x98de503528ee59b575ef0c0a2576a82497bfc029a5685b209e9ec333479b10a5";
const AUTHORIZATION_CANCELED: &str = "0x1cdd46ff242716cdaa72d159d339a485b3438398348d68f09d7c8c0a59353d81";
const TRANSFER: &str = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef";
const AUTHORIZATION_STATE: &str = "0xe94a0102";
/// Most blocks public nodes search in one call.
const LOG_RANGE: u64 = 200;
/// How far before the settlement the payment may have been spent: the longest wait for an answer,
/// and for the request to be prepared.
const LOOK_BACK: u64 = 1200;
/// Most time given to one look-up.
const PATIENCE: Duration = Duration::from_secs(60);
/// Time given to a node to show the last blocks.
const LAG: u64 = 60;
/// A Solana transaction is refused once its blockhash is about 90 seconds old.
const SOLANA_LIFETIME: u64 = 180;
const MAX_CANDIDATES: usize = 20;
/// Transactions listed in one call, and most calls made to list a payer's.
const PAGE: usize = 1000;
const MAX_PAGES: usize = 3;
/// Most blocks read to find one by its time.
const MAX_PROBES: usize = 12;

#[derive(Debug, PartialEq)]
pub(super) enum Verdict {
    /// Paid to the gateway, by this transaction.
    Paid(String),
    /// Spent by the payer in another way.
    Diverted,
    /// Not used, and too old to be.
    Expired,
    /// Not known yet, or the node did not answer.
    Open,
}

#[derive(Clone, Copy)]
struct Block {
    number: u64,
    time: u64,
}

enum Seen {
    Payment(Verdict),
    Another,
    Nothing,
}

/// One JSON-RPC node per network.
pub(super) struct Chain {
    pub(super) client: Client,
    pub(super) base: String,
    pub(super) solana: String,
}

impl Chain {
    /// What became of `payment`, first sent for settlement at `sent`. `transaction` is the one the
    /// facilitator named, if any.
    pub(super) async fn verdict(&self, payment: &Payment, sent: u64, transaction: Option<&str>, now: u64) -> Verdict {
        let payload = &payment.payload["payload"];
        let network = payment.requirements["network"].as_str().unwrap_or_default();
        let look_up = async {
            if network.starts_with("eip155:") {
                self.on_base(payment, payload, sent, transaction, now).await
            } else {
                self.on_solana(payment, payload, sent, transaction, now).await
            }
        };
        timeout(PATIENCE, look_up).await.ok().flatten().unwrap_or(Verdict::Open)
    }

    async fn on_base(
        &self,
        payment: &Payment,
        payload: &Value,
        sent: u64,
        transaction: Option<&str>,
        now: u64,
    ) -> Option<Verdict> {
        let signed = Authorization::read(payload)?;
        let usdc = payment.requirements["asset"].as_str()?;
        if let Some(hash) = transaction
            && let Some(receipt) = self.call(&self.base, "eth_getTransactionReceipt", json!([hash])).await
            && pays(&receipt, &signed, usdc)
        {
            return Some(Verdict::Paid(hash.to_owned()));
        }
        // Read before the state, so that a payment made in between is seen next time.
        let latest = self.block(json!("latest")).await?;
        let state = json!({ "to": usdc, "data": format!("{AUTHORIZATION_STATE}{:0>64}{}", signed.from, signed.nonce) });
        let state = self.call(&self.base, "eth_call", json!([state, format!("{:#x}", latest.number)])).await?;
        let state = state.as_str()?.strip_prefix("0x")?;
        if state.len() != 64 {
            return None;
        }
        if state.bytes().all(|digit| digit == b'0') {
            let expired = latest.time.min(now) > signed.valid_before.saturating_add(LAG);
            return Some(if expired { Verdict::Expired } else { Verdict::Open });
        }
        // Most are spent as they are settled: the time before is searched only when that fails.
        let end = signed.valid_before.saturating_add(LAG);
        for (start, end) in [(sent.saturating_sub(5), end), (sent.saturating_sub(LOOK_BACK), sent)] {
            let mut from = self.block_before(start, latest).await?.number;
            loop {
                let to = latest.number.min(from + LOG_RANGE - 1);
                let filter = json!([{
                    "address": usdc, "fromBlock": format!("{from:#x}"), "toBlock": format!("{to:#x}"),
                    "topics": [[AUTHORIZATION_USED, AUTHORIZATION_CANCELED], word(&signed.from), format!("0x{}", signed.nonce)],
                }]);
                let logs = self.call(&self.base, "eth_getLogs", filter).await?;
                if let Some(log) = logs.as_array()?.first() {
                    let hash = log["transactionHash"].as_str()?;
                    let receipt = self.call(&self.base, "eth_getTransactionReceipt", json!([hash])).await?;
                    receipt["logs"].as_array()?;
                    return Some(if pays(&receipt, &signed, usdc) {
                        Verdict::Paid(hash.to_owned())
                    } else {
                        Verdict::Diverted
                    });
                }
                if to == latest.number || self.block(json!(format!("{to:#x}"))).await?.time > end {
                    break;
                }
                from = to + 1;
            }
        }
        Some(Verdict::Open)
    }

    async fn block(&self, which: Value) -> Option<Block> {
        let block = self.call(&self.base, "eth_getBlockByNumber", json!([which, false])).await?;
        Some(Block { number: quantity(&block["number"])?, time: quantity(&block["timestamp"])? })
    }

    /// A block made at `at` or shortly before. The pace of blocks is read, never assumed.
    async fn block_before(&self, at: u64, latest: Block) -> Option<Block> {
        let mut after = latest;
        let mut before: Option<Block> = None;
        for probe in 0..MAX_PROBES {
            if after.time <= at {
                return Some(after);
            }
            let guess = match before {
                Some(before) if at - before.time <= LAG || after.number - before.number <= LOG_RANGE => break,
                // Between the two, as far as time is, and a little before.
                Some(before) => {
                    let share = u128::from(after.number - before.number) * u128::from(at - before.time)
                        / u128::from(after.time - before.time);
                    (before.number + share as u64).saturating_sub(5).max(before.number + 1)
                }
                None => after.number.checked_sub(1)?.saturating_sub((2 << probe) * (after.time - at)),
            };
            let found = self.block(json!(format!("{guess:#x}"))).await?;
            if found.time <= at {
                before = Some(found);
            } else {
                after = found;
            }
        }
        before
    }

    async fn on_solana(
        &self,
        payment: &Payment,
        payload: &Value,
        sent: u64,
        transaction: Option<&str>,
        now: u64,
    ) -> Option<Verdict> {
        let message = solana_message(payload)?;
        if let Some(signature) = transaction
            && let Some(Seen::Payment(verdict)) = self.solana_transaction(signature, &message, payment).await
        {
            return Some(verdict);
        }
        // The list must come from a node that has seen at least this slot.
        let slot = self.call(&self.solana, "getSlot", json!([{ "commitment": "confirmed" }])).await?.as_u64()?;
        let time = self.call(&self.solana, "getBlockTime", json!([slot])).await?.as_u64()?;
        let Some(candidates) = self.solana_candidates(payment.payer.as_deref()?, sent, slot).await? else {
            return Some(Verdict::Open);
        };
        for signature in candidates {
            match self.solana_transaction(&signature, &message, payment).await? {
                Seen::Payment(verdict) => return Some(verdict),
                Seen::Another => {}
                // Listed but not shown: the node cannot tell yet.
                Seen::Nothing => return Some(Verdict::Open),
            }
        }
        Some(if time.min(now) > sent + SOLANA_LIFETIME { Verdict::Expired } else { Verdict::Open })
    }

    /// Every transaction of `payer` in the period the payment could land in; the inner `None` when
    /// there are too many to look at.
    async fn solana_candidates(&self, payer: &str, sent: u64, slot: u64) -> Option<Option<Vec<String>>> {
        // It cannot land before the facilitator, which pays its fee, signs it.
        let start = sent.saturating_sub(LAG);
        let mut candidates = Vec::new();
        let mut before: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let mut options = json!({ "limit": PAGE, "commitment": "confirmed", "minContextSlot": slot });
            if let Some(before) = &before {
                options["before"] = before.as_str().into();
            }
            let page = self.call(&self.solana, "getSignaturesForAddress", json!([payer, options])).await?;
            let page = page.as_array()?;
            for entry in page {
                let time = entry["blockTime"].as_u64();
                if time.is_some_and(|time| time < start) {
                    return Some(Some(candidates));
                }
                if time.is_none_or(|time| time <= sent + SOLANA_LIFETIME) {
                    if candidates.len() == MAX_CANDIDATES {
                        return Some(None);
                    }
                    candidates.push(entry["signature"].as_str()?.to_owned());
                }
            }
            if page.len() < PAGE {
                return Some(Some(candidates));
            }
            before = Some(page.last()?["signature"].as_str()?.to_owned());
        }
        Some(None)
    }

    /// What a confirmed transaction says of the payment; `None` when the node did not answer.
    async fn solana_transaction(&self, signature: &str, message: &[u8], payment: &Payment) -> Option<Seen> {
        let options = json!({ "encoding": "base64", "commitment": "confirmed", "maxSupportedTransactionVersion": 1 });
        let found = self.call(&self.solana, "getTransaction", json!([signature, options])).await?;
        if found.is_null() {
            return Some(Seen::Nothing);
        }
        let bytes = STANDARD.decode(found["transaction"][0].as_str()?).ok()?;
        if message_of(&bytes) != Some(message) {
            return Some(Seen::Another);
        }
        let meta = found["meta"].as_object()?;
        let held = |when: &str| -> Option<u128> {
            meta.get(when)?
                .as_array()?
                .iter()
                .filter(|entry| entry["owner"] == payment.requirements["payTo"] && entry["mint"] == payment.requirements["asset"])
                .map(|entry| entry["uiTokenAmount"]["amount"].as_str()?.parse::<u128>().ok())
                .sum()
        };
        let received = held("postTokenBalances")?.saturating_sub(held("preTokenBalances")?);
        let due: u128 = payment.requirements["amount"].as_str()?.parse().ok()?;
        Some(Seen::Payment(if meta.get("err")?.is_null() && received >= due {
            Verdict::Paid(signature.to_owned())
        } else {
            Verdict::Diverted
        }))
    }

    /// The node's result, or `None` when there is none to read.
    async fn call(&self, node: &str, method: &str, params: Value) -> Option<Value> {
        let response = self
            .client
            .post(node)
            .timeout(Duration::from_secs(10))
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
            .send()
            .await
            .ok()?;
        let bytes = crate::relay_body(response).await.ok()?;
        let mut reply: Value = serde_json::from_slice(&bytes).ok()?;
        if reply.get("error").is_some_and(|error| !error.is_null()) {
            return None;
        }
        reply.get_mut("result").map(Value::take)
    }
}

/// Whether a receipt shows this authorization moving its amount to its recipient. The USDC
/// contract logs the use of an authorization, then at once the transfer it makes.
fn pays(receipt: &Value, signed: &Authorization, usdc: &str) -> bool {
    let is = |log: &Value, topics: [&str; 3]| {
        log["address"].as_str().is_some_and(|address| address.eq_ignore_ascii_case(usdc))
            && topics
                .iter()
                .enumerate()
                .all(|(index, topic)| log["topics"][index].as_str().is_some_and(|found| found.eq_ignore_ascii_case(topic)))
    };
    let (from, to, nonce) = (word(&signed.from), word(&signed.to), format!("0x{}", signed.nonce));
    let amount = format!("{:#066x}", signed.value);
    receipt["logs"].as_array().is_some_and(|logs| {
        logs.windows(2).any(|pair| {
            is(&pair[0], [AUTHORIZATION_USED, &from, &nonce])
                && is(&pair[1], [TRANSFER, &from, &to])
                && pair[1]["data"].as_str() == Some(&amount)
        })
    })
}

/// An address as a 32-byte word.
fn word(address: &str) -> String {
    format!("0x{address:0>64}")
}

fn quantity(value: &Value) -> Option<u64> {
    u64::from_str_radix(value.as_str()?.strip_prefix("0x")?, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::x402::proof::SETTLED_V1;
    use axum::{Json, Router, routing::post};
    use std::sync::{Arc, Mutex};

    const SENT: u64 = 1_900_000_000;
    const VALID_BEFORE: u64 = SENT + 200;
    const HEIGHT: u64 = 500_000;

    /// A node that answers from a function of the method and its parameters; null is an error.
    async fn node(answer: impl Fn(&str, &Value) -> Value + Send + Sync + 'static) -> (Chain, Arc<Mutex<Vec<String>>>) {
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let (seen, answer) = (calls.clone(), Arc::new(answer));
        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<Value>| async move {
                let method = body["method"].as_str().unwrap();
                seen.lock().unwrap().push(method.to_owned());
                let result = answer(method, &body["params"]);
                Json(if result == "error" {
                    json!({ "id": 1, "error": { "code": -32011, "message": "request limit reached" } })
                } else {
                    json!({ "id": 1, "result": result })
                })
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (Chain { client: Client::new(), base: url.clone(), solana: url }, calls)
    }

    fn word_of(byte: &str) -> String {
        format!("0x{}", byte.repeat(32))
    }

    fn base_payment() -> Payment {
        Payment {
            payload: json!({ "payload": { "signature": "0x01", "authorization": {
                "from": format!("0x{}", "ab".repeat(20)), "to": format!("0x{}", "cd".repeat(20)), "value": "10000",
                "validAfter": "0", "validBefore": VALID_BEFORE.to_string(), "nonce": word_of("ee"),
            } } }),
            requirements: json!({ "network": "eip155:8453", "asset": "0xA5dc" }),
            payer: None,
        }
    }

    fn receipt(to: &str, amount: u64, between: bool) -> Value {
        let payer = word(&"ab".repeat(20));
        let mut logs = vec![json!({ "address": "0xa5dc", "data": "0x", "topics": [AUTHORIZATION_USED, payer, word_of("ee")] })];
        if between {
            logs.push(json!({ "address": "0xother", "data": "0x", "topics": [] }));
        }
        logs.push(json!({
            "address": "0xa5dc", "data": format!("{amount:#066x}"), "topics": [TRANSFER, payer, word(&to.repeat(20))],
        }));
        json!({ "status": "0x1", "logs": logs })
    }

    /// A Base node whose last block is at `time`, with one block every `pace.0 / pace.1` seconds and
    /// the payment's log at the time `used` if any.
    fn base(time: u64, used: Option<u64>, receipt: Value, pace: (u64, u64)) -> impl Fn(&str, &Value) -> Value + Send + Sync {
        let used = used.map(|at| HEIGHT - (time - at) * pace.1 / pace.0);
        move |method, params| match method {
            "eth_getBlockByNumber" => {
                let number = quantity(&params[0]).unwrap_or(HEIGHT);
                let time = time - (HEIGHT - number) * pace.0 / pace.1;
                json!({ "number": format!("{number:#x}"), "timestamp": format!("{time:#x}") })
            }
            "eth_call" => {
                assert!(params[0]["data"].as_str().unwrap().ends_with(&"ee".repeat(32)));
                word(if used.is_some() { "1" } else { "0" }).into()
            }
            "eth_getLogs" => {
                let (from, to) = (quantity(&params[0]["fromBlock"]).unwrap(), quantity(&params[0]["toBlock"]).unwrap());
                assert!(to >= from && to - from < LOG_RANGE && to <= HEIGHT);
                match used {
                    Some(block) if (from..=to).contains(&block) => json!([{ "transactionHash": "0xfound" }]),
                    _ => json!([]),
                }
            }
            "eth_getTransactionReceipt" => receipt.clone(),
            _ => panic!("unexpected {method}"),
        }
    }

    #[tokio::test]
    async fn a_base_payment_is_judged_by_its_own_transfer() {
        let now = SENT + 10;
        let paid = || Verdict::Paid("0xfound".into());
        for pace in [(2, 1), (1, 1), (1, 5)] {
            for (time, used, receipt, now, verdict) in [
                (now, Some(now), receipt("cd", 10_000, false), now, paid()),
                // Spent while the answer was awaited, or looked up a day later.
                (now, Some(SENT - LOOK_BACK), receipt("cd", 10_000, false), now, paid()),
                (now + 86_400, Some(SENT - LOOK_BACK), receipt("cd", 10_000, false), now + 86_400, paid()),
                (now + 86_400, Some(VALID_BEFORE), receipt("cd", 10_000, false), now + 86_400, paid()),
                // Out of the period it could be spent in.
                (now + 86_400, Some(now + 50_000), receipt("cd", 10_000, false), now + 86_400, Verdict::Open),
                // To someone else, for less, or next to the transfer of another payment.
                (now, Some(now), receipt("ab", 10_000, false), now, Verdict::Diverted),
                (now, Some(now), receipt("cd", 1, false), now, Verdict::Diverted),
                (now, Some(now), receipt("cd", 10_000, true), now, Verdict::Diverted),
                (now, Some(now), "error".into(), now, Verdict::Open),
                (now, None, Value::Null, now, Verdict::Open),
                // Expired once both clocks agree.
                (VALID_BEFORE + LAG + 1, None, Value::Null, VALID_BEFORE + LAG + 1, Verdict::Expired),
                (VALID_BEFORE + LAG, None, Value::Null, VALID_BEFORE + 9_999, Verdict::Open),
                (VALID_BEFORE + 9_999, None, Value::Null, VALID_BEFORE, Verdict::Open),
            ] {
                let (chain, calls) = node(base(time, used, receipt, pace)).await;
                let found = chain.verdict(&base_payment(), SENT, None, now).await;
                assert_eq!(found, verdict, "time {time}, used {used:?}, pace {pace:?}");
                assert!(calls.lock().unwrap().len() < 130, "{} calls", calls.lock().unwrap().len());
            }
        }
        // A named transaction is enough when it pays, and proves nothing otherwise.
        let (chain, calls) = node(base(now, None, receipt("cd", 10_000, false), (2, 1))).await;
        assert_eq!(chain.verdict(&base_payment(), SENT, Some("0xnamed"), now).await, Verdict::Paid("0xnamed".into()));
        assert_eq!(*calls.lock().unwrap(), ["eth_getTransactionReceipt"]);
        let (chain, _) = node(base(now, None, Value::Null, (2, 1))).await;
        assert_eq!(chain.verdict(&base_payment(), SENT, Some("0xnamed"), now).await, Verdict::Open);
        // A node that answers nothing decides nothing.
        let (chain, _) = node(|_, _| "error".into()).await;
        assert_eq!(chain.verdict(&base_payment(), SENT, None, VALID_BEFORE + 9_999).await, Verdict::Open);
    }

    #[tokio::test]
    async fn a_solana_payment_is_judged_by_its_own_message() {
        let mut unsigned = hex::decode(SETTLED_V1).unwrap();
        let length = unsigned.len();
        unsigned[length - 128..length - 64].fill(0);
        let payment = Payment {
            payload: json!({ "payload": { "transaction": STANDARD.encode(&unsigned) } }),
            requirements: json!({
                "network": "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp", "payTo": "shop", "asset": "usdc", "amount": "10000",
            }),
            payer: Some("payer".into()),
        };
        let settled = STANDARD.encode(hex::decode(SETTLED_V1).unwrap());
        let mut other = hex::decode(SETTLED_V1).unwrap();
        other[20] ^= 1;
        let other = STANDARD.encode(other);
        // Transactions within the period, made after it, and what the node knows of the payment.
        struct Case {
            listed: usize,
            later: usize,
            carries: bool,
            shown: bool,
            error: Value,
            received: u64,
            time: u64,
        }
        let start = || Case { listed: 3, later: 0, carries: false, shown: true, error: Value::Null, received: 10_000, time: SENT };
        let chain = |case: Case| {
            let (settled, other) = (settled.clone(), other.clone());
            node(move |method, params| match method {
                "getSlot" => 77.into(),
                "getBlockTime" => case.time.into(),
                "getSignaturesForAddress" => {
                    assert_eq!((&params[0], &params[1]["minContextSlot"]), (&json!("payer"), &json!(77)));
                    let mut list: Vec<Value> = (0..case.later)
                        .map(|index| json!({ "signature": format!("later{index}"), "blockTime": SENT + SOLANA_LIFETIME + 1 }))
                        .collect();
                    list.extend((0..case.listed).map(|index| json!({ "signature": index.to_string(), "blockTime": SENT + 1 })));
                    list.push(json!({ "signature": "old", "blockTime": SENT - LAG - 1 }));
                    let from = list.iter().position(|entry| entry["signature"] == params[1]["before"]).map_or(0, |at| at + 1);
                    list.into_iter().skip(from).take(PAGE).collect()
                }
                "getTransaction" => {
                    let signature = params[0].as_str().unwrap();
                    assert!(signature != "old" && !signature.starts_with("later"));
                    if !case.shown {
                        return Value::Null;
                    }
                    let mine = case.carries && matches!(signature, "1" | "named");
                    let balance = |amount: u64| json!([
                        { "owner": "shop", "mint": "usdc", "uiTokenAmount": { "amount": amount.to_string() } },
                        { "owner": "shop", "mint": "other", "uiTokenAmount": { "amount": (amount * 9).to_string() } },
                    ]);
                    json!({ "transaction": [if mine { &settled } else { &other }, "base64"], "meta": {
                        "err": case.error, "preTokenBalances": balance(500), "postTokenBalances": balance(500 + case.received),
                    } })
                }
                _ => panic!("unexpected {method}"),
            })
        };
        let late = SENT + SOLANA_LIFETIME + 1;
        let paid = || Verdict::Paid("1".into());
        for (index, (case, now, verdict)) in [
            (Case { carries: true, ..start() }, SENT, paid()),
            // Found behind two pages of newer transactions.
            (Case { carries: true, later: 2 * PAGE - 1, time: late, ..start() }, late, paid()),
            (Case { carries: true, later: MAX_PAGES * PAGE, time: late, ..start() }, late, Verdict::Open),
            // Failed, or moved too little.
            (Case { carries: true, error: json!({ "InstructionError": [0, "Custom"] }), ..start() }, SENT, Verdict::Diverted),
            (Case { carries: true, received: 9_999, ..start() }, SENT, Verdict::Diverted),
            (start(), SENT, Verdict::Open),
            // Expired only for a node that is up to date and shows all it lists.
            (Case { time: late, ..start() }, late, Verdict::Expired),
            (Case { time: late, listed: 0, ..start() }, late, Verdict::Expired),
            (start(), late, Verdict::Open),
            (Case { time: late, ..start() }, SENT, Verdict::Open),
            (Case { time: late, shown: false, ..start() }, late, Verdict::Open),
            (Case { time: late, listed: MAX_CANDIDATES + 1, ..start() }, late, Verdict::Open),
        ]
        .into_iter()
        .enumerate()
        {
            let (chain, _) = chain(case).await;
            assert_eq!(chain.verdict(&payment, SENT, None, now).await, verdict, "case {index}");
        }
        let (named, calls) = chain(Case { listed: 0, carries: true, ..start() }).await;
        assert_eq!(named.verdict(&payment, SENT, Some("named"), SENT).await, Verdict::Paid("named".into()));
        assert_eq!(*calls.lock().unwrap(), ["getTransaction"]);
    }
}
