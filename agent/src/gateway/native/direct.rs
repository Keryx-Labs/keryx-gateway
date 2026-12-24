use super::*;
use futures_util::{SinkExt, StreamExt};
use keryx_consensus_core::{
    config::params::{Lineup, inference_price_h19},
    constants::TX_VERSION,
    header::Header,
    sign::verify,
    subnets::{SUBNETWORK_ID_AI_REQUEST_PART, SUBNETWORK_ID_AI_RESPONSE},
    tx::{PopulatedTransaction, Transaction},
};
use keryx_inference::{
    AiRequestPart, AiRequestPayload, AiResponder, PrivateRequestEnvelope, escrow_pubkey_of,
    open_request, open_request_parts, seal_response,
};
use keryx_rpc_core::{
    GetBlocksResponse, RpcBlock, RpcHeader, RpcTransaction, RpcTransactionOutpoint,
    RpcTransactionVerboseData, RpcUtxoEntry, RpcUtxosByAddressesEntry,
};
use keryx_txscript::pay_to_address_script;
use keryx_verifiable_inference::decision::{DecisionAnswer, DecisionRequest};
use keryx_wrpc_client::prelude::{NetworkId, NetworkType, WrpcEncoding};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, atomic::AtomicU64},
};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};
use zeroize::Zeroizing;

use crate::decision::{DecisionInput, DecisionKind, OptionInput};

const NETWORK: &str = "testnet-10";
const H18_DAA: u64 = 2_000;
const H19_DAA: u64 = 3_200;
const RATE: u64 = 3_800_000;
const MINER_KEY: [u8; 32] = [9; 32];
const PROMPT: &str = "A synthetic direct-mode prompt.";
const ANSWER: &str = "A synthetic direct-mode answer.";

struct Chain {
    utxos: Vec<RpcUtxosByAddressesEntry>,
    blocks: Mutex<Vec<(RpcHash, RpcBlock)>>,
    submitted: Mutex<Vec<String>>,
    /// Faults the explorer mock injects.
    faults: Faults,
    daa: AtomicU64,
    /// H19 requests whose prompt is still missing, and the parts received.
    split: Mutex<Vec<(RpcHash, Transaction, BTreeMap<u8, Vec<u8>>)>>,
}

impl Chain {
    fn lineup(&self) -> Lineup {
        if self.daa.load(Ordering::SeqCst) >= 3_000 { Lineup::H19 } else { Lineup::H18 }
    }

    fn new(utxos: Vec<RpcUtxosByAddressesEntry>, faults: Faults) -> Self {
        Self {
            utxos,
            blocks: Mutex::default(),
            submitted: Mutex::default(),
            faults,
            daa: AtomicU64::new(H18_DAA),
            split: Mutex::default(),
        }
    }
}

#[derive(Default)]
struct Faults {
    /// Broadcasts still to refuse, as the node would.
    refusals: Mutex<u32>,
    /// Broadcasts answered as paused.
    pauses: Mutex<u32>,
    /// A miner of each tier announces a key that is not a curve point.
    unusable_key: bool,
    /// A decision is first answered with one score too many.
    misshapen_decision: bool,
    /// As many miners as a request can be sealed to: their keys leave less room for the prompt.
    full_cohort: bool,
    /// Prompt parts still to refuse.
    lost_parts: Mutex<u32>,
}

fn block(hash: RpcHash, transactions: Vec<RpcTransaction>) -> RpcBlock {
    RpcBlock {
        header: RpcHeader::from(Header::from_precomputed_hash(hash, vec![])),
        transactions,
        verbose_data: None,
    }
}

/// Opens a submitted request as its miner would and answers it in a new block.
fn answer(chain: &Chain, transaction: RpcTransaction) -> String {
    let utxos: Vec<_> = chain
        .utxos
        .iter()
        .filter(|entry| {
            transaction
                .inputs
                .iter()
                .any(|input| input.previous_outpoint == entry.outpoint)
        })
        .map(|entry| entry.utxo_entry.clone().into())
        .collect();
    let tx: Transaction = transaction.try_into().unwrap();
    if tx.subnetwork_id == SUBNETWORK_ID_AI_REQUEST_PART {
        return receive_part(chain, &tx);
    }
    verify(&PopulatedTransaction {
        tx: &tx,
        entries: utxos,
    })
    .unwrap();
    let id = tx.id();
    chain.submitted.lock().unwrap().push(id.to_string());
    let mut blocks = chain.blocks.lock().unwrap();
    let answered = blocks.iter().any(|(_, block)| {
        block.transactions.iter().any(|tx| {
            AiResponsePayload::deserialize(&tx.payload)
                .is_some_and(|payload| payload.request_hash == id.as_bytes())
        })
    });
    if answered {
        return id.to_string();
    }
    let payload = AiRequestPayload::deserialize(&tx.payload).unwrap();
    let envelope = PrivateRequestEnvelope::parse(&payload.prompt).unwrap();
    if chain.lineup() == Lineup::H19 {
        let sealed = envelope.split.as_ref().map_or(envelope.ciphertext.len(), |split| split.sealed_len as usize);
        let (reward, fee) = inference_price_h19(
            &payload.model_id, sealed - 16, envelope.prompt_tokens.unwrap(), payload.max_tokens, RATE,
        )
        .unwrap();
        assert_eq!((payload.inference_reward, payload.priority_fee), (reward, fee));
    }
    let opened = if envelope.split.is_some() {
        let split = chain.split.lock().unwrap();
        let parts = split.iter().find(|(request, ..)| *request == id).map(|(_, _, parts)| parts);
        let sealed: Vec<u8> = parts.into_iter().flat_map(|parts| parts.values().flatten().copied()).collect();
        match open_request_parts(&payload, &sealed, &MINER_KEY) {
            Ok(opened) => opened,
            Err(_) => {
                drop(split);
                chain.split.lock().unwrap().push((id, tx, BTreeMap::new()));
                return id.to_string();
            }
        }
    } else {
        open_request(&payload, &MINER_KEY).unwrap()
    };
    let prompt = crate::budget::inflate(opened.prompt.clone());
    let mut bodies = Vec::new();
    if is_decision_model(&payload.model_id, Lineup::H19) {
        assert_eq!(payload.max_tokens, 0);
        let request = DecisionRequest::decode(&prompt).unwrap();
        let n = request.options.len();
        let scored = |n: usize| {
            DecisionAnswer {
                positions: (1..=n as u32).collect(),
                scores: (0..n).map(|i| i as f32).collect(),
            }
            .encode()
        };
        if chain.faults.misshapen_decision {
            bodies.push(scored(n + 1));
        }
        bodies.push(scored(n));
    } else {
        assert!(String::from_utf8_lossy(&prompt).ends_with(PROMPT));
        bodies.push(ANSWER.as_bytes().to_vec());
    }
    for body in bodies {
        let body = keryx_verifiable_inference::answer::encode(&body, &[11, 12, 13]);
        let body = match chain.lineup() {
            Lineup::H19 => crate::budget::deflate(&body).unwrap().to_vec(),
            _ => body,
        };
        let sealed = seal_response(&opened.response_key, &id.as_bytes(), &body);
        let responder = AiResponder {
            escrow_pubkey: escrow_pubkey_of(&MINER_KEY).unwrap(),
            signature: [0; 64],
        };
        let response = AiResponsePayload::new_v2(id.as_bytes(), 0, [0; 34], 1, responder)
            .with_private_body(sealed);
        let response = Transaction::new(
            TX_VERSION,
            vec![],
            vec![],
            0,
            SUBNETWORK_ID_AI_RESPONSE,
            0,
            response.serialize(),
        );
        let hash = RpcHash::from_bytes([blocks.len() as u8 + 1; 32]);
        let mut rpc_tx = RpcTransaction::from(&response);
        rpc_tx.verbose_data = Some(RpcTransactionVerboseData {
            transaction_id: response.id(),
            hash: response.id(),
            compute_mass: 0,
            block_hash: hash,
            block_time: 0,
        });
        blocks.push((hash, block(hash, vec![rpc_tx])));
    }
    id.to_string()
}

/// Keeps a part and answers its request once the prompt is whole.
fn receive_part(chain: &Chain, tx: &Transaction) -> String {
    assert!(tx.inputs.is_empty() && tx.outputs.is_empty() && tx.version == 0);
    let part = AiRequestPart::deserialize(&tx.payload).unwrap();
    let request = RpcHash::from_bytes(part.request_txid);
    let mut split = chain.split.lock().unwrap();
    let (_, waiting, parts) = split.iter_mut().find(|(id, ..)| *id == request).unwrap();
    parts.insert(part.index, part.data);
    let payload = AiRequestPayload::deserialize(&waiting.payload).unwrap();
    let expected = PrivateRequestEnvelope::parse(&payload.prompt).unwrap().split.unwrap().parts.len();
    let whole = (parts.len() == expected).then(|| RpcTransaction::from(&*waiting));
    drop(split);
    if let Some(request) = whole {
        answer(chain, request);
    }
    tx.id().to_string()
}

async fn mock_node(listener: TcpListener, chain: Arc<Chain>) {
    let lineup = chain.lineup();
    let daa = chain.daa.load(Ordering::SeqCst);
    let entries: Vec<_> = [1, 2]
        .map(|tier| {
            json!({
                "tier": tier, "modelId": hex::encode(lineup.tiers()[tier].model_id),
                "identity": "4".repeat(64), "escrowPubkey": hex::encode(escrow_pubkey_of(&MINER_KEY).unwrap()),
            })
        })
        .into();
    let providers = json!({ "virtualDaaScore": daa, "providers": entries });
    while let Ok((socket, _)) = listener.accept().await {
        let chain = chain.clone();
        let providers = providers.clone();
        tokio::spawn(async move {
            let mut socket = accept_async(socket).await.unwrap();
            while let Some(Ok(message)) = socket.next().await {
                let Ok(text) = message.to_text() else {
                    continue;
                };
                let request: Value = serde_json::from_str(text).unwrap();
                let params = &request["params"];
                let result = match request["method"].as_str().unwrap() {
                    "getServerInfo" => json!({
                        "serverVersion": "1.6.9", "rpcApiVersion": 1, "rpcApiRevision": 0,
                        "networkId": NETWORK, "isSynced": true, "hasUtxoIndex": true,
                        "virtualDaaScore": daa,
                    }),
                    "getServiceProviders" => providers.clone(),
                    "getUtxosByAddresses" => json!({ "entries": chain.utxos }),
                    "getKrxRate" => json!({
                        "blockHash": "0".repeat(64), "daaScore": daa, "active": true,
                        "rate": RATE, "acceptedRate": RATE,
                    }),
                    "getSink" => json!({ "sink": chain.blocks.lock().unwrap()[0].0 }),
                    "submitTransaction" => {
                        let tx = serde_json::from_value(params["transaction"].clone()).unwrap();
                        json!({ "transactionId": answer(&chain, tx) })
                    }
                    "getBlocks" => {
                        let low: RpcHash =
                            serde_json::from_value(params["lowHash"].clone()).unwrap();
                        let blocks = chain.blocks.lock().unwrap();
                        let start = blocks.iter().position(|(hash, _)| *hash == low).unwrap();
                        let (hashes, blocks) = blocks[start..].iter().cloned().unzip();
                        serde_json::to_value(GetBlocksResponse::new(hashes, blocks)).unwrap()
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

fn chat(max_cost: u64, text: &str) -> RequestInput {
    RequestInput {
        tier: 2,
        max_tokens: 96,
        max_cost,
        prompt: Zeroizing::new(text.to_owned()),
        decision: None,
        augment: None,
    }
}

fn decision(max_cost: u64) -> RequestInput {
    RequestInput {
        tier: 1,
        max_tokens: 0,
        max_cost,
        prompt: Zeroizing::default(),
        decision: Some(DecisionInput {
            kind: DecisionKind::Choice,
            state: Zeroizing::new("Synthetic state".into()),
            instructions: Zeroizing::default(),
            options: ["hold", "sell"]
                .map(|key| OptionInput {
                    key: Zeroizing::new(key.into()),
                    description: Zeroizing::default(),
                })
                .into(),
        }),
        augment: None,
    }
}

#[tokio::test]
async fn direct_mode_reads_sealed_answers_from_blocks_and_resumes_after_restart() {
    direct_mode_at(H18_DAA).await;
    direct_mode_at(H19_DAA).await;
}

async fn direct_mode_at(daa: u64) {
    let directory = tempfile::tempdir().unwrap();
    let network = NetworkId::with_suffix(NetworkType::Testnet, 10);
    let wallet = {
        let store = Store::open(directory.path()).unwrap();
        store.wallet(network, true).unwrap()
    };
    let utxos = (1..=2)
        .map(|n| RpcUtxosByAddressesEntry {
            address: Some(wallet.address.clone()),
            outpoint: RpcTransactionOutpoint {
                transaction_id: RpcHash::from_bytes([0x10 + n; 32]),
                index: 0,
            },
            utxo_entry: RpcUtxoEntry::new(
                1_000_000_000,
                pay_to_address_script(&wallet.address),
                1,
                false,
                None,
            ),
        })
        .collect();
    let sink = RpcHash::from_bytes([0xee; 32]);
    let chain = Chain::new(utxos, Faults::default());
    chain.daa.store(daa, Ordering::SeqCst);
    chain.blocks.lock().unwrap().push((sink, block(sink, vec![])));
    let chain = Arc::new(chain);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc_url = format!("ws://{}", listener.local_addr().unwrap());
    let node = tokio::spawn(mock_node(listener, chain.clone()));
    let config = || Config {
        network,
        data_dir: directory.path().to_owned(),
        rpc_url: rpc_url.clone(),
        encoding: WrpcEncoding::SerdeJson,
    };
    let connect = || async {
        NativeBackend::connect(config(), None, None, Duration::from_secs(8), None, String::new())
            .await
            .unwrap()
    };

    let first = connect().await;
    let models = first.models().await.unwrap();
    let kinds: Vec<_> = models
        .iter()
        .map(|model| (model.tier, model.kind.as_str()))
        .collect();
    assert_eq!(
        &kinds[..3],
        &[(0, "decision"), (1, "decision"), (2, "chat")]
    );
    // From H19 the listed cost is that of a longer answer than this one's.
    let cost = models[2].cost_sompi;
    let paid = first
        .complete(chat(cost, PROMPT), "chat-key")
        .await
        .unwrap();
    assert_eq!(paid.text, ANSWER);
    assert_eq!(paid.receipt.cost_sompi < cost, daa == H19_DAA);
    assert_eq!(paid.receipt.accepting_block, "02".repeat(32));

    let decided = first
        .complete(decision(models[1].cost_sompi), "decision-key")
        .await
        .unwrap();
    let result = decided.decision.unwrap();
    assert_eq!(result.selected_index, 1);
    assert_eq!(result.scores, vec![0.0, 1.0]);
    assert!(decided.text.is_empty());
    drop(first);

    let second = connect().await;
    let resumed = second
        .complete(chat(cost, PROMPT), "chat-key")
        .await
        .unwrap();
    assert_eq!(
        resumed.receipt.request_transaction_id,
        paid.receipt.request_transaction_id
    );
    assert_eq!(
        resumed.receipt.response_transaction_id,
        paid.receipt.response_transaction_id
    );
    assert_eq!(resumed.receipt.accepting_block, paid.receipt.accepting_block);
    assert_eq!(resumed.text, ANSWER);
    assert_eq!(chain.submitted.lock().unwrap().len(), 2);

    std::fs::remove_dir_all(directory.path().join("gateway-answers")).unwrap();
    let rescanned = second
        .complete(chat(cost, PROMPT), "chat-key")
        .await
        .unwrap();
    assert_eq!(rescanned.text, ANSWER);
    let conflict = second
        .complete(chat(cost, "Changed prompt"), "chat-key")
        .await
        .err()
        .unwrap();
    assert_eq!(conflict.code, "idempotency_conflict");
    let submitted = chain.submitted.lock().unwrap().clone();
    assert_eq!(submitted.len(), 3);
    assert_eq!(submitted[0], submitted[2]);
    assert_ne!(submitted[0], submitted[1]);
    assert_eq!(chain.blocks.lock().unwrap().len(), 3);
    node.abort();
}

fn broadcast_transaction(body: &Value) -> RpcTransaction {
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    let number = |value: &Value| value.as_u64().unwrap();
    RpcTransaction {
        version: number(&body["version"]) as u16,
        inputs: body["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|input| keryx_rpc_core::RpcTransactionInput {
                previous_outpoint: RpcTransactionOutpoint {
                    transaction_id: text(&input["transaction_id"]).parse().unwrap(),
                    index: number(&input["index"]) as u32,
                },
                signature_script: hex::decode(text(&input["signature_script"])).unwrap(),
                sequence: text(&input["sequence"]).parse().unwrap(),
                sig_op_count: number(&input["sig_op_count"]) as u8,
                compute_budget: Default::default(),
                verbose_data: None,
            })
            .collect(),
        outputs: body["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|output| keryx_rpc_core::RpcTransactionOutput {
                value: number(&output["amount"]),
                script_public_key: keryx_consensus_core::tx::ScriptPublicKey::new(
                    number(&output["script_version"]) as u16,
                    hex::decode(text(&output["script_public_key"])).unwrap().into(),
                ),
                verbose_data: None,
                covenant: None,
            })
            .collect(),
        lock_time: number(&body["lock_time"]),
        subnetwork_id: text(&body["subnetwork_id"]).parse().unwrap(),
        gas: number(&body["gas"]),
        payload: hex::decode(text(&body["payload"])).unwrap(),
        storage_mass: 0,
        verbose_data: None,
    }
}

async fn mock_explorer(listener: TcpListener, chain: Arc<Chain>) {
    use axum::{
        Json, Router,
        extract::{Path, State},
        routing::{get, post},
    };
    async fn info(State(chain): State<Arc<Chain>>) -> Json<Value> {
        Json(json!({"network": NETWORK, "last_daa_score": chain.daa.load(Ordering::SeqCst)}))
    }
    async fn providers(State(chain): State<Arc<Chain>>) -> Json<Value> {
        let mut keys = vec![escrow_pubkey_of(&MINER_KEY).unwrap()];
        if chain.faults.unusable_key {
            let off_curve = (0u8..=255)
                .map(|byte| [byte; 32])
                .find(|key| secp256k1::XOnlyPublicKey::from_slice(key).is_err());
            keys.extend(off_curve);
        }
        if chain.faults.full_cohort {
            keys.extend((10..=136u8).map(|seed| escrow_pubkey_of(&[seed; 32]).unwrap()));
        }
        let providers: Vec<_> = chain
            .lineup()
            .tiers()
            .iter()
            .enumerate()
            .filter(|(tier, _)| [1, 2, 3].contains(tier))
            .flat_map(|(tier, served)| keys.iter().map(move |key| {
                json!({
                    "tier": tier, "model_id": hex::encode(served.model_id),
                    "identity": hex::encode([key[0]; 32]), "escrow_pubkey": hex::encode(key),
                })
            }))
            .collect();
        Json(json!({
            "virtual_daa_score": chain.daa.load(Ordering::SeqCst), "window_daa": 18_000,
            "cohort": providers, "window": providers,
        }))
    }
    async fn rate(State(chain): State<Arc<Chain>>) -> Json<Value> {
        let active = chain.lineup() == Lineup::H19;
        Json(json!({"block_hash": "", "daa_score": 0, "active": active, "rate": RATE, "accepted_rate": RATE}))
    }
    let app = Router::new()
        .route("/api/v1/info", get(info))
        .route("/api/v1/ai/providers", get(providers))
        .route("/api/v1/krx-rate", get(rate))
        .route(
            "/api/v1/addresses/{address}/utxos",
            get(|State(chain): State<Arc<Chain>>, Path(address): Path<String>| async move {
                Json(
                    chain
                        .utxos
                        .iter()
                        .map(|entry| {
                            json!({
                                "address": address,
                                "transaction_id": entry.outpoint.transaction_id.to_string(),
                                "index": entry.outpoint.index,
                                "amount_sompi": entry.utxo_entry.amount,
                                "script_version": entry.utxo_entry.script_public_key.version(),
                                "script_public_key": hex::encode(entry.utxo_entry.script_public_key.script()),
                                "block_daa_score": entry.utxo_entry.block_daa_score,
                                "is_coinbase": entry.utxo_entry.is_coinbase,
                            })
                        })
                        .collect::<Vec<_>>(),
                )
            }),
        )
        .route(
            "/api/v1/broadcast",
            post(|State(chain): State<Arc<Chain>>, Json(body): Json<Value>| async move {
                use axum::response::IntoResponse;
                {
                    let mut refusals = chain.faults.refusals.lock().unwrap();
                    if *refusals > 0 {
                        *refusals -= 1;
                        let refusal = json!({"error": "Rejected transaction 00: synthetic refusal"});
                        return (StatusCode::BAD_GATEWAY, Json(refusal)).into_response();
                    }
                }
                if body["subnetwork_id"] == SUBNETWORK_ID_AI_REQUEST_PART.to_string() {
                    let mut lost = chain.faults.lost_parts.lock().unwrap();
                    if *lost > 0 {
                        *lost -= 1;
                        let refusal = json!({"error": "the request part is not one its request still misses"});
                        return (StatusCode::BAD_GATEWAY, Json(refusal)).into_response();
                    }
                }
                {
                    let mut pauses = chain.faults.pauses.lock().unwrap();
                    if *pauses > 0 {
                        *pauses -= 1;
                        let paused = json!({"error": "Requests are paused. Nothing has been sent."});
                        return (StatusCode::SERVICE_UNAVAILABLE, Json(paused)).into_response();
                    }
                }
                Json(json!({"transaction_id": answer(&chain, broadcast_transaction(&body))}))
                    .into_response()
            }),
        )
        .route(
            "/api/v1/inference/{tx}",
            get(|State(chain): State<Arc<Chain>>, Path(tx): Path<String>| async move {
                let blocks = chain.blocks.lock().unwrap();
                let sealed: Vec<_> = blocks
                    .iter()
                    .flat_map(|(hash, block)| block.transactions.iter().map(move |t| (hash, t)))
                    .filter_map(|(hash, t)| {
                        let payload = AiResponsePayload::deserialize(&t.payload)?;
                        if hex::encode(payload.request_hash) != tx {
                            return None;
                        }
                        Some(json!({
                            "responder_pubkey": hex::encode(payload.responder?.escrow_pubkey),
                            "body": hex::encode(payload.private_body.as_ref()?),
                            "block_hash": hash.to_string(),
                        }))
                    })
                    .collect();
                Json(json!({"tx_id": tx, "sealed_responses": sealed}))
            }),
        )
        .with_state(chain);
    axum::serve(listener, app).await.unwrap();
}

#[tokio::test]
async fn explorer_mode_prepares_submits_and_opens_answers_without_a_node() {
    let directory = tempfile::tempdir().unwrap();
    let network = NetworkId::with_suffix(NetworkType::Testnet, 10);
    let wallet = {
        let store = Store::open(directory.path()).unwrap();
        store.wallet(network, true).unwrap()
    };
    let utxos = (1..=2)
        .map(|n| RpcUtxosByAddressesEntry {
            address: Some(wallet.address.clone()),
            outpoint: RpcTransactionOutpoint {
                transaction_id: RpcHash::from_bytes([0x20 + n; 32]),
                index: 0,
            },
            utxo_entry: RpcUtxoEntry::new(
                1_000_000_000,
                pay_to_address_script(&wallet.address),
                1,
                false,
                None,
            ),
        })
        .collect();
    let chain = Arc::new(Chain::new(utxos, Faults::default()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let explorer = tokio::spawn(mock_explorer(listener, chain.clone()));
    let config = Config {
        network,
        data_dir: directory.path().to_owned(),
        rpc_url: "ws://127.0.0.1:9".into(),
        encoding: WrpcEncoding::SerdeJson,
    };
    let backend = NativeBackend::connect(
        config,
        None,
        Some(base),
        Duration::from_secs(20),
        None,
        String::new(),
    )
    .await
    .unwrap();

    let models = backend.models().await.unwrap();
    assert_eq!(models[2].kind, "chat");
    assert_eq!(models[2].eligible_miners, 1);
    let paid = backend
        .complete(chat(models[2].cost_sompi, PROMPT), "explorer-chat")
        .await
        .unwrap();
    assert_eq!(paid.text, ANSWER);
    assert_eq!(paid.receipt.response_transaction_id, None);
    assert_eq!(paid.receipt.accepting_block, "01".repeat(32));
    let decided = backend
        .complete(decision(models[1].cost_sompi), "explorer-decision")
        .await
        .unwrap();
    assert_eq!(decided.decision.unwrap().selected_index, 1);
    let submitted = chain.submitted.lock().unwrap().clone();
    assert_eq!(submitted.len(), 2);
    assert_ne!(submitted[0], submitted[1]);
    assert!(!directory.path().join("gateway-cursors").exists());
    explorer.abort();
}

/// A backend on a mock explorer with the given faults and two funded outputs.
async fn faulty_explorer(
    directory: &std::path::Path,
    faults: Faults,
) -> (NativeBackend, Arc<Chain>, tokio::task::JoinHandle<()>) {
    let network = NetworkId::with_suffix(NetworkType::Testnet, 10);
    let wallet = {
        let store = Store::open(directory).unwrap();
        store.wallet(network, true).unwrap()
    };
    let utxos = (1..=2)
        .map(|n| RpcUtxosByAddressesEntry {
            address: Some(wallet.address.clone()),
            outpoint: RpcTransactionOutpoint {
                transaction_id: RpcHash::from_bytes([0x30 + n; 32]),
                index: 0,
            },
            utxo_entry: RpcUtxoEntry::new(
                1_000_000_000,
                pay_to_address_script(&wallet.address),
                1,
                false,
                None,
            ),
        })
        .collect();
    let chain = Arc::new(Chain::new(utxos, faults));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let explorer = tokio::spawn(mock_explorer(listener, chain.clone()));
    let config = Config {
        network,
        data_dir: directory.to_owned(),
        rpc_url: "ws://127.0.0.1:9".into(),
        encoding: WrpcEncoding::SerdeJson,
    };
    let backend = NativeBackend::connect(
        config,
        None,
        Some(base),
        Duration::from_secs(20),
        None,
        String::new(),
    )
    .await
    .unwrap();
    (backend, chain, explorer)
}

fn spent(directory: &std::path::Path) -> u64 {
    fs::read(directory.join("gateway-spending.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .map_or(0, |value| value["sompi"].as_u64().unwrap())
}

/// Request files in `directory`, not counting sub-directories.
fn requests(directory: &std::path::Path) -> usize {
    fs::read_dir(directory).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|entry| entry.path().is_file())
            .count()
    })
}

#[tokio::test]
async fn explorer_mode_stops_before_paying_when_a_cohort_key_is_unusable() {
    let directory = tempfile::tempdir().unwrap();
    let faults = Faults {
        unusable_key: true,
        ..Faults::default()
    };
    let (backend, chain, explorer) = faulty_explorer(directory.path(), faults).await;
    let models = backend.models().await.unwrap();
    // The network only admits a request sealed to the whole cohort: nothing is signed or counted.
    let Err(stopped) = backend
        .complete(chat(models[2].cost_sompi, PROMPT), "unusable")
        .await
    else {
        panic!("a request was sealed past an unusable key");
    };
    assert_eq!(stopped.code, "preparation_failed");
    assert_eq!(requests(&directory.path().join("signed-requests")), 0);
    assert_eq!(spent(directory.path()), 0);
    assert!(chain.submitted.lock().unwrap().is_empty());
    explorer.abort();
}

#[tokio::test]
async fn explorer_mode_recovers_from_a_refusal_and_a_misshapen_answer() {
    let directory = tempfile::tempdir().unwrap();
    let faults = Faults {
        refusals: Mutex::new(1),
        misshapen_decision: true,
        ..Faults::default()
    };
    let (backend, chain, explorer) = faulty_explorer(directory.path(), faults).await;
    let models = backend.models().await.unwrap();
    let jobs = directory.path().join("signed-requests");
    let (chat_cost, decision_cost) = (models[2].cost_sompi, models[1].cost_sompi);

    // Two outputs for three requests: it only works if the refused one frees its input. The
    // refused request is set aside, not deleted, and its cost stays counted.
    let Err(refused) = backend.complete(chat(chat_cost, PROMPT), "refused").await else {
        panic!("a refused broadcast returned an answer");
    };
    assert_eq!(refused.code, "keryx_submission_rejected");
    assert_eq!((requests(&jobs), requests(&jobs.join("refused"))), (0, 1));
    assert_eq!(spent(directory.path()), chat_cost);
    assert!(chain.submitted.lock().unwrap().is_empty());
    assert!(backend.store.reserved(NETWORK).unwrap().is_empty());

    let paid = backend.complete(chat(chat_cost, PROMPT), "chat").await.unwrap();
    assert_eq!(paid.text, ANSWER);
    // A signed request holds its input for a while, then no longer; an age that cannot be read
    // keeps holding it.
    assert_eq!(backend.store.reserved(NETWORK).unwrap().len(), 1);
    let saved = fs::read_dir(&jobs)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.is_file())
        .unwrap();
    let dated = |shift: i64| {
        let now = SystemTime::now();
        let time = if shift < 0 {
            now - Duration::from_secs(shift.unsigned_abs())
        } else {
            now + Duration::from_secs(shift.unsigned_abs())
        };
        fs::File::options()
            .write(true)
            .open(&saved)
            .unwrap()
            .set_modified(time)
            .unwrap();
        backend.store.reserved(NETWORK).unwrap().len()
    };
    assert_eq!(dated(3_600), 1);
    assert_eq!(dated(-16 * 60), 0);

    // The answer with one score too many is skipped for the well-formed one.
    let decided = backend
        .complete(decision(decision_cost), "decision")
        .await
        .unwrap()
        .decision
        .unwrap();
    assert_eq!((decided.scores.len(), decided.selected_index), (2, 1));
    assert_eq!(chain.submitted.lock().unwrap().len(), 2);
    assert_eq!(spent(directory.path()), 2 * chat_cost + decision_cost);
    explorer.abort();
}

#[tokio::test]
async fn a_pause_costs_nothing_and_stops_new_requests() {
    let directory = tempfile::tempdir().unwrap();
    let faults = Faults { pauses: Mutex::new(1), ..Faults::default() };
    let (backend, chain, explorer) = faulty_explorer(directory.path(), faults).await;
    let cost = backend.models().await.unwrap()[2].cost_sompi;
    let jobs = directory.path().join("signed-requests");
    // The second one is refused before anything is signed: the mock would accept it.
    for key in ["first", "second", "first"] {
        let paused = backend.complete(chat(cost, PROMPT), key).await.err().unwrap();
        assert_eq!(paused.code, "keryx_requests_paused");
        assert_eq!((requests(&jobs), requests(&jobs.join("refused"))), (0, 1));
        assert_eq!(spent(directory.path()), 0);
    }
    assert!(chain.submitted.lock().unwrap().is_empty());
    assert!(backend.store.reserved(NETWORK).unwrap().is_empty());
    // Once the pause is over, the same key sends its request.
    *backend.paused_until.lock().unwrap() = Some((Instant::now(), PAUSE_CHECK));
    assert_eq!(backend.complete(chat(cost, PROMPT), "first").await.unwrap().text, ANSWER);
    assert_eq!(spent(directory.path()), cost);
    assert!(backend.paused_until.lock().unwrap().is_none());

    // A sent request whose answer was lost is still found during a pause.
    fs::remove_dir_all(directory.path().join("gateway-answers")).unwrap();
    *chain.faults.pauses.lock().unwrap() = 1;
    assert_eq!(backend.complete(chat(cost, PROMPT), "first").await.unwrap().text, ANSWER);
    assert_eq!(spent(directory.path()), cost);

    // The API's word gives back so much a day, and only on the day it was spent.
    let day = today();
    for _ in 0..MAX_REFUNDS + 5 {
        backend.record_spending(10).unwrap();
        backend.refund(10, day).unwrap();
    }
    assert_eq!(backend.spending().unwrap().refunds, MAX_REFUNDS);
    assert_eq!(spent(directory.path()), cost + 10 * 6);
    explorer.abort();
}

#[tokio::test]
async fn a_saved_answer_does_not_wait_for_another_request() {
    let directory = tempfile::tempdir().unwrap();
    let (backend, _chain, explorer) = faulty_explorer(directory.path(), Faults::default()).await;
    let cost = backend.models().await.unwrap()[2].cost_sompi;
    let paid = backend.complete(chat(cost, PROMPT), "chat").await.unwrap();
    // Another request is being prepared.
    let _busy = backend.prepare_lock.lock().await;
    let again = timeout(Duration::from_secs(2), backend.complete(chat(cost, PROMPT), "chat")).await;
    let again = again.expect("a saved answer waited for the lock").unwrap();
    assert_eq!(again.receipt.request_transaction_id, paid.receipt.request_transaction_id);
    explorer.abort();
}

/// Text of long random words, `len` bytes long, ending with the prompt the miner expects.
fn dense(len: usize) -> String {
    use rand::{Rng, SeedableRng, rngs::StdRng};
    let mut rng = StdRng::seed_from_u64(3);
    let mut text = String::new();
    while text.len() < len {
        text.extend((0..14).map(|_| rng.gen_range('a'..='z')));
        text.push(' ');
    }
    text + PROMPT
}

#[tokio::test]
async fn h19_prices_a_request_by_its_size_and_sends_a_long_prompt_in_parts() {
    let directory = tempfile::tempdir().unwrap();
    let faults = Faults { lost_parts: Mutex::new(1), full_cohort: true, ..Faults::default() };
    let (backend, chain, explorer) = faulty_explorer(directory.path(), faults).await;
    assert_eq!(backend.lineup().await.unwrap(), Lineup::H18);
    chain.daa.store(H19_DAA, Ordering::SeqCst);
    assert_eq!(backend.lineup().await.unwrap(), Lineup::H19);
    let models = backend.models().await.unwrap();
    let kinds: Vec<_> = models.iter().map(|model| model.kind.as_str()).collect();
    assert_eq!(kinds, ["decision", "decision", "chat", "decision", "chat", "chat", "chat", "chat", "chat"]);
    assert!(models.iter().all(|model| model.name != "unknown"));

    let paid = backend.complete(chat(u64::MAX, PROMPT), "short").await.unwrap();
    assert_eq!(paid.text, ANSWER);
    let short_cost = paid.receipt.cost_sompi;
    assert!(short_cost < models[2].cost_sompi);

    // The cap applies to the price of this very request, before anything is signed.
    let long = dense(195_000);
    let refused = backend.complete(chat(short_cost, &long), "long").await.err().unwrap();
    assert_eq!(refused.code, "spending_limit");
    assert_eq!(spent(directory.path()), short_cost);

    // A part refused once is sent again.
    let paid = backend.complete(chat(u64::MAX, &long), "long").await.unwrap();
    assert_eq!(paid.text, ANSWER);
    assert!(paid.receipt.cost_sompi > 10 * short_cost);
    let request = backend.store.get(&paid.receipt.request_transaction_id).unwrap();
    assert!(request.parts.len() > 1);
    assert_eq!(*chain.faults.lost_parts.lock().unwrap(), 0);
    assert_eq!(chain.split.lock().unwrap()[0].2.len(), request.parts.len());

    explorer.abort();
}

#[tokio::test]
async fn h19_serves_the_new_decision_tier_and_keeps_the_daily_limit() {
    let directory = tempfile::tempdir().unwrap();
    let (mut backend, chain, explorer) = faulty_explorer(directory.path(), Faults::default()).await;
    chain.daa.store(H19_DAA, Ordering::SeqCst);
    let mut input = decision(u64::MAX);
    input.tier = 3;
    let decided = backend.complete(input, "decision").await.unwrap();
    assert_eq!(decided.decision.unwrap().selected_index, 1);

    backend.daily_limit = Some(decided.receipt.cost_sompi + 1);
    let refused = backend.complete(chat(u64::MAX, PROMPT), "over").await.err().unwrap();
    assert_eq!(refused.code, "daily_limit_reached");
    assert_eq!(spent(directory.path()), decided.receipt.cost_sompi);
    explorer.abort();
}
