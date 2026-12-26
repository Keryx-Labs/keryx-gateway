mod chat;
mod decide;
mod language;
mod native;
#[cfg(test)]
mod plugin_fixture;
mod prompt;
#[cfg(test)]
mod tests;
mod tools;
mod web;
mod x402;

pub(crate) use self::{prompt::Augment, web::Source as WebSource};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use keryx_consensus_core::config::params::Lineup;
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    env,
    future::Future,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, sync::Semaphore};
use zeroize::Zeroizing;

use self::{chat::ChatRequest, decide::DecideRequest, native::NativeBackend};
use crate::{Config, RequestInput, decision::DecisionResult};

const BODY_LIMIT: usize = 1 << 20;
const DEFAULT_ADDRESS: &str = "127.0.0.1:8788";

trait Backend: Send + Sync + 'static {
    /// The models served now.
    fn lineup(&self) -> impl Future<Output = Result<Lineup, ApiError>> + Send;
    fn models(&self) -> impl Future<Output = Result<Vec<ChatModel>, ApiError>> + Send;
    fn complete(
        &self,
        input: RequestInput,
        idempotency_key: &str,
    ) -> impl Future<Output = Result<Completion, ApiError>> + Send;
    /// Whether the request of this key is still kept.
    fn keeps(&self, idempotency_key: &str) -> Result<bool, ApiError>;
}

#[derive(Deserialize)]
struct ChatModel {
    tier: u8,
    model_id: String,
    name: String,
    kind: String,
    cost_sompi: u64,
    eligible_miners: u32,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    network: String,
    model_id: String,
    request_transaction_id: String,
    response_transaction_id: Option<String>,
    accepting_block: String,
    cost_sompi: u64,
}

#[derive(Serialize, Deserialize)]
struct Completion {
    text: String,
    /// The answer stopped at the token limit.
    #[serde(default)]
    truncated: bool,
    decision: Option<DecisionResult>,
    receipt: Receipt,
    sources: Option<Vec<WebSource>>,
}

struct Gateway<B> {
    backend: B,
    api_key: Zeroizing<String>,
    max_cost: u64,
    web: web::Mode,
    in_flight: Semaphore,
    /// Requests without a key read at the same time: it takes CPU time, and comes before any payment.
    reading: Arc<Semaphore>,
    /// Set when requests without the API key may be paid with x402.
    x402: Option<x402::X402>,
}

/// How a request is paid for.
enum Access {
    /// The operator's API key: the gateway's wallet pays.
    Key,
    /// No API key: the client pays each request with x402.
    Pay,
}

impl<B: Backend> Gateway<B> {
    fn router(
        backend: B,
        api_key: Zeroizing<String>,
        max_cost: u64,
        web: web::Mode,
        x402: Option<x402::X402>,
    ) -> Router {
        let state = Arc::new(Self {
            backend,
            api_key,
            max_cost,
            web,
            in_flight: Semaphore::new(4),
            reading: Arc::new(Semaphore::new(2)),
            x402,
        });
        Router::new()
            .route(
                "/healthz",
                get(|| async { Json(json!({ "status": "ok" })) }),
            )
            .route("/v1/models", get(list_models::<B>))
            .route("/v1/chat/completions", post(chat_completion::<B>))
            .route("/v1/decide", post(decide::<B>))
            .fallback(|| async {
                ApiError::new(
                    StatusCode::NOT_FOUND,
                    "route_not_found",
                    "Use /v1/models, /v1/chat/completions or /v1/decide.",
                )
            })
            .layer(DefaultBodyLimit::max(BODY_LIMIT))
            .with_state(state)
    }

    /// The API key, or with x402 enabled, no key at all. A wrong key is refused either way.
    fn access(&self, headers: &HeaderMap) -> Result<Access, ApiError> {
        if self.x402.is_some() && !headers.contains_key(header::AUTHORIZATION) {
            return Ok(Access::Pay);
        }
        self.authenticate(headers).map(|()| Access::Key)
    }

    /// Reads a request away from the threads that serve connections. The turn of a client without a
    /// key is kept until its request is read, even if the client goes away.
    async fn read<T: Send + 'static>(
        &self,
        access: &Access,
        work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
    ) -> Result<T, ApiError> {
        let turn = match access {
            Access::Key => None,
            Access::Pay => Some(self.reading.clone().acquire_owned().await.map_err(|_| ApiError::internal())?),
        };
        tokio::task::spawn_blocking(move || {
            let _turn = turn;
            work()
        })
        .await
        .map_err(|_| ApiError::internal())?
    }

    /// Verifies an x402 payment for `input`, whose network price is `price`, when the request is paid that way, and returns the
    /// idempotency key of the Keryx request: the payment's own for x402, else the header's.
    async fn admit(
        &self,
        access: &Access,
        headers: &HeaderMap,
        input: &RequestInput,
        price: Option<u64>,
        lineup: Lineup,
        path: &str,
    ) -> Result<(String, Option<x402::Verified>), ApiError> {
        match (access, &self.x402) {
            (Access::Pay, Some(x402)) => {
                if !prompt::surely_fits(input, lineup) {
                    return Err(ApiError::invalid(
                        "The conversation is too long to be paid per request. Shorten it or lower max_tokens.",
                    ));
                }
                let url = x402::resource_url(headers, path);
                let keeps = |key: &str| self.backend.keeps(key);
                let verified = x402.verify(headers, x402.price(input.tier(), price)?, &url, keeps).await?;
                Ok((verified.key.clone(), Some(verified)))
            }
            _ => Ok((request_key(headers)?, None)),
        }
    }

    /// Collects the payment of an answered x402 request and attaches its receipt.
    async fn collect(
        &self,
        verified: Option<x402::Verified>,
        request_tx: &str,
        response: &mut Response,
    ) -> Result<(), ApiError> {
        if let (Some(verified), Some(x402)) = (verified, &self.x402) {
            let settlement = x402.settle(verified, request_tx).await?;
            if let Some(value) = x402::header(&settlement) {
                response.headers_mut().insert(x402::RESPONSE_HEADER, value);
            }
        }
        Ok(())
    }

    fn authenticate(&self, headers: &HeaderMap) -> Result<(), ApiError> {
        let valid = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once(' '))
            .is_some_and(|(scheme, token)| {
                scheme.eq_ignore_ascii_case("bearer")
                    && bool::from(self.api_key.as_bytes().ct_eq(token.as_bytes()))
            });
        if valid {
            Ok(())
        } else {
            Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "invalid_api_key",
                "A valid gateway bearer token is required.",
            ))
        }
    }

    /// Prepares or resumes the request of `headers`' Idempotency-Key and waits for its answer.
    async fn run(&self, key: String, input: RequestInput) -> Result<(Completion, String), ApiError> {
        let _permit = self.in_flight.try_acquire().map_err(|_| {
            ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "gateway_busy",
                "The gateway is processing other requests.",
            )
        })?;
        let completion = self
            .backend
            .complete(input, &key)
            .await
            .map_err(|mut error| {
                if error.transaction_id.is_some() {
                    error.idempotency_key = Some(key.clone());
                }
                error
            })?;
        Ok((completion, key))
    }
}

/// Runs `work`, to its end even if the client goes away when `paid`: an x402 request that was sent
/// to Keryx is always collected.
async fn to_the_end(
    paid: bool,
    work: impl Future<Output = Result<Response, ApiError>> + Send + 'static,
) -> Result<Response, ApiError> {
    if !paid {
        return work.await;
    }
    tokio::spawn(work).await.map_err(|_| ApiError::internal())?
}

/// What a request that `pays` costs on the network, in millionths of a dollar.
fn network_price(pays: bool, input: &RequestInput, lineup: Lineup) -> Option<u64> {
    if !pays {
        return None;
    }
    crate::node::request_price(input, lineup, prompt::added_tokens(input))
}

/// The tier named by `model` when `lineup` serves it with a model that `accepts` keeps.
fn served_tier(model: &str, lineup: Lineup, accepts: impl Fn(&[u8; 32]) -> bool) -> Option<u8> {
    let [digit @ b'0'..=b'9'] = model.strip_prefix("keryx-t")?.as_bytes() else { return None };
    let tier = digit - b'0';
    accepts(&lineup.tiers().get(usize::from(tier))?.model_id).then_some(tier)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

async fn list_models<B: Backend>(
    State(gateway): State<Arc<Gateway<B>>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    gateway.access(&headers)?;
    let models = gateway.backend.models().await?;
    let data: Vec<_> = models
        .into_iter()
        .filter(|model| model.kind == "chat")
        .map(|model| {
            json!({
                "id": format!("keryx-t{}", model.tier),
                "object": "model",
                "created": 0,
                "owned_by": "keryx",
                "keryx": {
                    "tier": model.tier, "name": model.name, "model_id": model.model_id,
                    "cost_sompi": model.cost_sompi, "eligible_miners": model.eligible_miners,
                    "price_usd": gateway.x402.as_ref().and_then(|x402| x402.price_usd(model.tier)),
                    "x402": gateway.x402.as_ref().and_then(|x402| x402.terms(&model.model_id)),
                },
            })
        })
        .collect();
    Ok(Json(json!({ "object": "list", "data": data })))
}

async fn chat_completion<B: Backend>(
    State(gateway): State<Arc<Gateway<B>>>,
    headers: HeaderMap,
    request: Result<Json<ChatRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let access = gateway.access(&headers)?;
    let Json(request) = request.map_err(|rejection| {
        ApiError::new(
            rejection.status(),
            "invalid_request",
            "Expected a JSON chat request with text messages.",
        )
    })?;
    let lineup = gateway.backend.lineup().await?;
    let (chat::ChatInput { model, input, stream, tools }, price) = {
        let (max_cost, web) = (gateway.max_cost, gateway.web);
        let pays = matches!(access, Access::Pay);
        gateway
            .read(&access, move || {
                let read = request.into_input(max_cost, web, lineup)?;
                let price = network_price(pays, &read.input, lineup);
                Ok((read, price))
            })
            .await?
    };
    let (key, verified) = gateway
        .admit(&access, &headers, &input, price, lineup, "/v1/chat/completions")
        .await?;
    to_the_end(
        verified.is_some(),
        answer_chat(gateway, key, verified, model, input, stream, tools),
    )
    .await
}

async fn answer_chat<B: Backend>(
    gateway: Arc<Gateway<B>>,
    key: String,
    verified: Option<x402::Verified>,
    model: String,
    input: RequestInput,
    stream: bool,
    tools: Option<tools::ToolPlan>,
) -> Result<Response, ApiError> {
    let (completion, key) = gateway.run(key, input).await?;
    let created = unix_now();
    let id = format!("chatcmpl-{}", completion.receipt.request_transaction_id);
    let request_tx = &completion.receipt.request_transaction_id;
    let called = tools
        .as_ref()
        .and_then(|plan| Some((plan.legacy, plan.read(&completion.text)?)));
    let (mut message, finish) = match called {
        Some((false, (before, calls))) => {
            let calls: Vec<_> = calls
                .into_iter()
                .enumerate()
                .map(|(index, (name, arguments))| {
                    json!({
                        "id": tools::call_id(request_tx, index), "type": "function",
                        "function": { "name": name, "arguments": arguments },
                    })
                })
                .collect();
            (
                json!({ "role": "assistant", "content": before, "tool_calls": calls }),
                "tool_calls",
            )
        }
        Some((true, (before, mut calls))) => {
            let (name, arguments) = calls.swap_remove(0);
            (
                json!({ "role": "assistant", "content": before, "function_call": { "name": name, "arguments": arguments } }),
                "function_call",
            )
        }
        None => {
            let text = if tools.is_some() {
                tools::ToolPlan::drop_empty_calls(&completion.text)
            } else {
                completion.text.clone()
            };
            let finish = if completion.truncated { "length" } else { "stop" };
            (json!({ "role": "assistant", "content": text }), finish)
        }
    };
    let mut keryx = json!(completion.receipt);
    if let Some(sources) = &completion.sources {
        if let Some(text) = message["content"].as_str() {
            message["annotations"] = citations(text, sources).into();
        }
        keryx["web_sources"] = json!(sources);
    }
    let mut response: Response = if stream {
        // Keryx answers in one piece: the stream carries the whole answer in a single chunk.
        let chunk = |delta: serde_json::Value, finish: serde_json::Value| {
            json!({
                "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
                "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
                "keryx": keryx,
            })
        };
        if let Some(calls) = message["tool_calls"].as_array_mut() {
            for (index, call) in calls.iter_mut().enumerate() {
                call["index"] = index.into();
            }
        }
        let body = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            chunk(message, serde_json::Value::Null),
            chunk(json!({}), json!(finish)),
        );
        ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
    } else {
        Json(json!({
            "id": id,
            "object": "chat.completion",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "message": message,
                "finish_reason": finish,
            }],
            "keryx": keryx,
        }))
        .into_response()
    };
    gateway
        .collect(verified, &completion.receipt.request_transaction_id, &mut response)
        .await?;
    add_request_headers(
        response.headers_mut(),
        Some(&key),
        Some(&completion.receipt.request_transaction_id),
    );
    Ok(response)
}

async fn decide<B: Backend>(
    State(gateway): State<Arc<Gateway<B>>>,
    headers: HeaderMap,
    request: Result<Json<DecideRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let access = gateway.access(&headers)?;
    let Json(request) = request.map_err(|rejection| {
        ApiError::new(
            rejection.status(),
            "invalid_request",
            "Expected a JSON decision with a type, a state and options.",
        )
    })?;
    let lineup = gateway.backend.lineup().await?;
    let max_cost = gateway.max_cost;
    let pays = matches!(access, Access::Pay);
    let (decide::DecideInput { model, input }, price) = gateway
        .read(&access, move || {
            let read = request.into_input(max_cost, lineup)?;
            let price = network_price(pays, &read.input, lineup);
            Ok((read, price))
        })
        .await?;
    let (key, verified) = gateway.admit(&access, &headers, &input, price, lineup, "/v1/decide").await?;
    to_the_end(
        verified.is_some(),
        answer_decision(gateway, key, verified, model, input),
    )
    .await
}

async fn answer_decision<B: Backend>(
    gateway: Arc<Gateway<B>>,
    key: String,
    verified: Option<x402::Verified>,
    model: String,
    input: RequestInput,
) -> Result<Response, ApiError> {
    let options = input.decision.as_ref().map(|decision| {
        decision
            .options
            .iter()
            .map(|option| (option.key.clone(), option.description.clone()))
            .collect::<Vec<_>>()
    });
    let kind = input.decision.as_ref().map(|decision| decision.kind);
    let (completion, key) = gateway.run(key, input).await?;
    let request_tx = &completion.receipt.request_transaction_id;
    let (selected, options) = completion
        .decision
        .as_ref()
        .zip(options.as_deref())
        .and_then(|(result, options)| decide::outcome(options, result))
        .ok_or_else(|| ApiError::invalid_reply().for_transaction(request_tx))?;
    let mut response = Json(json!({
        "id": format!("decision-{request_tx}"),
        "object": "keryx.decision",
        "created": unix_now(),
        "model": model,
        "type": kind,
        "selected": selected,
        "options": options,
        "keryx": completion.receipt,
    }))
    .into_response();
    gateway
        .collect(verified, &completion.receipt.request_transaction_id, &mut response)
        .await?;
    add_request_headers(
        response.headers_mut(),
        Some(&key),
        Some(&completion.receipt.request_transaction_id),
    );
    Ok(response)
}

/// `url_citation` annotations for the `[n]` markers of an answer, in character offsets.
fn citations(text: &str, sources: &[WebSource]) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let mut chars = 0;
    let mut last = 0;
    for (at, marker) in text.match_indices('[') {
        let Some(len) = text[at + 1..].find(']') else {
            continue;
        };
        let Some(source) = Some(&text[at + 1..at + 1 + len])
            .filter(|number| number.bytes().all(|digit| digit.is_ascii_digit()))
            .and_then(|number| number.parse::<usize>().ok())
            .filter(|_| len <= 2)
            .and_then(|n| n.checked_sub(1))
            .and_then(|n| sources.get(n))
        else {
            continue;
        };
        chars += text[last..at].chars().count();
        last = at;
        let end = chars + marker.len() + len + 1;
        out.push(json!({
            "type": "url_citation",
            "url_citation": { "start_index": chars, "end_index": end, "url": source.url, "title": source.title },
        }));
    }
    out
}

fn request_key(headers: &HeaderMap) -> Result<String, ApiError> {
    if let Some(value) = headers.get("idempotency-key") {
        return value
            .to_str()
            .ok()
            .filter(|key| {
                !key.is_empty()
                    && key.len() <= 128
                    && key.bytes().all(|byte| byte.is_ascii_graphic())
            })
            .map(str::to_owned)
            .ok_or_else(|| {
                ApiError::invalid("Idempotency-Key must be 1 to 128 visible ASCII characters.")
            });
    }
    let mut random = [0u8; 32];
    OsRng.fill_bytes(&mut random);
    Ok(hex::encode(random))
}

fn add_request_headers(headers: &mut HeaderMap, key: Option<&str>, transaction_id: Option<&str>) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    for (name, value) in [
        ("idempotency-key", key),
        ("x-keryx-request-transaction-id", transaction_id),
    ] {
        if let Some(value) = value.and_then(|value| HeaderValue::from_str(value).ok()) {
            headers.insert(name, value);
        }
    }
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: &'static str,
    param: Option<String>,
    transaction_id: Option<String>,
    idempotency_key: Option<String>,
    /// x402: what a request costs (PAYMENT-REQUIRED), or why a payment failed (PAYMENT-RESPONSE).
    payment_required: Option<String>,
    payment_response: Option<String>,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: &'static str) -> Self {
        Self {
            status,
            code,
            message,
            param: None,
            transaction_id: None,
            idempotency_key: None,
            payment_required: None,
            payment_response: None,
        }
    }

    fn invalid(message: &'static str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }

    fn unsupported(param: String) -> Self {
        let mut error = Self::new(
            StatusCode::BAD_REQUEST,
            "unsupported_parameter",
            "This gateway serves text chat completions.",
        );
        error.param = Some(param);
        error
    }

    fn content_policy() -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "content_policy_violation",
            crate::content_guard::BLOCKED_MESSAGE,
        )
    }

    fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The gateway could not process the request.",
        )
    }

    fn decision_model_not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "model_not_found",
            "Select an active decision model, such as keryx-t1.",
        )
    }

    fn invalid_reply() -> Self {
        Self::new(
            StatusCode::BAD_GATEWAY,
            "invalid_keryx_reply",
            "Keryx returned an unexpected response.",
        )
    }

    fn model_not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "model_not_found",
            "Select an active chat model from /v1/models.",
        )
    }

    fn for_transaction(mut self, transaction_id: &str) -> Self {
        self.transaction_id = Some(transaction_id.to_owned());
        self
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let kind = match self.status {
            StatusCode::UNAUTHORIZED => "authentication_error",
            StatusCode::TOO_MANY_REQUESTS => "rate_limit_error",
            status if status.is_server_error() => "server_error",
            _ => "invalid_request_error",
        };
        let mut body = json!({
            "error": { "message": self.message, "type": kind, "param": self.param, "code": self.code },
        });
        if self.transaction_id.is_some() || self.idempotency_key.is_some() {
            body["keryx"] = json!({
                "request_transaction_id": self.transaction_id,
                "idempotency_key": self.idempotency_key,
            });
        }
        let mut response = (self.status, Json(body)).into_response();
        if self.transaction_id.is_some() {
            response
                .headers_mut()
                .insert("x-should-retry", HeaderValue::from_static("false"));
        }
        add_request_headers(
            response.headers_mut(),
            self.idempotency_key.as_deref(),
            self.transaction_id.as_deref(),
        );
        for (name, value) in [
            (x402::REQUIRED_HEADER, &self.payment_required),
            (x402::RESPONSE_HEADER, &self.payment_response),
        ] {
            if let Some(value) = value.as_deref().and_then(x402::header) {
                response.headers_mut().insert(name, value);
            }
        }
        response
    }
}

pub async fn run_gateway() -> anyhow::Result<()> {
    match env::args().nth(1).as_deref() {
        Some("-h" | "--help") => {
            println!(
                "keryx-gateway serves text chat on /v1/chat/completions and typed decisions on /v1/decide.\nSet KERYX_GATEWAY_API_KEY, KERYX_GATEWAY_MAX_COST_SOMPI and KERYX_AGENT_DATA_DIR. KERYX_GATEWAY_DAILY_LIMIT_SOMPI caps the daily spending. It reaches Keryx through the public explorer API (KERYX_EXPLORER_URL overrides it); set KERYX_AGENT_RPC_URL to use a trusted node instead, and KERYX_API_URL to submit through a Keryx relay. KERYX_GATEWAY_WEB=off|auto|on attaches web search results (off by default; a request with web_search_options always searches) through KERYX_GATEWAY_WEB_ENDPOINT. KERYX_GATEWAY_X402_CONFIG names a JSON file that lets clients without the API key pay each request in USDC with x402, and PAYAI_API_KEY_ID with PAYAI_API_KEY_SECRET the PayAI account that pays the settlement fees. See the README for configuration."
            );
            return Ok(());
        }
        Some("--version") => {
            println!("Keryx Gateway {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some(_) => anyhow::bail!("usage: keryx-gateway [--help|--version]"),
        None => {}
    }
    let api_key =
        Zeroizing::new(env::var("KERYX_GATEWAY_API_KEY").context("set KERYX_GATEWAY_API_KEY")?);
    ensure!(
        !api_key.is_empty() && api_key.bytes().all(|byte| byte.is_ascii_graphic()),
        "KERYX_GATEWAY_API_KEY must contain visible ASCII characters"
    );
    let max_cost = env::var("KERYX_GATEWAY_MAX_COST_SOMPI")
        .context("set KERYX_GATEWAY_MAX_COST_SOMPI")?
        .parse::<u64>()
        .context("invalid KERYX_GATEWAY_MAX_COST_SOMPI")?;
    ensure!(
        max_cost > 0,
        "KERYX_GATEWAY_MAX_COST_SOMPI must be positive"
    );
    let wait = env::var("KERYX_GATEWAY_WAIT_SECONDS")
        .unwrap_or_else(|_| "120".to_owned())
        .parse::<u64>()
        .context("invalid KERYX_GATEWAY_WAIT_SECONDS")?;
    ensure!(
        (3..=600).contains(&wait),
        "KERYX_GATEWAY_WAIT_SECONDS must be between 3 and 600"
    );
    let addr: SocketAddr = env::var("KERYX_GATEWAY_ADDR")
        .unwrap_or_else(|_| DEFAULT_ADDRESS.to_owned())
        .parse()
        .context("invalid KERYX_GATEWAY_ADDR")?;
    ensure!(
        env::var_os("KERYX_AGENT_DATA_DIR").is_some_and(|path| !path.is_empty()),
        "set KERYX_AGENT_DATA_DIR to the initialized gateway wallet directory"
    );
    let listener = TcpListener::bind(addr)
        .await
        .context("bind the gateway HTTP listener")?;
    let relay = match env::var_os("KERYX_API_URL") {
        Some(_) => Some(crate::relay_base()?),
        None => None,
    };
    let config = Config::load()?;
    let explorer = match relay.is_none() && env::var_os("KERYX_AGENT_RPC_URL").is_none() {
        true => Some(crate::explorer_base(config.network)?),
        false => None,
    };
    let web_mode = match env::var("KERYX_GATEWAY_WEB") {
        Ok(value) => {
            web::Mode::parse(&value).context("KERYX_GATEWAY_WEB must be off, auto or on")?
        }
        Err(_) => web::Mode::Off,
    };
    let web_endpoint =
        env::var("KERYX_GATEWAY_WEB_ENDPOINT").unwrap_or_else(|_| web::DEFAULT_ENDPOINT.to_owned());
    ensure!(
        web_endpoint.starts_with("https://") || web_endpoint.starts_with("http://"),
        "KERYX_GATEWAY_WEB_ENDPOINT must be an http(s) URL"
    );
    let daily_limit = env::var("KERYX_GATEWAY_DAILY_LIMIT_SOMPI")
        .ok()
        .map(|value| value.parse::<u64>())
        .transpose()
        .context("invalid KERYX_GATEWAY_DAILY_LIMIT_SOMPI")?;
    let x402 = match env::var("KERYX_GATEWAY_X402_CONFIG") {
        Ok(path) => {
            let data_dir = std::path::PathBuf::from(
                env::var_os("KERYX_AGENT_DATA_DIR").expect("checked above"),
            );
            ensure!(
                daily_limit.is_some(),
                "set KERYX_GATEWAY_DAILY_LIMIT_SOMPI to accept x402 payments: it caps what unpaid requests can cost"
            );
            Some(x402::X402::load(&path, data_dir, Duration::from_secs(wait), x402::account::Account::from_env()?).await?)
        }
        Err(_) => None,
    };
    let backend = NativeBackend::connect(
        config,
        relay,
        explorer,
        Duration::from_secs(wait),
        daily_limit,
        web_endpoint,
    )
    .await?;
    eprintln!(
        "Keryx Gateway listening on http://{}",
        listener.local_addr()?
    );
    axum::serve(
        listener,
        Gateway::router(backend, api_key, max_cost, web_mode, x402),
    )
    .await?;
    Ok(())
}
