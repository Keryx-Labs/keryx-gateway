use crate::{
    AnswerContent, Config, LocalRequest, RelayStatus, RequestInput, answer_content, decrypt,
    node::{Broadcast, ChangeMaturing, Node, OverBudget, request_model},
    relay_body, relay_client, response_status,
    store::{self, Store},
};
use axum::http::StatusCode;
use keryx_consensus_core::{
    config::params::{
        CERNO_27B_MODEL_ID, DEEPSEEK_V4_1_FLASH_1214_MODEL_ID, DEEPSEEK_V4_1_FLASH_MODEL_ID,
        GEMMA_4_26B_A4B_MODEL_ID, GEMMA_4_26B_A4B_SMALL_MODEL_ID, GLIDE_9B_MODEL_ID,
        GLM_5_3_FLASH_MODEL_ID, INKLING_2_MINI_MODEL_ID, INKLING_2_MINI_Q6_MODEL_ID,
        KEV_4B_MODEL_ID, LING_3_2_AIR_MODEL_ID, Lineup, Params, QWEN3_8_27B_TURBO_MODEL_ID,
        QWEN4_35B_A3B_MODEL_ID, is_decision_model,
    },
    subnets::SUBNETWORK_ID_AI_RESPONSE,
};
use keryx_inference::{
    AiRequestPayload, AiResponsePayload, MIN_AI_REQUEST_PRIORITY_FEE, PrivateRequestSecret, open_response,
};
use keryx_rpc_core::RpcHash;
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
    sync::{
        Mutex as SyncMutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::Mutex,
    time::{sleep, timeout},
};

use super::{ApiError, Backend, ChatModel, Completion, Receipt};

#[cfg(test)]
mod direct;
#[cfg(test)]
mod replay;

const SCAN_INTERVAL: Duration = Duration::from_secs(3);
const BLOCK_POLL: Duration = Duration::from_secs(1);
/// Pause between two looks at change that is maturing.
const CHANGE_POLL: Duration = Duration::from_secs(1);
/// How long new requests are refused without being signed once Keryx takes none. Doubled each time
/// it still takes none.
const PAUSE_CHECK: Duration = Duration::from_secs(30);
const PAUSE_CHECK_MAX: Duration = Duration::from_secs(300);
/// Paused requests given back per day. That they were not sent is only the API's word: past this,
/// their cost stays counted.
const MAX_REFUNDS: u32 = 50;
/// Most time from a new request to its signature.
pub(super) const PREPARE_WAIT: Duration = Duration::from_secs(60);

const MODEL_NAMES: &[([u8; 32], &str)] = &[
    (KEV_4B_MODEL_ID, "Kev-4B"),
    (GLIDE_9B_MODEL_ID, "GLiDE-9B"),
    (GEMMA_4_26B_A4B_MODEL_ID, "Gemma-4-26B-A4B"),
    (INKLING_2_MINI_MODEL_ID, "Inkling-2-Mini"),
    (QWEN3_8_27B_TURBO_MODEL_ID, "Qwen3.8-27B-TURBO"),
    (LING_3_2_AIR_MODEL_ID, "Ling-3.2-air"),
    (GLM_5_3_FLASH_MODEL_ID, "GLM-5.3-Flash"),
    (DEEPSEEK_V4_1_FLASH_MODEL_ID, "DeepSeek-V4.1-Flash"),
    (GEMMA_4_26B_A4B_SMALL_MODEL_ID, "Gemma-4-26B-A4B"),
    (CERNO_27B_MODEL_ID, "Cerno-27B"),
    (INKLING_2_MINI_Q6_MODEL_ID, "Inkling-2-Mini"),
    (QWEN4_35B_A3B_MODEL_ID, "Qwen4-35B-A3B"),
    (DEEPSEEK_V4_1_FLASH_1214_MODEL_ID, "DeepSeek-V4.1-Flash-1214"),
];

pub(super) struct NativeBackend {
    network: String,
    params: Params,
    node: Node,
    store: Store,
    /// `None` talks to the node or the explorer API; `Some` submits and tracks through a Keryx relay.
    relay: Option<String>,
    client: Client,
    prepare_lock: Mutex<()>,
    /// Set once the H19 lineup was seen: it is the last one, and needs no other look.
    h19_seen: AtomicBool,
    /// Held while the spending counter is read and replaced.
    spending_lock: SyncMutex<()>,
    /// Until when no new request is signed, after Keryx said that it takes none, and the pause used.
    paused_until: SyncMutex<Option<(Instant, Duration)>>,
    wait: Duration,
    data_dir: PathBuf,
    daily_limit: Option<u64>,
    web_endpoint: String,
}

#[derive(Deserialize)]
struct Catalog {
    network: String,
    synced: bool,
    inference_active: bool,
    virtual_daa_score: u64,
    models: Vec<ChatModel>,
}

#[derive(Default, Serialize, Deserialize)]
struct Spending {
    day: u64,
    sompi: u64,
    /// Paused requests whose cost was given back that day.
    #[serde(default)]
    refunds: u32,
}

/// Name under which the request of an idempotency key is saved.
fn saved_key(idempotency_key: &str) -> String {
    let mut key = Sha256::new();
    key.update(b"keryx-gateway:v1\0");
    key.update(idempotency_key.as_bytes());
    hex::encode(key.finalize())
}

fn today() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() / 86_400)
}

impl NativeBackend {
    pub(super) async fn connect(
        config: Config,
        relay: Option<String>,
        explorer: Option<String>,
        wait: Duration,
        daily_limit: Option<u64>,
        web_endpoint: String,
    ) -> anyhow::Result<Self> {
        let client = relay_client()?;
        let store = Store::open(&config.data_dir)?;
        let wallet = store.wallet(config.network, false)?;
        let node = match explorer {
            Some(base) => Node::explorer(config.network, wallet, base)?,
            None => Node::connect(&config, wallet).await?,
        };
        Ok(Self {
            network: config.network.to_string(),
            params: Params::from(config.network),
            node,
            store,
            relay,
            client,
            prepare_lock: Mutex::new(()),
            h19_seen: AtomicBool::new(false),
            spending_lock: SyncMutex::default(),
            paused_until: SyncMutex::default(),
            wait,
            data_dir: config.data_dir,
            daily_limit,
            web_endpoint,
        })
    }

    fn spending_path(&self) -> PathBuf {
        self.data_dir.join("gateway-spending.json")
    }

    fn cursor_path(&self, request: &LocalRequest) -> PathBuf {
        self.data_dir
            .join("gateway-cursors")
            .join(request.transaction_id.to_string())
    }

    /// Where the first answer to `request` is kept, so that a retry returns it unchanged.
    fn answer_path(&self, request: &LocalRequest) -> PathBuf {
        self.data_dir
            .join("gateway-answers")
            .join(format!("{}.json", request.transaction_id))
    }

    /// What was spent on the saved day, or on a new one. A counter that cannot be read is an error:
    /// the daily limit must not start over. Neither does a clock that steps back reset it.
    fn spending(&self) -> anyhow::Result<Spending> {
        let saved = match fs::read(self.spending_path()) {
            Ok(bytes) => serde_json::from_slice::<Spending>(&bytes)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Spending::default(),
            Err(error) => return Err(error.into()),
        };
        let day = today();
        Ok(if saved.day >= day { saved } else { Spending { day, ..Spending::default() } })
    }

    fn record_spending(&self, cost: u64) -> anyhow::Result<()> {
        self.change_spending(|spending| spending.sompi = spending.sompi.saturating_add(cost))
    }

    /// Gives back the cost of a request signed on `day` that was never sent.
    fn refund(&self, cost: u64, day: u64) -> anyhow::Result<()> {
        self.change_spending(|spending| {
            if spending.day == day && spending.refunds < MAX_REFUNDS {
                spending.refunds += 1;
                spending.sompi = spending.sompi.saturating_sub(cost);
            }
        })
    }

    fn change_spending(&self, change: impl Fn(&mut Spending)) -> anyhow::Result<()> {
        let _guard = self.spending_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let mut spending = self.spending()?;
        change(&mut spending);
        // Replaced in one step: a crash never leaves a half-written counter.
        store::replace(&self.spending_path(), &serde_json::to_vec(&spending)?)
    }

    /// Sets a refused request aside: its inputs and its key are free again. Its cost stays
    /// counted for the day, since the refusal is only the word of the node or API that gave it.
    /// Done at once, with no lock to wait for, so a dropped call cannot leave it half done.
    fn set_aside(&self, request: &LocalRequest) -> Result<(), ApiError> {
        self.store
            .set_aside(&request.transaction_id.to_string())
            .map_err(|_| ApiError::internal())?;
        let _ = fs::remove_file(self.cursor_path(request));
        Ok(())
    }

    /// Broadcasts the request. A new request the network refuses is set aside; an unsettled
    /// outcome is left to the wait for an answer, and to a retry with the same key.
    async fn broadcast(&self, request: &LocalRequest, fresh: bool) -> Result<(), ApiError> {
        let day = today();
        let outcome = self.node.submit(&request.transaction).await;
        if matches!(outcome, Broadcast::Sent | Broadcast::Unknown)
            && let Err(error) = self.node.submit_parts(request).await
            && fresh
        {
            eprintln!("keryx-gateway: request {}: {error:#}", request.transaction_id);
        }
        match outcome {
            Broadcast::Paused => {
                if !fresh {
                    // It may have been sent before the pause: its answer is still looked for.
                    return Ok(());
                }
                let mut paused = self.paused_until.lock().unwrap_or_else(PoisonError::into_inner);
                let pause = paused.map_or(PAUSE_CHECK, |(_, last)| (2 * last).min(PAUSE_CHECK_MAX));
                *paused = Some((Instant::now() + pause, pause));
                drop(paused);
                self.set_aside(request)?;
                self.refund(request.cost_sompi, day).map_err(|_| ApiError::internal())?;
                Err(refusal(true))
            }
            Broadcast::Rejected if fresh => {
                self.set_aside(request)?;
                Err(refusal(false))
            }
            Broadcast::Sent => {
                *self.paused_until.lock().unwrap_or_else(PoisonError::into_inner) = None;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// The saved request for this key. It must be the same request.
    fn saved(&self, key: &str, fingerprint: &str) -> Result<Option<LocalRequest>, ApiError> {
        let Some(saved) = self.store.prepared(key).map_err(|_| ApiError::internal())? else {
            return Ok(None);
        };
        if saved.prepare_fingerprint.as_deref() != Some(fingerprint) {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "idempotency_conflict",
                "This Idempotency-Key, payment or payment identifier belongs to a different request.",
            ));
        }
        if saved.network != self.network {
            return Err(ApiError::internal());
        }
        Ok(Some(saved))
    }

    /// The saved request for this key, or a newly signed one. The flag is true for a new request.
    async fn signed_request(
        &self,
        mut input: RequestInput,
        idempotency_key: &str,
    ) -> Result<(LocalRequest, bool), ApiError> {
        let key = saved_key(idempotency_key);
        let mut digest = Sha256::new();
        digest.update([input.tier]);
        digest.update(input.max_tokens.to_le_bytes());
        digest.update(input.prompt.as_bytes());
        if let Some(decision) = &input.decision {
            digest.update(b"\0decision\0");
            digest.update(serde_json::to_vec(decision).map_err(|_| ApiError::internal())?);
        }
        if let Some(query) = input.augment.as_ref().and_then(|a| a.web_query.as_ref()) {
            digest.update(b"\0web\0");
            digest.update(query.as_bytes());
        }
        let fingerprint = hex::encode(digest.finalize());

        // Looked up before any lock, so that a saved request never waits for another to be prepared.
        if let Some(saved) = self.saved(&key, &fingerprint)? {
            return Ok((saved, false));
        }
        let paused = *self.paused_until.lock().unwrap_or_else(PoisonError::into_inner);
        if paused.is_some_and(|(until, _)| Instant::now() < until) {
            return Err(refusal(true));
        }

        let model = self
            .models()
            .await?
            .into_iter()
            .find(|model| {
                model.tier == input.tier && (model.kind == "decision") == input.decision.is_some()
            })
            .ok_or_else(if input.decision.is_some() {
                ApiError::decision_model_not_found
            } else {
                ApiError::model_not_found
            })?;
        if model.eligible_miners == 0 {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "no_provider",
                "The model has no eligible Keryx provider.",
            ));
        }
        let mut model_id = [0; 32];
        hex::decode_to_slice(&model.model_id, &mut model_id).map_err(|_| invalid_reply())?;
        store::prune(&self.data_dir.join("gateway-answers"), store::RETENTION);
        store::prune(&self.data_dir.join("gateway-cursors"), store::RETENTION);
        let web_sources =
            super::prompt::finish(&mut input, &self.client, &self.web_endpoint, self.lineup().await?)
                .await?;
        let request_limit = input.max_cost;
        // The store locks this wallet across processes. This guard serializes input selection and
        // durable writes within the gateway. It is let go while change matures.
        let (_guard, mut request) = loop {
            let guard = self.prepare_lock.lock().await;
            if let Some(saved) = self.saved(&key, &fingerprint)? {
                return Ok((saved, false));
            }
            let spent = self.spending().map_err(|error| {
                eprintln!("keryx-gateway: the daily spending counter cannot be read: {error:#}");
                ApiError::internal()
            })?;
            let left = self.daily_limit.map_or(u64::MAX, |limit| limit.saturating_sub(spent.sompi));
            input.max_cost = request_limit.min(left);
            let reserved = self
                .store
                .reserved(&self.network)
                .map_err(|_| ApiError::internal())?;
            match self.node.prepare(&input, Some(model_id), &reserved, false).await {
                Ok(request) => break (guard, request),
                Err(error) if error.downcast_ref::<ChangeMaturing>().is_some() => {
                    drop(guard);
                    sleep(CHANGE_POLL).await;
                }
                Err(error) if error.downcast_ref::<OverBudget>().is_some() => {
                    let over = error.downcast_ref::<OverBudget>().map_or(0, |over| over.cost);
                    return Err(if over > request_limit {
                        ApiError::new(
                            StatusCode::PAYMENT_REQUIRED,
                            "spending_limit",
                            "This request exceeds the configured request spending limit.",
                        )
                    } else {
                        ApiError::new(
                            StatusCode::TOO_MANY_REQUESTS,
                            "daily_limit_reached",
                            "The configured daily spending limit is reached.",
                        )
                    });
                }
                Err(error) => {
                    // The operator's log says why; the client gets the generic refusal.
                    eprintln!("keryx-gateway: request preparation failed: {error:#}");
                    return Err(ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "preparation_failed",
                        "The wallet could not prepare the request. Check the trusted node, provider availability, and wallet funding.",
                    ));
                }
            }
        };
        request.prepare_key = Some(key);
        request.prepare_fingerprint = Some(fingerprint);
        request.web_sources = web_sources;
        if self.relay.is_none() && !self.node.is_explorer() {
            // Answers are searched from the sink seen before the first broadcast.
            let sink = self.node.sink().await.map_err(node_error)?;
            let path = self.cursor_path(&request);
            fs::create_dir_all(path.parent().expect("cursor directory"))
                .and_then(|()| fs::write(&path, sink.to_string()))
                .map_err(|_| ApiError::internal())?;
        }
        // Counted before it is saved: a failure between the two can only count too much.
        self.record_spending(request.cost_sompi)
            .map_err(|_| ApiError::internal())?;
        self.store
            .save(&request)
            .map_err(|_| ApiError::internal())?;
        Ok((request, true))
    }

    async fn wait_for_answer(
        &self,
        relay: &str,
        request: &LocalRequest,
        fresh: bool,
        options: Option<usize>,
    ) -> Result<Completion, ApiError> {
        let id = request.transaction_id.to_string();
        let submission = format!("{relay}/v1/requests");
        let poll_url = format!("{submission}/{id}");
        let receipt = self
            .client
            .post(submission)
            .json(&request.public())
            .send()
            .await;
        let mut status = match relay_status(receipt, request, true).await {
            Err(error) if fresh && error.code == "keryx_submission_rejected" => {
                self.set_aside(request)?;
                return Err(refusal(false));
            }
            other => other?,
        };
        loop {
            if let Some(status) = status
                && let Some(answer) = decrypt(request, &status, |content| usable(content, options))
                    .map_err(|_| invalid_reply())?
            {
                return completion(
                    request,
                    answer.content,
                    Some(answer.transaction_id),
                    answer.accepting_block,
                );
            }
            sleep(SCAN_INTERVAL).await;
            status = relay_status(self.client.get(&poll_url).send().await, request, false).await?;
        }
    }

    /// Broadcasts the request to the node and reads blocks until a sealed answer opens.
    async fn wait_on_node(
        &self,
        request: &LocalRequest,
        fresh: bool,
        options: Option<usize>,
    ) -> Result<Completion, ApiError> {
        self.broadcast(request, fresh).await?;
        let secret =
            PrivateRequestSecret::from_hex(&request.secret).map_err(|_| ApiError::internal())?;
        let request_id = request.transaction_id.as_bytes();
        let decision = request.is_decision().map_err(|_| ApiError::internal())?;
        let mut low = match fs::read_to_string(self.cursor_path(request))
            .ok()
            .and_then(|text| text.trim().parse::<RpcHash>().ok())
        {
            Some(cursor) => cursor,
            None => self.node.sink().await.map_err(node_error)?,
        };
        let mut seen = HashSet::new();
        loop {
            let page = self
                .node
                .blocks_from(low)
                .await
                .map_err(node_error)?;
            for (hash, block) in page.block_hashes.iter().zip(&page.blocks) {
                if !seen.insert(*hash) {
                    continue;
                }
                for tx in &block.transactions {
                    if tx.subnetwork_id != SUBNETWORK_ID_AI_RESPONSE {
                        continue;
                    }
                    let Some(payload) = AiResponsePayload::deserialize(&tx.payload) else {
                        continue;
                    };
                    let (Some(responder), Some(body)) = (payload.responder, &payload.private_body)
                    else {
                        continue;
                    };
                    if payload.request_hash != request_id {
                        continue;
                    }
                    let Ok(plain) =
                        open_response(&secret, &request_id, &responder.escrow_pubkey, body)
                    else {
                        continue;
                    };
                    let Some(content) =
                        answer_content(decision, plain).filter(|content| usable(content, options))
                    else {
                        continue;
                    };
                    return completion(
                        request,
                        content,
                        tx.verbose_data
                            .as_ref()
                            .map(|data| data.transaction_id.to_string()),
                        hash.to_string(),
                    );
                }
            }
            match page.block_hashes.last() {
                Some(last) if *last != low => low = *last,
                _ => sleep(BLOCK_POLL).await,
            }
        }
    }

    /// Broadcasts the request through the explorer API and polls it until a sealed answer opens.
    async fn wait_on_explorer(
        &self,
        request: &LocalRequest,
        fresh: bool,
        options: Option<usize>,
    ) -> Result<Completion, ApiError> {
        self.broadcast(request, fresh).await?;
        let secret =
            PrivateRequestSecret::from_hex(&request.secret).map_err(|_| ApiError::internal())?;
        let request_id = request.transaction_id.as_bytes();
        let decision = request.is_decision().map_err(|_| ApiError::internal())?;
        loop {
            for sealed in self
                .node
                .sealed_answers(&request.transaction_id)
                .await
                .unwrap_or_default()
            {
                let Ok(plain) =
                    open_response(&secret, &request_id, &sealed.escrow_pubkey, &sealed.body)
                else {
                    continue;
                };
                if let Some(content) =
                    answer_content(decision, plain).filter(|content| usable(content, options))
                {
                    return completion(request, content, None, sealed.block_hash);
                }
            }
            sleep(SCAN_INTERVAL).await;
        }
    }

    async fn relay_models(&self, relay: &str) -> Result<Vec<ChatModel>, ApiError> {
        let response = self
            .client
            .get(format!("{relay}/v1/models"))
            .send()
            .await
            .map_err(|_| relay_unavailable())?;
        if !response.status().is_success() {
            return Err(relay_unavailable());
        }
        let body = relay_body(response).await.map_err(|_| invalid_reply())?;
        let catalog: Catalog = serde_json::from_slice(&body).map_err(|_| invalid_reply())?;
        if catalog.network != self.network {
            return Err(invalid_reply());
        }
        if !catalog.synced || !catalog.inference_active {
            return Err(relay_unavailable());
        }
        if !self
            .params
            .h18_activation
            .is_active(catalog.virtual_daa_score)
        {
            return Ok(Vec::new());
        }
        let mut models = Vec::new();
        for model in catalog.models {
            let (lineup, id, flat_reward) =
                request_model(&self.params, catalog.virtual_daa_score, model.tier)
                    .map_err(|_| invalid_reply())?;
            if model.kind != kind(&id, lineup) {
                continue;
            }
            // From H19 the listed cost follows the rate and only informs: the node prices the request.
            if model.model_id != hex::encode(id)
                || flat_reward.is_some_and(|reward| model.cost_sompi != reward + MIN_AI_REQUEST_PRIORITY_FEE)
            {
                return Err(invalid_reply());
            }
            models.push(model);
        }
        models.sort_unstable_by_key(|model| model.tier);
        models.dedup_by_key(|model| model.tier);
        Ok(models)
    }

    async fn node_models(&self) -> Result<Vec<ChatModel>, ApiError> {
        let (daa, tiers) = self.node.catalog().await.map_err(node_error)?;
        if !self.params.h18_activation.is_active(daa) {
            return Ok(Vec::new());
        }
        let lineup = Lineup::at(self.params.h18_activation, self.params.h19_activation, daa);
        Ok(tiers
            .into_iter()
            .map(|(tier, model, cost, miners)| ChatModel {
                tier,
                model_id: hex::encode(model),
                name: MODEL_NAMES
                    .iter()
                    .find(|(id, _)| *id == model)
                    .map_or("unknown", |(_, name)| name)
                    .to_owned(),
                kind: kind(&model, lineup).to_owned(),
                cost_sompi: cost,
                eligible_miners: miners,
            })
            .collect())
    }
}

impl Backend for NativeBackend {
    async fn lineup(&self) -> Result<Lineup, ApiError> {
        if self.h19_seen.load(Ordering::Relaxed) {
            return Ok(Lineup::H19);
        }
        let lineup = self.node.lineup().await.map_err(node_error)?;
        self.h19_seen.store(lineup == Lineup::H19, Ordering::Relaxed);
        Ok(lineup)
    }

    fn keeps(&self, idempotency_key: &str) -> Result<bool, ApiError> {
        self.store
            .prepared(&saved_key(idempotency_key))
            .map(|saved| saved.is_some())
            .map_err(|_| ApiError::internal())
    }

    async fn models(&self) -> Result<Vec<ChatModel>, ApiError> {
        match &self.relay {
            Some(relay) => self.relay_models(relay).await,
            None => self.node_models().await,
        }
    }

    async fn complete(
        &self,
        input: RequestInput,
        idempotency_key: &str,
    ) -> Result<Completion, ApiError> {
        // Number of options a decision must score: an answer of another shape is not this one's.
        let options = input.decision.as_ref().map(|decision| decision.options.len());
        // Safe to stop at any wait: there is none between the counting of a request and its saving.
        let (request, fresh) = timeout(PREPARE_WAIT, self.signed_request(input, idempotency_key))
            .await
            .unwrap_or_else(|_| {
                eprintln!("keryx-gateway: a request was not prepared in time");
                Err(ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "preparation_timeout",
                    "The request could not be prepared in time. Nothing was sent; retry shortly.",
                ))
            })?;
        let id = request.transaction_id.to_string();
        let saved = self.answer_path(&request);
        if let Some(done) = fs::read(&saved)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Completion>(&bytes).ok())
        {
            return Ok(done);
        }
        let answer = async {
            match &self.relay {
                Some(relay) => self.wait_for_answer(relay, &request, fresh, options).await,
                None if self.node.is_explorer() => {
                    self.wait_on_explorer(&request, fresh, options).await
                }
                None => self.wait_on_node(&request, fresh, options).await,
            }
        };
        let result = timeout(self.wait, answer).await.unwrap_or_else(|_| {
            Err(ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "keryx_request_pending",
                "Keryx has not returned a confirmed answer. Retry with the same Idempotency-Key.",
            ))
        });
        if let Ok(done) = &result
            && let Ok(bytes) = serde_json::to_vec(done)
        {
            let mut dir = fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
            let _ = dir
                .recursive(true)
                .create(saved.parent().expect("answer directory"))
                .map_err(anyhow::Error::from)
                .and_then(|()| crate::store::persist(&saved, &bytes));
        }
        result.map_err(|error| error.for_transaction(&id))
    }
}

fn kind(model: &[u8; 32], lineup: Lineup) -> &'static str {
    if is_decision_model(model, lineup) { "decision" } else { "chat" }
}

/// Whether an opened answer can be returned: a decision must score each option once. An answer
/// that fails this is skipped, so another miner's answer can still be used. Empty chat text is a
/// possible model output and is returned as it is.
fn usable(content: &AnswerContent, options: Option<usize>) -> bool {
    match content {
        AnswerContent::Chat { .. } => true,
        AnswerContent::Decision { decision } => {
            options.is_none_or(|count| decision.scores.len() == count)
        }
    }
}

/// The error for a new request that was not sent: paused for now, or refused as signed.
fn refusal(paused: bool) -> ApiError {
    if paused {
        return ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "keryx_requests_paused",
            "Keryx is not taking requests for now. Nothing was sent; retry later with the same Idempotency-Key.",
        );
    }
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "keryx_submission_rejected",
        "Keryx rejected the signed transaction. It was set aside; its cost stays counted today.",
    )
}

fn completion(
    request: &LocalRequest,
    content: AnswerContent,
    response_transaction_id: Option<String>,
    accepting_block: String,
) -> Result<Completion, ApiError> {
    let (text, tokens, decision) = match content {
        AnswerContent::Chat { text, tokens } => (text, tokens, None),
        AnswerContent::Decision { decision } => (String::new(), None, Some(decision)),
    };
    let payload = AiRequestPayload::deserialize(&request.transaction.payload).ok_or_else(ApiError::internal)?;
    Ok(Completion {
        sources: request.web_sources.clone(),
        truncated: tokens.is_some_and(|tokens| tokens >= payload.max_tokens),
        text,
        decision,
        receipt: Receipt {
            network: request.network.clone(),
            model_id: hex::encode(request.model_id().map_err(|_| ApiError::internal())?),
            cost_sompi: request.cost_sompi,
            request_transaction_id: request.transaction_id.to_string(),
            response_transaction_id,
            accepting_block,
        },
    })
}

async fn relay_status(
    response: reqwest::Result<Response>,
    request: &LocalRequest,
    submission: bool,
) -> Result<Option<RelayStatus>, ApiError> {
    let Ok(response) = response else {
        return Ok(None);
    };
    let status = response.status();
    if status.is_success() {
        return response_status(response, request)
            .await
            .map(Some)
            .map_err(|_| invalid_reply());
    }
    if status.is_server_error()
        || status == StatusCode::TOO_MANY_REQUESTS
        || (!submission && status == StatusCode::NOT_FOUND)
    {
        return Ok(None);
    }
    if submission
        && matches!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY | StatusCode::CONFLICT | StatusCode::BAD_REQUEST
        )
    {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "keryx_submission_rejected",
            "The relay rejected the signed Keryx transaction.",
        ));
    }
    Err(invalid_reply())
}

fn relay_unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "keryx_unavailable",
        "The Keryx relay or synced node is unavailable.",
    )
}

/// A slow node is told apart from one that is down or not synced.
fn node_error(error: anyhow::Error) -> ApiError {
    if error.downcast_ref::<crate::node::RpcTimedOut>().is_some() {
        return ApiError::new(
            StatusCode::GATEWAY_TIMEOUT,
            "keryx_timeout",
            "The trusted Keryx node did not answer in time; it may be overloaded. Retry with the same Idempotency-Key or the same x402 payment or payment identifier so the request is not paid twice.",
        );
    }
    node_unavailable()
}

fn node_unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "keryx_unavailable",
        "The trusted Keryx node is unavailable or not synced.",
    )
}

fn invalid_reply() -> ApiError {
    ApiError::invalid_reply()
}

#[cfg(test)]
mod node_error_tests {
    use super::*;

    #[test]
    fn a_slow_node_is_not_reported_as_down() {
        let slow = node_error(anyhow::Error::new(crate::node::RpcTimedOut));
        assert_eq!((slow.status, slow.code), (StatusCode::GATEWAY_TIMEOUT, "keryx_timeout"));
        let down = node_error(anyhow::anyhow!("trusted Keryx RPC: connection refused"));
        assert_eq!((down.status, down.code), (StatusCode::SERVICE_UNAVAILABLE, "keryx_unavailable"));
    }
}
