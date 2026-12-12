use crate::{Config, LocalRequest, RequestInput, store::Wallet};
use anyhow::{Context, Result, anyhow, bail, ensure};
use keryx_consensus_core::{
    collateral::{
        AI_REQUEST_MAX_TOKENS_CAP, private_cohort_rank, private_cohort_seed, private_target_cohort,
    },
    config::params::{
        INFERENCE_REWARD_MINIMUMS_FLAT, INFERENCE_REWARD_MINIMUMS_H18, Lineup, Params,
        is_decision_model, safe_prompt_len,
    },
    constants::{SOMPI_PER_KASPA, TX_VERSION},
    sign::{Signed, sign_with_multiple_v2},
    subnets::SUBNETWORK_ID_AI_REQUEST,
    tx::{
        MutableTransaction, ScriptPublicKey, Transaction, TransactionInput, TransactionOutpoint,
        TransactionOutput, UtxoEntry,
    },
};
use keryx_inference::{
    INFERENCE_VAULT_SCRIPT, MAX_PRIVATE_RECIPIENTS, MIN_AI_REQUEST_PRIORITY_FEE,
    max_private_prompt_len, seal_request,
};
use keryx_rpc_core::{
    GetBlocksResponse, GetServiceProvidersResponse, RpcHash, RpcResult, RpcServiceProvider,
    RpcTransaction, RpcTransactionOutpoint, RpcUtxoEntry, RpcUtxosByAddressesEntry,
};
use keryx_txscript::pay_to_address_script;
use keryx_wrpc_client::prelude::{
    ConnectOptions, ConnectStrategy, KaspaRpcClient, NetworkId, RpcApi,
};
use reqwest::Client;
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    collections::{BTreeSet, HashSet},
    future::Future,
    str::FromStr,
    time::Duration,
};
use tokio::time::timeout;
use zeroize::Zeroizing;

pub(crate) type Outpoints = HashSet<(RpcHash, u32)>;

const RPC_TIMEOUT: Duration = Duration::from_secs(8);
const REORG_BUFFER_DAA: u64 = 10;
const SEAL_WINDOW_DAA: u64 = 18_000;
const MAX_INPUTS: usize = 32;
/// Smallest change a request leaves: smaller outputs pass the network's storage mass limit.
const MIN_CHANGE: u64 = SOMPI_PER_KASPA / 5;
const EXPLORER_UTXO_LIMIT: usize = 400;

enum Link {
    Rpc(KaspaRpcClient),
    Explorer { client: Client, base: String },
}

pub(crate) struct Node {
    link: Link,
    network: NetworkId,
    wallet: Wallet,
}

/// A sealed answer as the explorer API lists it.
pub(crate) struct SealedAnswer {
    pub(crate) escrow_pubkey: [u8; 32],
    pub(crate) body: Vec<u8>,
    pub(crate) block_hash: String,
}

#[derive(Deserialize)]
struct ExplorerInfo {
    network: String,
    last_daa_score: u64,
}

#[derive(Deserialize)]
struct ExplorerProvider {
    tier: u32,
    model_id: String,
    identity: String,
    escrow_pubkey: String,
}

#[derive(Deserialize)]
struct ExplorerProviders {
    virtual_daa_score: u64,
    window_daa: u64,
    cohort: Vec<ExplorerProvider>,
    window: Vec<ExplorerProvider>,
}

#[derive(Deserialize)]
struct ExplorerUtxo {
    address: String,
    transaction_id: String,
    index: u32,
    amount_sompi: u64,
    script_version: u16,
    script_public_key: String,
    block_daa_score: u64,
    is_coinbase: bool,
}

#[derive(Deserialize)]
struct ExplorerSealed {
    responder_pubkey: String,
    body: String,
    block_hash: String,
}

#[derive(Deserialize)]
struct ExplorerInference {
    #[serde(default)]
    sealed_responses: Vec<ExplorerSealed>,
}

impl Node {
    pub(crate) async fn connect(config: &Config, wallet: Wallet) -> Result<Self> {
        let rpc = KaspaRpcClient::new(
            config.encoding,
            Some(&config.rpc_url),
            None,
            Some(config.network),
            None,
        )?;
        timeout(
            RPC_TIMEOUT,
            rpc.connect(Some(ConnectOptions {
                strategy: ConnectStrategy::Fallback,
                ..Default::default()
            })),
        )
        .await
        .context("could not connect to the trusted Keryx RPC before the timeout")??;
        Ok(Self {
            link: Link::Rpc(rpc),
            network: config.network,
            wallet,
        })
    }

    /// A node view served by the public explorer API at `base`.
    pub(crate) fn explorer(network: NetworkId, wallet: Wallet, base: String) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            link: Link::Explorer { client, base },
            network,
            wallet,
        })
    }

    pub(crate) fn is_explorer(&self) -> bool {
        matches!(self.link, Link::Explorer { .. })
    }

    fn rpc(&self) -> Result<&KaspaRpcClient> {
        match &self.link {
            Link::Rpc(rpc) => Ok(rpc),
            Link::Explorer { .. } => bail!("this call needs a Keryx node"),
        }
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let Link::Explorer { client, base } = &self.link else {
            bail!("this call needs the explorer API");
        };
        let response = client.get(format!("{base}{path}")).send().await?;
        ensure!(
            response.status().is_success(),
            "explorer API answered HTTP {}",
            response.status()
        );
        Ok(serde_json::from_slice(&crate::relay_body(response).await?)?)
    }

    /// Virtual DAA score, after checking the network, the sync state and the UTXO index.
    async fn status(&self, need_utxo_index: bool) -> Result<u64> {
        match &self.link {
            Link::Rpc(rpc) => {
                let info = call(rpc.get_server_info()).await?;
                ensure!(
                    info.network_id == self.network && info.is_synced,
                    "the trusted node must be synchronized on this network"
                );
                ensure!(
                    !need_utxo_index || info.has_utxo_index,
                    "the trusted node needs --utxoindex"
                );
                Ok(info.virtual_daa_score)
            }
            Link::Explorer { .. } => {
                let info: ExplorerInfo = self.get("/api/v1/info").await?;
                let name = self.network.to_string();
                ensure!(
                    info.network == name || info.network == format!("keryx-{name}"),
                    "the explorer API serves another Keryx network"
                );
                Ok(info.last_daa_score)
            }
        }
    }

    /// Eligible providers now (`None`) or over the last `window` DAA.
    async fn providers(&self, window: Option<u64>) -> Result<GetServiceProvidersResponse> {
        if let Link::Rpc(rpc) = &self.link {
            return call(rpc.get_service_providers(window)).await;
        }
        let all: ExplorerProviders = self.get("/api/v1/ai/providers").await?;
        let list = match window {
            None => all.cohort,
            Some(window) => {
                ensure!(
                    all.window_daa == window,
                    "the explorer API uses another provider window"
                );
                all.window
            }
        };
        let providers = list
            .into_iter()
            .map(|provider| {
                Ok(RpcServiceProvider {
                    tier: provider.tier,
                    model_id: RpcHash::from_str(&provider.model_id)?,
                    identity: RpcHash::from_str(&provider.identity)?,
                    escrow_pubkey: RpcHash::from_str(&provider.escrow_pubkey)?,
                })
            })
            .collect::<Result<_>>()?;
        Ok(GetServiceProvidersResponse {
            virtual_daa_score: all.virtual_daa_score,
            providers,
        })
    }

    async fn utxos(&self) -> Result<Vec<RpcUtxosByAddressesEntry>> {
        self.utxos_at(self.wallet.funding_address()).await
    }

    async fn utxos_at(&self, at: &keryx_addresses::Address) -> Result<Vec<RpcUtxosByAddressesEntry>> {
        if let Link::Rpc(rpc) = &self.link {
            return call(rpc.get_utxos_by_addresses(vec![at.clone()])).await;
        }
        let address = at.to_string();
        let list: Vec<ExplorerUtxo> = self
            .get(&format!(
                "/api/v1/addresses/{address}/utxos?limit={EXPLORER_UTXO_LIMIT}"
            ))
            .await?;
        list.into_iter()
            .filter(|utxo| utxo.address == address)
            .map(|utxo| {
                Ok(RpcUtxosByAddressesEntry {
                    address: Some(at.clone()),
                    outpoint: RpcTransactionOutpoint {
                        transaction_id: RpcHash::from_str(&utxo.transaction_id)?,
                        index: utxo.index,
                    },
                    utxo_entry: RpcUtxoEntry::new(
                        utxo.amount_sompi,
                        ScriptPublicKey::new(
                            utxo.script_version,
                            hex::decode(&utxo.script_public_key)?.into(),
                        ),
                        utxo.block_daa_score,
                        utxo.is_coinbase,
                    ),
                })
            })
            .collect()
    }

    /// Sealed answers the explorer API has indexed for `request`.
    pub(crate) async fn sealed_answers(&self, request: &RpcHash) -> Result<Vec<SealedAnswer>> {
        let found: ExplorerInference = self.get(&format!("/api/v1/inference/{request}")).await?;
        found
            .sealed_responses
            .into_iter()
            .map(|sealed| {
                let mut escrow_pubkey = [0; 32];
                hex::decode_to_slice(&sealed.responder_pubkey, &mut escrow_pubkey)?;
                Ok(SealedAnswer {
                    escrow_pubkey,
                    body: hex::decode(&sealed.body)?,
                    block_hash: sealed.block_hash,
                })
            })
            .collect()
    }

    pub(crate) async fn prepare(
        &self,
        input: &RequestInput,
        expected_model: Option<[u8; 32]>,
        reserved: &Outpoints,
        wait_for_change: bool,
    ) -> Result<LocalRequest> {
        let daa = self.status(true).await?;
        let params = Params::from(self.network);
        ensure!(
            params.verifiable_inference_activation.is_active(daa),
            "the trusted node must be synchronized past H15"
        );
        let providers = self.providers(None).await?;
        let (lineup, model, reward) =
            request_model(&params, providers.virtual_daa_score, input.tier)?;
        ensure!(
            expected_model.is_none_or(|expected| expected == model),
            "the selected model is no longer active at this tier"
        );
        let prompt = request_prompt(input, lineup, &model)?;
        let fee = MIN_AI_REQUEST_PRIORITY_FEE;
        ensure!(
            reward + fee <= input.max_cost,
            "the request would cost {} sompi, above the specified budget",
            reward + fee
        );
        let current = escrow_keys(&providers, input.tier, &model);
        ensure!(
            !current.is_empty(),
            "no eligible miner currently serves this model"
        );
        let required = reward + fee + MIN_CHANGE;
        let selected = if wait_for_change {
            self.select_inputs_when_mature(daa, reserved, required).await
        } else {
            self.select_inputs(daa, reserved, required).await
        };
        let selected = match selected {
            Ok(selected) => selected,
            Err(error) if !wait_for_change && error.downcast_ref::<ChangeMaturing>().is_some() => {
                return Err(error);
            }
            Err(error) => match self.select_completed(daa, reserved, reward + fee).await? {
                Some(selected) => selected,
                None => return Err(error),
            },
        };
        let recent = self.providers(Some(SEAL_WINDOW_DAA)).await?;
        ensure!(
            Lineup::at(params.h18_activation, recent.virtual_daa_score) == lineup,
            "the model lineup changed during preparation"
        );
        let seed = private_cohort_seed(&TransactionOutpoint::from(selected[0].outpoint.clone()));
        let cohort = current
            .into_iter()
            .map(RpcHash::from_bytes)
            .collect::<Vec<_>>();
        let mut recipients = private_target_cohort(&seed, &cohort)
            .into_iter()
            .map(|hash| hash.as_bytes())
            .collect::<Vec<_>>();
        // The network only admits a request sealed to the whole cohort, and nothing can be sealed
        // to a key that is not a curve point: stop here, before anything is signed or counted.
        ensure!(
            recipients.iter().all(usable_key),
            "a miner of this model announces a key no request can be sealed to"
        );
        let mut extra = escrow_keys(&recent, input.tier, &model)
            .into_iter()
            .filter(|key| !recipients.contains(key) && usable_key(key))
            .collect::<Vec<_>>();
        extra.sort_by_cached_key(|key| (private_cohort_rank(&seed, key), *key));
        extra.truncate(MAX_PRIVATE_RECIPIENTS.saturating_sub(recipients.len()));
        recipients.extend(extra);
        let prompt = if is_decision_model(&model) {
            prompt
        } else {
            fit_payload(prompt, recipients.len())?
        };
        let (payload, secret) =
            seal_request(model, input.max_tokens, reward, fee, &prompt, &recipients)?;
        let tx = sign_request(&self.wallet, selected, reward, fee, payload.serialize())?;
        Ok(LocalRequest {
            network: self.network.to_string(),
            transaction_id: tx.id(),
            transaction: (&tx).into(),
            secret: Zeroizing::new(secret.to_hex()),
            cost_sompi: reward + fee,
            prepare_key: None,
            prepare_fingerprint: None,
            web_sources: None,
        })
    }

    /// Virtual DAA score and, per tier of the active lineup, the model, reward floor and eligible miners.
    pub(crate) async fn catalog(&self) -> Result<(u64, Vec<(u8, [u8; 32], u64, u32)>)> {
        self.status(false).await?;
        let providers = self.providers(None).await?;
        let params = Params::from(self.network);
        let daa = providers.virtual_daa_score;
        let count = Lineup::at(params.h18_activation, daa).tiers().len();
        let mut tiers = Vec::with_capacity(count);
        for tier in 0..count as u8 {
            let (_, model, reward) = request_model(&params, daa, tier)?;
            let miners = escrow_keys(&providers, tier, &model).len() as u32;
            tiers.push((tier, model, reward, miners));
        }
        Ok((daa, tiers))
    }

    /// Current sink of the node.
    pub(crate) async fn sink(&self) -> Result<RpcHash> {
        Ok(call(self.rpc()?.get_sink()).await?.sink)
    }

    /// Broadcasts a signed transaction and says what is known of its fate.
    pub(crate) async fn submit(&self, transaction: &RpcTransaction) -> Broadcast {
        let Link::Explorer { client, base } = &self.link else {
            let Ok(rpc) = self.rpc() else { return Broadcast::Unknown };
            return match timeout(RPC_TIMEOUT, rpc.submit_transaction(transaction.clone(), false)).await {
                Ok(Ok(_)) => Broadcast::Sent,
                Ok(Err(error)) => Broadcast::from_refusal(&error.to_string()),
                Err(_) => Broadcast::Unknown,
            };
        };
        let body = serde_json::json!({
            "version": transaction.version,
            "inputs": transaction.inputs.iter().map(|input| serde_json::json!({
                "transaction_id": input.previous_outpoint.transaction_id.to_string(),
                "index": input.previous_outpoint.index,
                "signature_script": hex::encode(&input.signature_script),
                "sequence": input.sequence.to_string(),
                "sig_op_count": input.sig_op_count,
            })).collect::<Vec<_>>(),
            "outputs": transaction.outputs.iter().map(|output| serde_json::json!({
                "amount": output.value,
                "script_version": output.script_public_key.version(),
                "script_public_key": hex::encode(output.script_public_key.script()),
            })).collect::<Vec<_>>(),
            "lock_time": transaction.lock_time,
            "subnetwork_id": transaction.subnetwork_id.to_string(),
            "gas": transaction.gas,
            "payload": hex::encode(&transaction.payload),
        });
        let Ok(response) = client
            .post(format!("{base}/api/v1/broadcast"))
            .json(&body)
            .send()
            .await
        else {
            return Broadcast::Unknown;
        };
        if response.status().is_success() {
            return Broadcast::Sent;
        }
        // The API relays the node's own words; anything else leaves the outcome open.
        match crate::relay_body(response).await {
            Ok(bytes) => Broadcast::from_refusal(&String::from_utf8_lossy(&bytes)),
            Err(_) => Broadcast::Unknown,
        }
    }

    /// Blocks with their transactions from `low` onward, in DAG order.
    pub(crate) async fn blocks_from(&self, low: RpcHash) -> Result<GetBlocksResponse> {
        call(self.rpc()?.get_blocks(Some(low), true, true)).await
    }

    /// `select_inputs`, waiting up to `CHANGE_WAIT` for fresh change to become spendable.
    async fn select_inputs_when_mature(
        &self,
        mut virtual_daa_score: u64,
        reserved: &Outpoints,
        required: u64,
    ) -> Result<Vec<RpcUtxosByAddressesEntry>> {
        let deadline = std::time::Instant::now() + CHANGE_WAIT;
        loop {
            match self.select_inputs(virtual_daa_score, reserved, required).await {
                Err(error)
                    if error.downcast_ref::<ChangeMaturing>().is_some()
                        && std::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    virtual_daa_score = self.status(true).await?;
                }
                other => return other,
            }
        }
    }

    async fn select_inputs(
        &self,
        virtual_daa_score: u64,
        reserved: &Outpoints,
        required: u64,
    ) -> Result<Vec<RpcUtxosByAddressesEntry>> {
        let mut available = self.utxos().await?;
        let params = Params::from(self.network);
        let script = match &self.wallet.deposit {
            Some(deposit) => deposit.spk.clone(),
            None => pay_to_address_script(&self.wallet.address),
        };
        // A deposit is spent one output at a time.
        let max_inputs = if self.wallet.deposit.is_some() { 1 } else { MAX_INPUTS };
        available.retain(|entry| {
            entry.utxo_entry.script_public_key == script
                && !reserved.contains(&(entry.outpoint.transaction_id, entry.outpoint.index))
        });
        let mature = |entry: &RpcUtxosByAddressesEntry| {
            let utxo = &entry.utxo_entry;
            let maturity = if utxo.is_coinbase {
                params.coinbase_maturity()
            } else {
                REORG_BUFFER_DAA
            };
            utxo.block_daa_score.saturating_add(maturity) <= virtual_daa_score
        };
        let maturing: Vec<_> = available.iter().filter(|entry| !mature(entry)).cloned().collect();
        available.retain(|entry| mature(entry));
        available.sort_by_key(|entry| std::cmp::Reverse(entry.utxo_entry.amount));
        let mut total = 0u64;
        let mut selected = Vec::new();
        for entry in available.iter().take(max_inputs).cloned() {
            total = total
                .checked_add(entry.utxo_entry.amount)
                .context("wallet balance overflow")?;
            selected.push(entry);
            if total >= required {
                return Ok(selected);
            }
        }
        // Fresh change that would cover the request only waits for a few blocks.
        let mut soon: Vec<_> = available.into_iter().chain(maturing).collect();
        soon.sort_by_key(|entry| std::cmp::Reverse(entry.utxo_entry.amount));
        let soon_total: u64 = soon
            .iter()
            .take(max_inputs)
            .map(|entry| entry.utxo_entry.amount)
            .sum();
        if soon_total >= required {
            return Err(anyhow::Error::new(ChangeMaturing));
        }
        bail!("wallet needs {required} spendable sompi, including change")
    }

    /// For a deposit output that covers `cost` but not the change: that output and a float
    /// output, when the deposit accepts a float and the float key is set.
    async fn select_completed(
        &self,
        virtual_daa_score: u64,
        reserved: &Outpoints,
        cost: u64,
    ) -> Result<Option<Vec<RpcUtxosByAddressesEntry>>> {
        let Some(deposit) = &self.wallet.deposit else { return Ok(None) };
        let Some(float_spk) = &deposit.float_spk else { return Ok(None) };
        let Some(float_key) = crate::deposit::float_key()? else { return Ok(None) };
        ensure!(
            crate::deposit::pubkey_spk(&keryx_inference::escrow_pubkey_of(&float_key)?) == *float_spk,
            "the float key does not match this deposit"
        );
        let usable = |entry: &RpcUtxosByAddressesEntry| {
            entry.utxo_entry.block_daa_score.saturating_add(REORG_BUFFER_DAA) <= virtual_daa_score
                && !entry.utxo_entry.is_coinbase
                && !reserved.contains(&(entry.outpoint.transaction_id, entry.outpoint.index))
        };
        let Some(last) = self
            .utxos()
            .await?
            .into_iter()
            .filter(|entry| {
                usable(entry)
                    && entry.utxo_entry.script_public_key == deposit.spk
                    && (cost..cost + MIN_CHANGE).contains(&entry.utxo_entry.amount)
                    && entry.utxo_entry.amount <= deposit.cap
            })
            .min_by_key(|entry| entry.utxo_entry.amount)
        else {
            return Ok(None);
        };
        let float_address = keryx_txscript::extract_script_pub_key_address(float_spk, self.network.into())
            .map_err(|e| anyhow!("{e}"))?;
        let floats: Vec<_> = self
            .utxos_at(&float_address)
            .await?
            .into_iter()
            .filter(|entry| {
                usable(entry)
                    && entry.utxo_entry.script_public_key == *float_spk
                    && entry.utxo_entry.amount >= MIN_CHANGE
            })
            .collect();
        ensure!(
            !floats.is_empty(),
            "the service float has no spendable output to complete this request"
        );
        // Accounts share the float: a random output makes two of them picking the same one rare.
        let float = floats[(rand::random::<u64>() % floats.len() as u64) as usize].clone();
        Ok(Some(vec![last, float]))
    }
}

/// What is known after trying to broadcast a transaction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Broadcast {
    /// The network has it.
    Sent,
    /// The network refused it: it will never be accepted as signed.
    Rejected,
    /// Requests are paused; this one was not sent.
    Paused,
    /// No answer, or one that does not settle it: the transaction may or may not be on its way.
    Unknown,
}

impl Broadcast {
    /// Reads a refusal message from the node, directly or through the explorer API.
    pub(crate) fn from_refusal(message: &str) -> Self {
        if message.contains("is already in the mempool") || message.contains("was already accepted") {
            Self::Sent
        } else if message.contains("Nothing has been sent") {
            Self::Paused
        } else if message.contains("Rejected transaction") {
            Self::Rejected
        } else {
            Self::Unknown
        }
    }
}

/// Whether a provider's announced key is a point a request can be sealed to.
fn usable_key(key: &[u8; 32]) -> bool {
    secp256k1::XOnlyPublicKey::from_slice(key).is_ok()
}

pub(crate) fn request_model(
    params: &Params,
    daa: u64,
    tier: u8,
) -> Result<(Lineup, [u8; 32], u64)> {
    let lineup = Lineup::at(params.h18_activation, daa);
    let tiers = lineup.tiers();
    let model = tiers
        .get(usize::from(tier))
        .with_context(|| format!("choose a model tier from 0 to {}", tiers.len() - 1))?
        .model_id;
    let rewards = match lineup {
        Lineup::H14 => INFERENCE_REWARD_MINIMUMS_FLAT,
        Lineup::H18 => INFERENCE_REWARD_MINIMUMS_H18,
    };
    let reward = rewards
        .iter()
        .find(|(id, _)| *id == model)
        .context("model reward is unavailable")?
        .1;
    Ok((lineup, model, reward))
}

fn request_prompt(
    input: &RequestInput,
    lineup: Lineup,
    model: &[u8; 32],
) -> Result<Zeroizing<Vec<u8>>> {
    let max_prompt =
        safe_prompt_len(input.tier, input.max_tokens, lineup).unwrap_or_default() as usize;
    if is_decision_model(model) {
        ensure!(
            input.max_tokens == 0 && input.prompt.is_empty(),
            "decision models require a typed decision with no chat prompt or token budget"
        );
        return input
            .decision
            .as_ref()
            .context("provide a typed decision for this model")?
            .encode(max_prompt);
    }
    ensure!(
        input.decision.is_none(),
        "chat models require a text prompt"
    );
    ensure!(
        (1..=AI_REQUEST_MAX_TOKENS_CAP).contains(&input.max_tokens),
        "max_tokens must be between 1 and {AI_REQUEST_MAX_TOKENS_CAP}"
    );
    ensure!(
        !input.prompt.trim().is_empty()
            && crate::chat_prompt_fits(&input.prompt, input.tier, input.max_tokens, 0),
        "the prompt must be non-empty and fit the model's context"
    );
    Ok(Zeroizing::new(input.prompt.as_bytes().to_vec()))
}

const COMPRESSED_PROMPT_MAGIC: [u8; 4] = [0x00, b'K', b'Z', 0x01];

/// The prompt as sealed for `recipients`: raw DEFLATE behind the magic when it does not fit as is.
fn fit_payload(prompt: Zeroizing<Vec<u8>>, recipients: usize) -> Result<Zeroizing<Vec<u8>>> {
    use std::io::Write;
    let room = max_private_prompt_len(recipients);
    if prompt.len() <= room {
        return Ok(prompt);
    }
    let mut packed = Vec::with_capacity(prompt.len());
    packed.extend_from_slice(&COMPRESSED_PROMPT_MAGIC);
    let mut encoder = flate2::write::DeflateEncoder::new(packed, flate2::Compression::best());
    encoder.write_all(&prompt)?;
    let packed = Zeroizing::new(encoder.finish()?);
    ensure!(
        packed.len() <= room,
        "the prompt does not fit the request, even compressed"
    );
    Ok(packed)
}

fn sign_request(
    wallet: &Wallet,
    utxos: Vec<RpcUtxosByAddressesEntry>,
    reward: u64,
    fee: u64,
    payload: Vec<u8>,
) -> Result<Transaction> {
    let inputs = utxos
        .iter()
        .map(|entry| TransactionInput::new(entry.outpoint.clone().into(), vec![], 0, 1))
        .collect();
    let total = utxos
        .iter()
        .map(|entry| entry.utxo_entry.amount)
        .sum::<u64>();
    // A deposit output completed by the float: the float gets its own amount back, the fee is
    // exactly `fee`, and whatever the deposit output holds beyond the reward also goes to the vault.
    let completed = wallet.deposit.as_ref().filter(|_| utxos.len() == 2);
    let change = match completed {
        Some(deposit) => {
            let float_spk = deposit.float_spk.clone().context("this deposit takes no float")?;
            ensure!(
                utxos[1].utxo_entry.script_public_key == float_spk
                    && utxos[0].utxo_entry.amount >= reward + fee
                    && utxos[0].utxo_entry.amount <= deposit.cap,
                "the float cannot complete this request"
            );
            TransactionOutput::new(utxos[1].utxo_entry.amount, float_spk)
        }
        None => TransactionOutput::new(
            total - reward - fee,
            match &wallet.deposit {
                Some(deposit) => deposit.spk.clone(),
                None => pay_to_address_script(&wallet.address),
            },
        ),
    };
    let to_vault = match completed {
        Some(_) => utxos[0].utxo_entry.amount - fee,
        None => reward,
    };
    let outputs = vec![
        change,
        TransactionOutput::new(
            to_vault,
            ScriptPublicKey::new(0, INFERENCE_VAULT_SCRIPT.to_vec().into()),
        ),
    ];
    if let Some(deposit) = &wallet.deposit {
        ensure!(
            reward + fee <= deposit.cap,
            "the request costs more than the deposit allows per request"
        );
    }
    let entries = utxos
        .into_iter()
        .map(|entry| UtxoEntry::from(entry.utxo_entry))
        .collect();
    let tx = Transaction::new_non_finalized(
        TX_VERSION,
        inputs,
        outputs,
        0,
        SUBNETWORK_ID_AI_REQUEST,
        0,
        payload,
    );
    if let Some(deposit) = completed {
        let float_key = crate::deposit::float_key()?.context("the float key is not set")?;
        return deposit.sign_completed(tx, entries, &wallet.key, &float_key);
    }
    if let Some(deposit) = &wallet.deposit {
        return deposit.sign(tx, entries, &wallet.key, false);
    }
    let keys = Zeroizing::new([*wallet.key]);
    let Signed::Fully(mut signed) =
        sign_with_multiple_v2(MutableTransaction::with_entries(tx, entries), &*keys)
    else {
        bail!("could not sign every input with the local wallet");
    };
    signed.tx.finalize();
    Ok(signed.tx)
}

fn escrow_keys(
    providers: &GetServiceProvidersResponse,
    tier: u8,
    model_id: &[u8; 32],
) -> BTreeSet<[u8; 32]> {
    providers
        .providers
        .iter()
        .filter(|provider| {
            provider.tier == u32::from(tier) && &provider.model_id.as_bytes() == model_id
        })
        .map(|provider| provider.escrow_pubkey.as_bytes())
        .collect()
}

/// Longest wait for fresh change to become spendable before a request is refused.
const CHANGE_WAIT: Duration = Duration::from_secs(60);

/// The wallet holds enough, but part of it is change that needs a few more blocks.
#[derive(Debug)]
pub(crate) struct ChangeMaturing;

impl std::fmt::Display for ChangeMaturing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the wallet's change is not spendable yet; retry in a few seconds")
    }
}

impl std::error::Error for ChangeMaturing {}

/// The trusted node did not answer within `RPC_TIMEOUT`.
#[derive(Debug)]
pub(crate) struct RpcTimedOut;

impl std::fmt::Display for RpcTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the trusted Keryx RPC timed out")
    }
}

impl std::error::Error for RpcTimedOut {}

async fn call<T>(future: impl Future<Output = RpcResult<T>>) -> Result<T> {
    timeout(RPC_TIMEOUT, future)
        .await
        .map_err(|_| anyhow::Error::new(RpcTimedOut))?
        .map_err(|error| anyhow!("trusted Keryx RPC: {error}"))
}

#[cfg(test)]
mod broadcast_tests {
    use super::Broadcast;

    #[test]
    fn refusals_are_read_from_the_node_s_own_words() {
        let read = Broadcast::from_refusal;
        // Already known to the network: the request is on its way.
        assert_eq!(read("Rejected transaction ab: transaction ab is already in the mempool"), Broadcast::Sent);
        assert_eq!(
            read("Node rejected transaction: Rejected transaction ab: transaction ab was already accepted by the consensus"),
            Broadcast::Sent
        );
        // Refused as signed. An input spent by another transaction is a refusal, not a duplicate.
        assert_eq!(
            read("Rejected transaction ab: output (cd, 0) already spent by transaction ef in the mempool"),
            Broadcast::Rejected
        );
        assert_eq!(
            read("Rejected transaction ab: the private AiRequest is not sealed to 1 of the 3 escrow keys of its tier cohort"),
            Broadcast::Rejected
        );
        // Paused by the API.
        assert_eq!(
            read("Inference requests are paused around the network upgrade. Nothing has been sent."),
            Broadcast::Paused
        );
        // Anything else settles nothing.
        for unsettled in ["", "Chain height unavailable", "<html>502 Bad Gateway</html>", "timeout"] {
            assert_eq!(read(unsettled), Broadcast::Unknown);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RelayStatus, decrypt};
    use keryx_addresses::Version;
    use keryx_consensus_core::{
        sign::verify, subnets::SUBNETWORK_ID_AI_RESPONSE, tx::PopulatedTransaction,
    };
    use keryx_inference::{
        AiRequestPayload, AiResponder, AiResponsePayload, escrow_pubkey_of, open_request,
        seal_request_with_rng, seal_response,
    };
    use keryx_addresses::Address;
    use keryx_rpc_core::{RpcTransactionOutpoint, RpcUtxoEntry};
    use keryx_verifiable_inference::decision::{DecisionAnswer, DecisionRequest, QuestionType};
    use keryx_wrpc_client::prelude::NetworkType;
    use rand::{SeedableRng, rngs::StdRng};
    use serde_json::json;

    fn replay_inference(
        model: [u8; 32],
        max_tokens: u32,
        reward: u64,
        prompt: &[u8],
        answer_body: &[u8],
        export_var: &str,
    ) -> serde_json::Value {
        let network = NetworkId::new(NetworkType::Mainnet);
        let funding_key = [6; 32];
        let miner_key = [7; 32];
        let address = Address::new(
            network.into(),
            Version::PubKey,
            &escrow_pubkey_of(&funding_key).unwrap(),
        );
        let escrow = escrow_pubkey_of(&miner_key).unwrap();
        let fee = MIN_AI_REQUEST_PRIORITY_FEE;
        let (payload, secret) = seal_request_with_rng(
            model,
            max_tokens,
            reward,
            fee,
            prompt,
            &[escrow],
            &mut StdRng::seed_from_u64(8),
        )
        .unwrap();
        let funding = RpcUtxoEntry::new(
            reward + fee + MIN_CHANGE,
            pay_to_address_script(&address),
            1,
            false,
        );
        let entry = RpcUtxosByAddressesEntry {
            address: Some(address.clone()),
            outpoint: RpcTransactionOutpoint {
                transaction_id: RpcHash::from_bytes([1; 32]),
                index: 7,
            },
            utxo_entry: funding.clone(),
        };
        let wallet = Wallet {
            key: Zeroizing::new(funding_key),
            address: address.clone(),
            deposit: None,
        };
        let tx = sign_request(&wallet, vec![entry], reward, fee, payload.serialize()).unwrap();
        verify(&PopulatedTransaction {
            tx: &tx,
            entries: vec![funding.into()],
        })
        .unwrap();
        let request = LocalRequest {
            network: network.to_string(),
            transaction_id: tx.id(),
            transaction: (&tx).into(),
            secret: Zeroizing::new(secret.to_hex()),
            cost_sompi: reward + fee,
            prepare_key: None,
            prepare_fingerprint: None,
            web_sources: None,
        };
        let opened = open_request(
            &AiRequestPayload::deserialize(&request.transaction.payload).unwrap(),
            &miner_key,
        )
        .unwrap();
        assert_eq!(opened.prompt, prompt);
        let block = RpcHash::from_bytes([2; 32]);
        let answer_id = RpcHash::from_bytes([3; 32]);
        let encrypted = seal_response(&opened.response_key, &tx.id().as_bytes(), answer_body);
        let response = AiResponsePayload::new_v2(
            tx.id().as_bytes(),
            0,
            [0; 34],
            max_tokens.min(4),
            AiResponder {
                escrow_pubkey: escrow,
                signature: [0; 64],
            },
        )
        .with_private_body(encrypted.clone());
        let status: RelayStatus = serde_json::from_value(json!({
            "network": network, "transaction_id": tx.id(), "state": "answered",
            "answers": [{
                "transaction_id": answer_id, "accepting_block": block, "escrow_key": hex::encode(escrow),
                "encrypted_body": hex::encode(&encrypted),
            }],
        })).unwrap();
        if let Some(path) = std::env::var_os(export_var) {
            let vector = json!({
                "submit": request.public(), "id": request.transaction_id, "answer_id": answer_id,
                "escrow": hex::encode(escrow), "encrypted": hex::encode(&encrypted),
                "chain": {
                    "removedChainBlockHashes": [],
                    "addedChainBlockHashes": [block],
                    "chainBlockAcceptedTransactions": [{
                        "acceptedTransactions": [
                            {"verboseData":{"transactionId": tx.id()}, "subnetworkId": SUBNETWORK_ID_AI_REQUEST},
                            {"verboseData":{"transactionId": answer_id}, "subnetworkId": SUBNETWORK_ID_AI_RESPONSE, "payload": hex::encode(response.serialize())},
                        ],
                    }],
                }
            });
            std::fs::write(path, serde_json::to_vec_pretty(&vector).unwrap()).unwrap();
        }
        serde_json::to_value(decrypt(&request, &status, |_| true).unwrap().unwrap()).unwrap()
    }

    #[test]
    fn signs_a_native_request_and_decrypts_a_relayed_answer() {
        let answer = replay_inference(
            Lineup::H14.tiers()[0].model_id,
            100,
            50_000_000,
            b"Keryx replay fixture",
            b"Replayed Keryx answer",
            "KERYX_TEST_VECTOR",
        );
        assert_eq!(answer["text"], "Replayed Keryx answer");
    }

    #[test]
    fn selects_the_h18_lineup_at_each_network_gate() {
        for (network, gate) in [
            (NetworkId::new(NetworkType::Mainnet), 171_205_000),
            (NetworkId::with_suffix(NetworkType::Testnet, 10), 3_000),
        ] {
            let params = Params::from(network);
            let (lineup, model, _) = request_model(&params, gate - 1, 0).unwrap();
            assert_eq!(lineup, Lineup::H14);
            assert!(!is_decision_model(&model));
            assert!(request_model(&params, gate - 1, 7).is_err());

            let (lineup, model, reward) = request_model(&params, gate, 7).unwrap();
            assert_eq!(lineup, Lineup::H18);
            assert_eq!(model, Lineup::H18.tiers()[7].model_id);
            assert_eq!(reward, 400_000_000);
            assert!(request_model(&params, gate, 8).is_err());
        }
    }

    #[test]
    fn signs_an_h18_decision_and_decrypts_its_structured_answer() {
        let input: RequestInput = serde_json::from_value(json!({
            "tier": 0, "prompt": "", "max_tokens": 0, "max_cost_sompi": 80_000_000,
            "decision": {"type": "choice", "state": "Unit test", "instructions": "Pick one",
                "options": [{"key": "first"}, {"key": "second"}]}
        }))
        .unwrap();
        let model = Lineup::H18.tiers()[0].model_id;
        let prompt = request_prompt(&input, Lineup::H18, &model).unwrap();
        let decision = DecisionRequest::decode(&prompt).unwrap();
        assert_eq!(decision.kind, QuestionType::Choice);
        assert_eq!(decision.options[1].key, "second");
        assert!(request_prompt(&input, Lineup::H14, &Lineup::H14.tiers()[0].model_id).is_err());
        let body = DecisionAnswer {
            positions: vec![12, 19],
            scores: vec![0.25, 0.75],
        }
        .encode();
        let answer = replay_inference(
            model,
            0,
            50_000_000,
            &prompt,
            &body,
            "KERYX_H18_TEST_VECTOR",
        );
        assert_eq!(
            answer["decision"],
            json!({
                "positions": [12, 19], "scores": [0.25, 0.75], "selected_index": 1,
            })
        );
        assert!(answer.get("text").is_none());
    }

    #[test]
    fn compresses_prompts_past_the_payload_room() {
        use std::io::Read;
        let room = max_private_prompt_len(MAX_PRIVATE_RECIPIENTS);
        let short = Zeroizing::new(b"short".to_vec());
        assert_eq!(
            *fit_payload(short, MAX_PRIVATE_RECIPIENTS).unwrap(),
            b"short"
        );
        let long = "Entrée 41 — le code est ORCHIDÉE-7319. "
            .repeat(3_000)
            .into_bytes();
        assert!(long.len() > room);
        let packed = fit_payload(Zeroizing::new(long.clone()), MAX_PRIVATE_RECIPIENTS).unwrap();
        assert!(packed.len() <= room);
        let body = packed.strip_prefix(&COMPRESSED_PROMPT_MAGIC[..]).unwrap();
        let mut inflated = Vec::new();
        flate2::read::DeflateDecoder::new(body)
            .read_to_end(&mut inflated)
            .unwrap();
        assert_eq!(inflated, long);
        let mut noise = vec![0; room + 1];
        rand::RngCore::fill_bytes(
            &mut <rand::rngs::StdRng as rand::SeedableRng>::seed_from_u64(7),
            &mut noise,
        );
        assert!(fit_payload(Zeroizing::new(noise), MAX_PRIVATE_RECIPIENTS).is_err());
    }
}
