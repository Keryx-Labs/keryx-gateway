use super::*;
use crate::RpcHash;
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt};
use keryx_consensus_core::{
    config::params::Lineup,
    sign::verify,
    tx::{PopulatedTransaction, Transaction},
};
use keryx_inference::{AiRequestPayload, escrow_pubkey_of, open_request, seal_response};
use keryx_rpc_core::{
    RpcTransaction, RpcTransactionOutpoint, RpcUtxoEntry, RpcUtxosByAddressesEntry,
};
use keryx_txscript::pay_to_address_script;
use keryx_wrpc_client::prelude::{NetworkId, NetworkType, WrpcEncoding};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};
use zeroize::Zeroizing;

const NETWORK: &str = "testnet-10";
const H18_DAA: u64 = 2_000;
const COST: u64 = 180_000_000;
const MINER_KEY: [u8; 32] = [7; 32];
const PROMPT: &str = "A synthetic H18 chat prompt.";
const ANSWER: &str = "A synthetic H18 chat answer.";

struct Fixtures {
    utxo: RpcUtxosByAddressesEntry,
    utxo_reads: AtomicUsize,
    submitted: Mutex<Vec<String>>,
    answered: Mutex<HashMap<String, Value>>,
}

async fn mock_node(listener: TcpListener, fixtures: Arc<Fixtures>) {
    while let Ok((socket, _)) = listener.accept().await {
        let fixtures = fixtures.clone();
        tokio::spawn(async move {
            let mut socket = accept_async(socket).await.unwrap();
            while let Some(Ok(message)) = socket.next().await {
                let Ok(text) = message.to_text() else {
                    continue;
                };
                let request: Value = serde_json::from_str(text).unwrap();
                let result = match request["method"].as_str().unwrap() {
                    "getServerInfo" => json!({
                        "serverVersion": "1.6.9", "rpcApiVersion": 1, "rpcApiRevision": 0,
                        "networkId": NETWORK, "isSynced": true, "hasUtxoIndex": true,
                        "virtualDaaScore": H18_DAA,
                    }),
                    "getServiceProviders" => json!({
                        "virtualDaaScore": H18_DAA,
                        "providers": [{
                            "tier": 2, "modelId": hex::encode(Lineup::H18.tiers()[2].model_id),
                            "identity": "4".repeat(64), "escrowPubkey": hex::encode(escrow_pubkey_of(&MINER_KEY).unwrap()),
                        }],
                    }),
                    "getUtxosByAddresses" => {
                        fixtures.utxo_reads.fetch_add(1, Ordering::SeqCst);
                        json!({ "entries": [&fixtures.utxo] })
                    }
                    method => panic!("unexpected synthetic RPC {method}"),
                };
                let res = json!({"id":request["id"], "method":request["method"], "params":result});
                if socket.send(Message::Text(res.to_string())).await.is_err() {
                    break;
                }
            }
        });
    }
}

#[derive(Deserialize)]
struct Submission {
    network: String,
    transaction: RpcTransaction,
}

async fn accept(
    State(fixtures): State<Arc<Fixtures>>,
    Json(submission): Json<Submission>,
) -> (StatusCode, Json<Value>) {
    assert_eq!(submission.network, NETWORK);
    let tx: Transaction = submission.transaction.try_into().unwrap();
    verify(&PopulatedTransaction {
        tx: &tx,
        entries: vec![fixtures.utxo.utxo_entry.clone().into()],
    })
    .unwrap();
    let payload = AiRequestPayload::deserialize(&tx.payload).unwrap();
    assert_eq!(payload.model_id, Lineup::H18.tiers()[2].model_id);
    assert_eq!(payload.max_tokens, 96);
    let opened = open_request(&payload, &MINER_KEY).unwrap();
    assert_eq!(opened.prompt, PROMPT.as_bytes());
    let id = tx.id().to_string();
    fixtures.submitted.lock().unwrap().push(id.clone());
    let mut answers = fixtures.answered.lock().unwrap();
    if let Some(reply) = answers.get(&id) {
        return (StatusCode::ACCEPTED, Json(reply.clone()));
    }
    let encrypted = seal_response(&opened.response_key, &tx.id().as_bytes(), ANSWER.as_bytes());
    answers.insert(
        id.clone(),
        json!({
            "network": NETWORK, "transaction_id": id, "state": "answered",
            "answers": [{
                "transaction_id": "2".repeat(64), "accepting_block": "3".repeat(64),
                "escrow_key": hex::encode(escrow_pubkey_of(&MINER_KEY).unwrap()),
                "encrypted_body": hex::encode(encrypted),
            }],
        }),
    );
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "network": NETWORK, "transaction_id": id, "state": "submitted", "answers": [],
        })),
    )
}

async fn result(State(fixture): State<Arc<Fixtures>>, Path(id): Path<String>) -> Json<Value> {
    Json(fixture.answered.lock().unwrap().get(&id).unwrap().clone())
}

fn input(text: &str, max_cost: u64) -> RequestInput {
    RequestInput {
        tier: 2,
        max_tokens: 96,
        max_cost,
        prompt: Zeroizing::new(text.to_owned()),
        decision: None,
        augment: None,
    }
}

#[tokio::test]
async fn prepares_and_decrypts_a_native_h18_request_and_reuses_it_after_restart() {
    let directory = tempfile::tempdir().unwrap();
    let network = NetworkId::with_suffix(NetworkType::Testnet, 10);
    let wallet = {
        let store = Store::open(directory.path()).unwrap();
        store.wallet(network, true).unwrap()
    };
    let utxo = RpcUtxoEntry::new(
        400_000_000,
        pay_to_address_script(&wallet.address),
        1,
        false,
        None,
    );
    let fixtures = Arc::new(Fixtures {
        utxo: RpcUtxosByAddressesEntry {
            address: Some(wallet.address),
            outpoint: RpcTransactionOutpoint {
                transaction_id: RpcHash::from_bytes([1; 32]),
                index: 0,
            },
            utxo_entry: utxo,
        },
        utxo_reads: AtomicUsize::new(0),
        submitted: Mutex::default(),
        answered: Mutex::default(),
    });
    let node_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc_url = format!("ws://{}", node_listener.local_addr().unwrap());
    let node = tokio::spawn(mock_node(node_listener, fixtures.clone()));

    let relay = Router::new()
        .route("/v1/models", get(|| async { Json(json!({
            "network": NETWORK, "synced": true, "inference_active": true, "virtual_daa_score": H18_DAA,
            "models": [{
                "tier": 2, "name": "Gemma-4-26B-A4B", "kind": "chat",
                "model_id": hex::encode(Lineup::H18.tiers()[2].model_id),
                "cost_sompi": COST, "eligible_miners": 1,
            }],
        })) }))
        .route("/v1/requests", post(accept))
        .route("/v1/requests/{id}", get(result))
        .with_state(fixtures.clone());
    let relay_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_url = format!("http://{}", relay_listener.local_addr().unwrap());
    let relay = tokio::spawn(async move { axum::serve(relay_listener, relay).await.unwrap() });

    let config = || Config {
        network,
        data_dir: directory.path().to_owned(),
        rpc_url: rpc_url.clone(),
        encoding: WrpcEncoding::SerdeJson,
    };
    let first = NativeBackend::connect(
        config(),
        Some(relay_url.clone()),
        None,
        Duration::from_secs(8),
        None,
        String::new(),
    )
    .await
    .unwrap();
    let cap_error = first
        .complete(input(PROMPT, COST - 1), "low-cap")
        .await
        .err()
        .unwrap();
    assert_eq!(cap_error.code, "spending_limit");
    let paid = first
        .complete(input(PROMPT, COST), "stable-key")
        .await
        .unwrap();
    assert_eq!(paid.text, ANSWER);
    assert_eq!(paid.receipt.cost_sompi, COST);
    drop(first);

    let second = NativeBackend::connect(
        config(),
        Some(relay_url),
        None,
        Duration::from_secs(8),
        None,
        String::new(),
    )
    .await
    .unwrap();
    let resumed = second
        .complete(input(PROMPT, COST), "stable-key")
        .await
        .unwrap();
    assert_eq!(
        resumed.receipt.request_transaction_id,
        paid.receipt.request_transaction_id
    );
    let conflict = second
        .complete(input("Changed prompt", COST), "stable-key")
        .await
        .err()
        .unwrap();
    assert_eq!(conflict.code, "idempotency_conflict");
    assert!(second.keeps("stable-key").unwrap());
    assert!(!second.keeps("other-key").unwrap());

    // The daily counter survives a clock that steps back, and is never restarted when unreadable.
    let counter = directory.path().join("gateway-spending.json");
    assert_eq!(second.spending().unwrap().sompi, COST);
    fs::write(&counter, json!({ "day": today() + 1, "sompi": 7 }).to_string()).unwrap();
    assert_eq!(second.spending().unwrap().sompi, 7);
    fs::write(&counter, json!({ "day": today() - 1, "sompi": 7 }).to_string()).unwrap();
    assert_eq!(second.spending().unwrap().sompi, 0);
    fs::write(&counter, "{").unwrap();
    let unreadable = second.complete(input(PROMPT, COST), "other-key").await.err().unwrap();
    assert_eq!(unreadable.code, "internal_error");
    assert_eq!(fixtures.utxo_reads.load(Ordering::SeqCst), 1);
    assert_eq!(
        *fixtures.submitted.lock().unwrap(),
        vec![paid.receipt.request_transaction_id.clone(); 1]
    );
    relay.abort();
    node.abort();
}
