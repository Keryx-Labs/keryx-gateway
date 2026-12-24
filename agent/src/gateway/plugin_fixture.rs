use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use keryx_consensus_core::{
    config::params::{Lineup, inference_price_h19, is_decision_model},
    sign::verify,
    subnets::SubnetworkId,
    tx::{
        PopulatedTransaction, ScriptPublicKey, Transaction, TransactionInput, TransactionOutpoint,
        TransactionOutput, UtxoEntry,
    },
};
use keryx_inference::{AiRequestPayload, PrivateRequestEnvelope, escrow_pubkey_of, open_request, seal_response};
use keryx_rpc_core::RpcHash;
use keryx_verifiable_inference::decision::{DecisionAnswer, DecisionRequest};
use rand::{RngCore, rngs::OsRng};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    env,
    sync::{Arc, Mutex},
};
use tokio::net::TcpListener;

const RATE: u64 = 3_800_000;
const MINER_KEY: [u8; 32] = [5; 32];
const PROMPT: &str = "A synthetic plugin prompt.";
const ANSWER: &str = "A synthetic plugin answer.";

struct Api {
    utxos: Vec<(TransactionOutpoint, UtxoEntry)>,
    answers: Mutex<HashMap<String, Value>>,
    broadcasts: Mutex<Vec<Transaction>>,
}

#[derive(Deserialize)]
struct Input {
    transaction_id: String,
    index: u32,
    signature_script: String,
    sequence: String,
    sig_op_count: u8,
}

#[derive(Deserialize)]
struct Output {
    amount: u64,
    script_version: u16,
    script_public_key: String,
}

#[derive(Deserialize)]
struct SignedTx {
    version: u16,
    inputs: Vec<Input>,
    outputs: Vec<Output>,
    lock_time: u64,
    subnetwork_id: String,
    gas: u64,
    payload: String,
}

fn transaction(tx: SignedTx) -> Transaction {
    let inputs = tx
        .inputs
        .into_iter()
        .map(|input| {
            TransactionInput::new(
                TransactionOutpoint::new(input.transaction_id.parse().unwrap(), input.index),
                hex::decode(input.signature_script).unwrap(),
                input.sequence.parse().unwrap(),
                input.sig_op_count,
            )
        })
        .collect();
    let outputs = tx
        .outputs
        .into_iter()
        .map(|output| {
            TransactionOutput::new(
                output.amount,
                ScriptPublicKey::from_vec(
                    output.script_version,
                    hex::decode(output.script_public_key).unwrap(),
                ),
            )
        })
        .collect();
    let subnet: [u8; 20] = hex::decode(tx.subnetwork_id).unwrap().try_into().unwrap();
    Transaction::new(
        tx.version,
        inputs,
        outputs,
        tx.lock_time,
        SubnetworkId::from_bytes(subnet),
        tx.gas,
        hex::decode(tx.payload).unwrap(),
    )
}

async fn broadcast(State(api): State<Arc<Api>>, Json(tx): Json<SignedTx>) -> Json<Value> {
    let tx = transaction(tx);
    let entries = tx
        .inputs
        .iter()
        .map(|input| {
            api.utxos
                .iter()
                .find(|(outpoint, _)| *outpoint == input.previous_outpoint)
                .expect("spends a served UTXO")
                .1
                .clone()
        })
        .collect();
    verify(&PopulatedTransaction { tx: &tx, entries }).unwrap();
    let payload = AiRequestPayload::deserialize(&tx.payload).unwrap();
    let opened = open_request(&payload, &MINER_KEY).unwrap();
    let envelope = PrivateRequestEnvelope::parse(&payload.prompt).unwrap();
    if let Some(tokens) = envelope.prompt_tokens {
        let price = inference_price_h19(
            &payload.model_id, envelope.ciphertext.len() - 16, tokens, payload.max_tokens, RATE,
        );
        assert_eq!(price, Some((payload.inference_reward, payload.priority_fee)));
    }
    let prompt = crate::budget::inflate(opened.prompt.clone());
    let body = if is_decision_model(&payload.model_id, Lineup::H19) {
        assert_eq!(payload.max_tokens, 0);
        let request = DecisionRequest::decode(&prompt).unwrap();
        let n = request.options.len();
        DecisionAnswer {
            positions: (1..=n as u32).collect(),
            scores: (0..n).map(|i| i as f32).collect(),
        }
        .encode()
    } else {
        assert!(String::from_utf8_lossy(&prompt).contains(PROMPT));
        ANSWER.as_bytes().to_vec()
    };
    let id = tx.id();
    let body = match envelope.prompt_tokens {
        Some(_) => crate::budget::deflate(&body).unwrap().to_vec(),
        None => body,
    };
    let sealed = seal_response(&opened.response_key, &id.as_bytes(), &body);
    api.answers.lock().unwrap().insert(
        id.to_string(),
        json!({ "sealed_responses": [{
            "responder_pubkey": hex::encode(escrow_pubkey_of(&MINER_KEY).unwrap()),
            "body": hex::encode(sealed), "response_length": 1,
            "block_hash": "3".repeat(64), "daa_score": 5_001,
        }]}),
    );
    api.broadcasts.lock().unwrap().push(tx);
    Json(json!({ "transaction_id": id.to_string() }))
}

async fn result(
    State(api): State<Arc<Api>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    api.answers
        .lock()
        .unwrap()
        .get(&id)
        .cloned()
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

#[tokio::test]
#[ignore = "requires the built ElizaOS plugin and its dependencies"]
async fn elizaos_plugin_pays_seals_and_opens_requests() {
    plugin_at(2_000, Lineup::H18).await;
    plugin_at(5_000, Lineup::H19).await;
}

async fn plugin_at(daa: u64, lineup: Lineup) {
    let script = env::var("KERYX_PLUGIN_SMOKE_SCRIPT").expect("set the plugin smoke script path");
    let mut key = [0u8; 32];
    let pubkey = loop {
        OsRng.fill_bytes(&mut key);
        if let Ok(pubkey) = escrow_pubkey_of(&key) {
            break pubkey;
        }
    };
    let mut spk = vec![0x20];
    spk.extend(pubkey);
    spk.push(0xac);
    let spk_hex = hex::encode(&spk);
    let utxos: Vec<_> = (1..=3u8)
        .map(|n| {
            (
                TransactionOutpoint::new(RpcHash::from_bytes([n; 32]), 0),
                UtxoEntry::new(
                    1_000_000_000,
                    ScriptPublicKey::from_vec(0, spk.clone()),
                    1,
                    false,
                    None,
                ),
            )
        })
        .collect();
    let served: Vec<_> = utxos
        .iter()
        .map(|(outpoint, entry)| {
            json!({
                "address": "", "transaction_id": outpoint.transaction_id.to_string(), "index": outpoint.index,
                "amount_sompi": entry.amount, "script_version": 0, "script_public_key": spk_hex,
                "block_daa_score": 1, "is_coinbase": false,
            })
        })
        .collect();
    let providers: Vec<_> = [1, 2]
        .map(|tier| {
            json!({
                "tier": tier, "model_id": hex::encode(lineup.tiers()[tier].model_id),
                "escrow_pubkey": hex::encode(escrow_pubkey_of(&MINER_KEY).unwrap()),
            })
        })
        .into();
    let api = Arc::new(Api {
        utxos,
        answers: Mutex::default(),
        broadcasts: Mutex::default(),
    });
    let app = Router::new()
        .route(
            "/api/v1/info",
            get(move || async move { Json(json!({ "last_daa_score": daa })) }),
        )
        .route(
            "/api/v1/addresses/{address}/utxos",
            get(move || {
                let served = served.clone();
                async move { Json(json!(served)) }
            }),
        )
        .route(
            "/api/v1/ai/providers",
            get(move || {
                let providers = providers.clone();
                async move { Json(json!({ "virtual_daa_score": daa, "window_daa": 18_000, "cohort": providers, "window": providers })) }
            }),
        )
        .route(
            "/api/v1/krx-rate",
            get(|| async { Json(json!({ "active": true, "rate": RATE })) }),
        )
        .route("/api/v1/broadcast", post(broadcast))
        .route("/api/v1/inference/{id}", get(result))
        .with_state(api.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new("node")
            .arg(script)
            .arg(PROMPT)
            .env("KERYX_API_URL", url)
            .env("KERYX_PRIVATE_KEY", hex::encode(key))
            .env("KERYX_NETWORK", "testnet-10")
            .output()
    })
    .await
    .unwrap()
    .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "plugin failed: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains(ANSWER), "{stdout}");
    assert!(stdout.contains("sell (73%)"), "{stdout}");
    let broadcasts = api.broadcasts.lock().unwrap();
    assert_eq!(broadcasts.len(), 2);
    let first: Vec<_> = broadcasts[0]
        .inputs
        .iter()
        .map(|i| i.previous_outpoint)
        .collect();
    assert!(
        broadcasts[1]
            .inputs
            .iter()
            .all(|i| !first.contains(&i.previous_outpoint))
    );
    server.abort();
}
