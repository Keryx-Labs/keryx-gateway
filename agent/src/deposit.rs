//! Deposit held by a user and spendable by a service for inference requests only.
//!
//! The deposit address is the P2SH of this script:
//!
//! ```text
//! IF   <user key> CHECKSIG
//! ELSE <service key> CHECKSIGVERIFY
//!      one input, two outputs
//!      output 1 pays the inference vault
//!      output 0 pays this same address
//!      input amount - output 0 amount <= cap
//! ENDIF
//! ```
//!
//! With a float key, the service branch also accepts the last request of a deposit output too
//! small to leave change: the float adds a second input and takes back at most what it added.
//!
//! ```text
//! ELSE <service key> CHECKSIGVERIFY
//!      this input is input 0, two outputs, output 1 pays the inference vault
//!      IF output 0 pays this same address
//!         one input
//!         input 0 - output 0 - output 1 <= max fee
//!         input 0 amount - output 0 amount <= cap
//!      ELSE
//!         two inputs, input 1 and output 0 belong to the float key
//!         output 0 amount <= input 1 amount
//!         input 0 + input 1 - output 0 - output 1 <= max fee
//!         input 0 amount <= cap
//!      ENDIF
//! ENDIF
//! ```
//!
//! The user withdraws at any time with their own key. The service key can only pay an inference
//! request, with at most `cap` sompi leaving the deposit per request.

use anyhow::{Result, anyhow, bail, ensure};
use keryx_addresses::{Address, Prefix};
use keryx_consensus_core::{
    mass::SigopCount,
    hashing::sighash_type::SIG_HASH_ALL,
    sign::sign_input,
    tx::{PopulatedTransaction, ScriptPublicKey, Transaction, UtxoEntry},
};
use keryx_inference::INFERENCE_VAULT_SCRIPT;
use keryx_txscript::{
    extract_script_pub_key_address,
    opcodes::codes::{
        OpCheckSig, OpCheckSigVerify, OpElse, OpEndIf, OpEqual, OpEqualVerify, OpFalse, OpIf,
        OpAdd, OpLessThanOrEqual, OpNumEqualVerify, OpSub, OpTrue, OpTxInputAmount, OpTxInputCount,
        OpTxInputIndex, OpTxInputSpk, OpTxOutputAmount, OpTxOutputCount, OpTxOutputSpk,
        OpVerify,
    },
    pay_to_script_hash_script,
    script_builder::ScriptBuilder,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// What the user agreed to when opening the deposit.
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub(crate) struct Terms {
    /// The user's x-only public key, in hex.
    pub(crate) user_pubkey: String,
    /// The most one request may take out of the deposit, in sompi.
    pub(crate) cap_sompi: u64,
    /// The service's float key, x-only in hex: it completes the last request of a deposit output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) float_pubkey: Option<String>,
    /// Which script the deposit address commits to. Absent on deposits opened before versions:
    /// 1 without a float key, 2 with one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) script_version: Option<u8>,
    /// The deposit address computed when the deposit was opened, checked on every load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) address: Option<String>,
}

/// Script version of every new deposit.
pub(crate) const SCRIPT_VERSION: u8 = 2;

impl Terms {
    /// The script version these terms commit to.
    pub(crate) fn version(&self) -> u8 {
        self.script_version
            .unwrap_or(if self.float_pubkey.is_some() { 2 } else { 1 })
    }
}

/// The float's private key, from the file named by `KERYX_AGENT_FLOAT_KEY_FILE` (64 hex characters).
pub(crate) fn float_key() -> Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
    let Some(path) = std::env::var_os("KERYX_AGENT_FLOAT_KEY_FILE").filter(|path| !path.is_empty()) else {
        return Ok(None);
    };
    let text = zeroize::Zeroizing::new(
        std::fs::read_to_string(&path).map_err(|e| anyhow!("read the float key: {e}"))?,
    );
    let mut key = zeroize::Zeroizing::new([0u8; 32]);
    hex::decode_to_slice(text.trim(), &mut *key)
        .map_err(|_| anyhow!("the float key file must hold 64 hex characters"))?;
    keryx_inference::escrow_pubkey_of(&key).map_err(|_| anyhow!("the float key is not a valid key"))?;
    Ok(Some(key))
}

/// Digest the user's wallet signs to open an account, or to get a new API key for it.
pub(crate) fn auth_digest(network: &str, user_pubkey: &str, cap: u64, daily: u64, timestamp: u64) -> [u8; 32] {
    Sha256::digest(format!("KeryxDepositAuthV1|{network}|{user_pubkey}|{cap}|{daily}|{timestamp}")).into()
}

/// Checks the user's schnorr signature over `auth_digest`.
pub(crate) fn verify_auth(
    network: &str,
    user_pubkey: &str,
    cap: u64,
    daily: u64,
    timestamp: u64,
    signature: &str,
) -> Result<()> {
    let mut key = [0u8; 32];
    hex::decode_to_slice(user_pubkey, &mut key).map_err(|_| anyhow!("invalid user public key"))?;
    let mut sig = [0u8; 64];
    hex::decode_to_slice(signature, &mut sig).map_err(|_| anyhow!("invalid signature"))?;
    let key = secp256k1::XOnlyPublicKey::from_slice(&key).map_err(|_| anyhow!("invalid user public key"))?;
    let sig = secp256k1::schnorr::Signature::from_slice(&sig).map_err(|_| anyhow!("invalid signature"))?;
    let digest = secp256k1::Message::from_digest(auth_digest(network, user_pubkey, cap, daily, timestamp));
    secp256k1::SECP256K1
        .verify_schnorr(&sig, &digest, &key)
        .map_err(|_| anyhow!("the signature does not match the user key"))
}

#[derive(Clone)]
pub(crate) struct Deposit {
    pub(crate) script: Vec<u8>,
    pub(crate) spk: ScriptPublicKey,
    pub(crate) address: Address,
    pub(crate) cap: u64,
    /// The float's pay-to-pubkey script, when the deposit accepts a completed last request.
    pub(crate) float_spk: Option<ScriptPublicKey>,
}

/// Most fee a request paid from a deposit with a float may leave to the network.
pub(crate) const MAX_FEE: u64 = keryx_inference::MIN_AI_REQUEST_PRIORITY_FEE;

pub(crate) fn vault_spk() -> ScriptPublicKey {
    ScriptPublicKey::new(0, INFERENCE_VAULT_SCRIPT.to_vec().into())
}

/// Pay-to-pubkey script of an x-only key.
pub(crate) fn pubkey_spk(key: &[u8; 32]) -> ScriptPublicKey {
    let script: Vec<u8> = [0x20].into_iter().chain(key.iter().copied()).chain([0xac]).collect();
    ScriptPublicKey::new(0, script.into())
}

/// A script public key as the introspection opcodes push it: big-endian version, then the script.
fn spk_bytes(spk: &ScriptPublicKey) -> Vec<u8> {
    spk.version
        .to_be_bytes()
        .into_iter()
        .chain(spk.script().iter().copied())
        .collect()
}

impl Deposit {
    pub(crate) fn new(
        user: &[u8; 32],
        service: &[u8; 32],
        float: Option<&[u8; 32]>,
        cap: u64,
        prefix: Prefix,
    ) -> Result<Self> {
        ensure!(
            cap > 0 && i64::try_from(cap).is_ok(),
            "the deposit cap must be a positive amount"
        );
        ensure!(user != service, "the user and service keys must differ");
        ensure!(
            float.is_none_or(|float| float != user && float != service),
            "the float key must differ from the user and service keys"
        );
        let float_spk = float.map(pubkey_spk);
        let mut builder = ScriptBuilder::new();
        builder
            .add_op(OpIf)?
            .add_data(user)?
            .add_op(OpCheckSig)?
            .add_op(OpElse)?
            .add_data(service)?
            .add_op(OpCheckSigVerify)?;
        match &float_spk {
            None => {
                builder
                    .add_op(OpTxInputCount)?
                    .add_i64(1)?
                    .add_op(OpNumEqualVerify)?
                    .add_op(OpTxOutputCount)?
                    .add_i64(2)?
                    .add_op(OpNumEqualVerify)?
                    .add_i64(1)?
                    .add_op(OpTxOutputSpk)?
                    .add_data(&spk_bytes(&vault_spk()))?
                    .add_op(OpEqualVerify)?
                    .add_ops(&[OpTxInputIndex, OpTxInputSpk])?
                    .add_i64(0)?
                    .add_ops(&[OpTxOutputSpk, OpEqualVerify])?
                    .add_ops(&[OpTxInputIndex, OpTxInputAmount])?
                    .add_i64(0)?
                    .add_ops(&[OpTxOutputAmount, OpSub])?
                    .add_i64(cap as i64)?
                    .add_op(OpLessThanOrEqual)?;
            }
            Some(float_spk) => {
                let float_spk = spk_bytes(float_spk);
                builder
                    .add_op(OpTxInputIndex)?
                    .add_i64(0)?
                    .add_op(OpNumEqualVerify)?
                    .add_op(OpTxOutputCount)?
                    .add_i64(2)?
                    .add_op(OpNumEqualVerify)?
                    .add_i64(1)?
                    .add_op(OpTxOutputSpk)?
                    .add_data(&spk_bytes(&vault_spk()))?
                    .add_op(OpEqualVerify)?
                    .add_i64(0)?
                    .add_op(OpTxOutputSpk)?
                    .add_i64(0)?
                    .add_ops(&[OpTxInputSpk, OpEqual])?
                    .add_op(OpIf)?
                    .add_op(OpTxInputCount)?
                    .add_i64(1)?
                    .add_op(OpNumEqualVerify)?
                    .add_i64(0)?
                    .add_op(OpTxInputAmount)?
                    .add_i64(0)?
                    .add_ops(&[OpTxOutputAmount, OpSub])?
                    .add_i64(1)?
                    .add_ops(&[OpTxOutputAmount, OpSub])?
                    .add_i64(MAX_FEE as i64)?
                    .add_ops(&[OpLessThanOrEqual, OpVerify])?
                    .add_i64(0)?
                    .add_op(OpTxInputAmount)?
                    .add_i64(0)?
                    .add_ops(&[OpTxOutputAmount, OpSub])?
                    .add_i64(cap as i64)?
                    .add_op(OpLessThanOrEqual)?
                    .add_op(OpElse)?
                    .add_op(OpTxInputCount)?
                    .add_i64(2)?
                    .add_op(OpNumEqualVerify)?
                    .add_i64(1)?
                    .add_op(OpTxInputSpk)?
                    .add_data(&float_spk)?
                    .add_op(OpEqualVerify)?
                    .add_i64(0)?
                    .add_op(OpTxOutputSpk)?
                    .add_data(&float_spk)?
                    .add_op(OpEqualVerify)?
                    .add_i64(0)?
                    .add_op(OpTxOutputAmount)?
                    .add_i64(1)?
                    .add_op(OpTxInputAmount)?
                    .add_ops(&[OpLessThanOrEqual, OpVerify])?
                    .add_i64(0)?
                    .add_op(OpTxInputAmount)?
                    .add_i64(1)?
                    .add_ops(&[OpTxInputAmount, OpAdd])?
                    .add_i64(0)?
                    .add_ops(&[OpTxOutputAmount, OpSub])?
                    .add_i64(1)?
                    .add_ops(&[OpTxOutputAmount, OpSub])?
                    .add_i64(MAX_FEE as i64)?
                    .add_ops(&[OpLessThanOrEqual, OpVerify])?
                    .add_i64(0)?
                    .add_op(OpTxInputAmount)?
                    .add_i64(cap as i64)?
                    .add_op(OpLessThanOrEqual)?
                    .add_op(OpEndIf)?;
            }
        }
        let script = builder.add_op(OpEndIf)?.drain();
        let spk = pay_to_script_hash_script(&script);
        let address = extract_script_pub_key_address(&spk, prefix).map_err(|e| anyhow!("{e}"))?;
        Ok(Self {
            script,
            spk,
            address,
            cap,
            float_spk,
        })
    }

    pub(crate) fn from_terms(terms: &Terms, service: &[u8; 32], prefix: Prefix) -> Result<Self> {
        let mut user = [0u8; 32];
        hex::decode_to_slice(&terms.user_pubkey, &mut user)
            .map_err(|_| anyhow!("the user public key must be 64 hex characters"))?;
        let float = match &terms.float_pubkey {
            Some(text) => {
                let mut float = [0u8; 32];
                hex::decode_to_slice(text, &mut float)
                    .map_err(|_| anyhow!("the float public key must be 64 hex characters"))?;
                Some(float)
            }
            None => None,
        };
        match terms.version() {
            1 => ensure!(float.is_none(), "a version 1 deposit has no float key"),
            2 => ensure!(float.is_some(), "a version 2 deposit needs a float key"),
            other => bail!("unknown deposit script version {other}"),
        }
        let deposit = Self::new(&user, service, float.as_ref(), terms.cap_sompi, prefix)?;
        if let Some(address) = &terms.address {
            ensure!(
                *address == deposit.address.to_string(),
                "the deposit script no longer matches the saved deposit address"
            );
        }
        Ok(deposit)
    }

    /// Signs every input of `tx` on the service branch, or on the user branch.
    pub(crate) fn sign(
        &self,
        mut tx: Transaction,
        entries: Vec<UtxoEntry>,
        key: &[u8; 32],
        user_branch: bool,
    ) -> Result<Transaction> {
        let signatures: Vec<Vec<u8>> = {
            let populated = PopulatedTransaction::new(&tx, entries);
            (0..tx.inputs.len())
                .map(|index| sign_input(&populated, index, key, SIG_HASH_ALL))
                .collect()
        };
        for (input, signature) in tx.inputs.iter_mut().zip(signatures) {
            let mut tail = ScriptBuilder::new();
            tail.add_op(if user_branch { OpTrue } else { OpFalse })?
                .add_data(&self.script)?;
            input.signature_script = signature.into_iter().chain(tail.drain()).collect();
            input.compute_commit = SigopCount(1).into();
        }
        tx.finalize();
        Ok(tx)
    }

    /// Signs a completed last request: input 0 spends the deposit on the service branch, input 1
    /// the float's own output.
    pub(crate) fn sign_completed(
        &self,
        mut tx: Transaction,
        entries: Vec<UtxoEntry>,
        service_key: &[u8; 32],
        float_key: &[u8; 32],
    ) -> Result<Transaction> {
        ensure!(
            self.float_spk.is_some() && tx.inputs.len() == 2,
            "this deposit cannot be completed by a float"
        );
        let (deposit_sig, float_sig) = {
            let populated = PopulatedTransaction::new(&tx, entries);
            (
                sign_input(&populated, 0, service_key, SIG_HASH_ALL),
                sign_input(&populated, 1, float_key, SIG_HASH_ALL),
            )
        };
        let mut tail = ScriptBuilder::new();
        tail.add_op(OpFalse)?.add_data(&self.script)?;
        tx.inputs[0].signature_script = deposit_sig.into_iter().chain(tail.drain()).collect();
        tx.inputs[0].compute_commit = SigopCount(1).into();
        tx.inputs[1].signature_script = float_sig;
        tx.inputs[1].compute_commit = SigopCount(1).into();
        tx.finalize();
        Ok(tx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keryx_consensus_core::{
        hashing::sighash::SigHashReusedValuesUnsync,
        subnets::SUBNETWORK_ID_AI_REQUEST,
        tx::{TransactionId, TransactionInput, TransactionOutpoint, TransactionOutput},
    };
    use keryx_inference::escrow_pubkey_of;
    use keryx_txscript::{EngineCtx, EngineFlags, TxScriptEngine, caches::Cache};

    const KRX: u64 = 100_000_000;
    const CAP: u64 = 5 * KRX;
    const DEPOSIT: u64 = 20 * KRX;
    const REWARD: u64 = 150_000_000;
    const FEE: u64 = MAX_FEE;

    fn key(seed: u8) -> [u8; 32] {
        (seed..=255)
            .map(|byte| [byte; 32])
            .find(|key| escrow_pubkey_of(key).is_ok())
            .unwrap()
    }

    struct Case {
        deposit: Deposit,
        user: [u8; 32],
        service: [u8; 32],
        float: [u8; 32],
        elsewhere: ScriptPublicKey,
    }

    fn case_with(float: bool) -> Case {
        let (user, service, float_key) = (key(1), key(2), key(3));
        let float_pubkey = escrow_pubkey_of(&float_key).unwrap();
        let deposit = Deposit::new(
            &escrow_pubkey_of(&user).unwrap(),
            &escrow_pubkey_of(&service).unwrap(),
            float.then_some(&float_pubkey),
            CAP,
            Prefix::Mainnet,
        )
        .unwrap();
        Case {
            deposit,
            user,
            service,
            float: float_key,
            elsewhere: pay_to_script_hash_script(b"another script"),
        }
    }

    fn case() -> Case {
        case_with(false)
    }

    /// Both scripts: without a float, and with one.
    fn cases() -> [Case; 2] {
        [case_with(false), case_with(true)]
    }

    fn tx(inputs: usize, outputs: Vec<(u64, &ScriptPublicKey)>) -> Transaction {
        let inputs = (0..inputs)
            .map(|index| {
                let outpoint = TransactionOutpoint {
                    transaction_id: TransactionId::from_bytes([index as u8 + 1; 32]),
                    index: 0,
                };
                TransactionInput::new(outpoint, vec![], 0, 1)
            })
            .collect();
        let outputs = outputs
            .into_iter()
            .map(|(value, spk)| TransactionOutput::new(value, spk.clone()))
            .collect();
        Transaction::new(1, inputs, outputs, 0, SUBNETWORK_ID_AI_REQUEST, 0, b"sealed".to_vec())
    }

    /// Signs with `key` on one branch, then runs the node's script engine on every input.
    fn accepted(case: &Case, tx: Transaction, key: Option<&[u8; 32]>, user_branch: bool) -> bool {
        let entries: Vec<UtxoEntry> = (0..tx.inputs.len())
            .map(|_| UtxoEntry::new(DEPOSIT, case.deposit.spk.clone(), 0, false, None))
            .collect();
        let tx = match key {
            Some(key) => case
                .deposit
                .sign(tx, entries.clone(), key, user_branch)
                .unwrap(),
            None => {
                let mut tx = tx;
                for input in &mut tx.inputs {
                    let mut script = ScriptBuilder::new();
                    script
                        .add_op(OpFalse)
                        .unwrap()
                        .add_data(&case.deposit.script)
                        .unwrap();
                    input.signature_script = script.drain();
                }
                tx
            }
        };
        runs(&tx, &entries)
    }

    /// Runs the node's script engine on every input, with the rules before and from H19.
    fn runs(tx: &Transaction, entries: &[UtxoEntry]) -> bool {
        let [before, after] = [false, true].map(|h19| runs_under(tx, entries, h19));
        assert_eq!(before, after, "the two rule sets disagree");
        after
    }

    fn runs_under(tx: &Transaction, entries: &[UtxoEntry], h19: bool) -> bool {
        let flags = EngineFlags { covenants_enabled: h19, zk_precompiles_enabled: h19, ..EngineFlags::default() };
        let cache = Cache::new(1_000);
        let reused = SigHashReusedValuesUnsync::new();
        let populated = PopulatedTransaction::new(tx, entries.to_vec());
        (0..tx.inputs.len()).all(|index| {
            TxScriptEngine::from_transaction_input(
                &populated,
                &tx.inputs[index],
                index,
                &entries[index],
                EngineCtx::new(&cache).with_reused(&reused),
                flags,
            )
            .execute()
            .is_ok()
        })
    }

    #[test]
    fn the_user_withdraws_freely_and_nobody_else_does() {
        for c in cases() {
            let withdraw = || tx(1, vec![(DEPOSIT - FEE, &c.elsewhere)]);
            assert!(accepted(&c, withdraw(), Some(&c.user), true));
            assert!(!accepted(&c, withdraw(), Some(&c.service), true));
            assert!(!accepted(&c, withdraw(), Some(&key(9)), true));
        }
    }

    #[test]
    fn the_service_pays_an_inference_request_up_to_the_cap() {
        for c in cases() {
            let vault = vault_spk();
            let change = DEPOSIT - REWARD - FEE;
            let good = || tx(1, vec![(change, &c.deposit.spk), (REWARD, &vault)]);
            assert!(accepted(&c, good(), Some(&c.service), false));
            let at_cap = tx(1, vec![(DEPOSIT - CAP, &c.deposit.spk), (CAP - FEE, &vault)]);
            assert!(accepted(&c, at_cap, Some(&c.service), false));
            assert!(!accepted(&c, good(), Some(&c.user), false));
            assert!(!accepted(&c, good(), Some(&key(9)), false));
            assert!(!accepted(&c, good(), None, false));
        }
    }

    #[test]
    fn the_service_cannot_move_funds_anywhere_else() {
        for c in cases() {
            let vault = vault_spk();
            let change = DEPOSIT - REWARD - FEE;
            let refused = |tx| !accepted(&c, tx, Some(&c.service), false);
            // Change to another address.
            assert!(refused(tx(1, vec![(change, &c.elsewhere), (REWARD, &vault)])));
            // Second output is not the vault.
            assert!(refused(tx(1, vec![(change, &c.deposit.spk), (REWARD, &c.elsewhere)])));
            // One sompi over the cap.
            assert!(refused(tx(
                1,
                vec![(DEPOSIT - CAP - 1, &c.deposit.spk), (CAP - FEE + 1, &vault)]
            )));
            // The deposit drained into fees.
            assert!(refused(tx(1, vec![(KRX, &c.deposit.spk), (REWARD, &vault)])));
            // A third output.
            assert!(refused(tx(
                1,
                vec![(change - KRX, &c.deposit.spk), (REWARD, &vault), (KRX, &c.elsewhere)]
            )));
            // Two deposits merged, one kept as change.
            assert!(refused(tx(
                2,
                vec![(DEPOSIT - REWARD - FEE, &c.deposit.spk), (REWARD, &vault)]
            )));
            // Outputs in the wrong order.
            assert!(refused(tx(1, vec![(REWARD, &vault), (change, &c.deposit.spk)])));
        }
    }

    /// A last request of exactly `cost` completed by a float output worth `float_in`.
    fn completed(
        c: &Case,
        deposit_in: u64,
        float_in: u64,
        outputs: Vec<(u64, &ScriptPublicKey)>,
        float_key: &[u8; 32],
    ) -> bool {
        let float_spk = c.deposit.float_spk.clone().unwrap();
        let tx = tx(2, outputs);
        let entries = vec![
            UtxoEntry::new(deposit_in, c.deposit.spk.clone(), 0, false, None),
            UtxoEntry::new(float_in, float_spk, 0, false, None),
        ];
        match c.deposit.sign_completed(tx, entries.clone(), &c.service, float_key) {
            Ok(tx) => runs(&tx, &entries),
            Err(_) => false,
        }
    }

    #[test]
    fn a_float_completes_the_last_request_and_takes_back_only_its_own() {
        let c = case_with(true);
        let vault = vault_spk();
        let float_spk = c.deposit.float_spk.clone().unwrap();
        let cost = REWARD + FEE;
        let float_in = KRX / 2;
        // The deposit output pays exactly one request; the float gets its own amount back.
        assert!(completed(&c, cost, float_in, vec![(float_in, &float_spk), (REWARD, &vault)], &c.float));
        // The float may take back less, never more.
        assert!(completed(&c, cost, float_in, vec![(float_in - 1, &float_spk), (REWARD + 1, &vault)], &c.float));
        assert!(!completed(&c, cost, float_in, vec![(float_in + 1, &float_spk), (REWARD - 1, &vault)], &c.float));
        // A deposit output above the cap cannot leave through the float branch.
        assert!(!completed(&c, CAP + 1, float_in, vec![(float_in, &float_spk), (CAP + 1 - FEE, &vault)], &c.float));
        assert!(completed(&c, CAP, float_in, vec![(float_in, &float_spk), (CAP - FEE, &vault)], &c.float));
        // Output 0 to anyone else, or output 1 not the vault.
        assert!(!completed(&c, cost, float_in, vec![(float_in, &c.elsewhere), (REWARD, &vault)], &c.float));
        assert!(!completed(&c, cost, float_in, vec![(float_in, &float_spk), (REWARD, &c.elsewhere)], &c.float));
        // A float input signed by another key.
        assert!(!completed(&c, cost, float_in, vec![(float_in, &float_spk), (REWARD, &vault)], &key(9)));
    }

    #[test]
    fn the_float_branch_refuses_any_other_shape() {
        let c = case_with(true);
        let vault = vault_spk();
        let float_spk = c.deposit.float_spk.clone().unwrap();
        let cost = REWARD + FEE;
        let float_in = KRX / 2;
        let sign_and_run = |tx: Transaction, entries: Vec<UtxoEntry>| {
            let populated_sigs: Vec<Vec<u8>> = {
                let populated = PopulatedTransaction::new(&tx, entries.clone());
                (0..tx.inputs.len())
                    .map(|index| {
                        let key = if entries[index].script_public_key == c.deposit.spk { &c.service } else { &c.float };
                        sign_input(&populated, index, key, SIG_HASH_ALL)
                    })
                    .collect()
            };
            let mut tx = tx;
            for (index, signature) in populated_sigs.into_iter().enumerate() {
                if entries[index].script_public_key == c.deposit.spk {
                    let mut tail = ScriptBuilder::new();
                    tail.add_op(OpFalse).unwrap().add_data(&c.deposit.script).unwrap();
                    tx.inputs[index].signature_script = signature.into_iter().chain(tail.drain()).collect();
                } else {
                    tx.inputs[index].signature_script = signature;
                }
            }
            tx.finalize();
            runs(&tx, &entries)
        };
        let deposit_entry = |amount| UtxoEntry::new(amount, c.deposit.spk.clone(), 0, false, None);
        let float_entry = |amount| UtxoEntry::new(amount, float_spk.clone(), 0, false, None);
        // The good shape, for reference.
        assert!(sign_and_run(
            tx(2, vec![(float_in, &float_spk), (REWARD, &vault)]),
            vec![deposit_entry(cost), float_entry(float_in)]
        ));
        // The deposit as input 1, the float as input 0.
        assert!(!sign_and_run(
            tx(2, vec![(float_in, &float_spk), (REWARD, &vault)]),
            vec![float_entry(float_in), deposit_entry(cost)]
        ));
        // A second deposit output instead of the float.
        assert!(!sign_and_run(
            tx(2, vec![(float_in, &float_spk), (REWARD, &vault)]),
            vec![deposit_entry(cost), deposit_entry(cost)]
        ));
        // Two deposit outputs, the change back to the deposit.
        assert!(!sign_and_run(
            tx(2, vec![(cost, &c.deposit.spk), (REWARD, &vault)]),
            vec![deposit_entry(cost), deposit_entry(cost)]
        ));
        // Three inputs.
        assert!(!sign_and_run(
            tx(3, vec![(2 * float_in, &float_spk), (REWARD, &vault)]),
            vec![deposit_entry(cost), float_entry(float_in), float_entry(float_in)]
        ));
        // The change path with an extra float input.
        assert!(!sign_and_run(
            tx(2, vec![(DEPOSIT - cost + float_in, &c.deposit.spk), (REWARD, &vault)]),
            vec![deposit_entry(DEPOSIT), float_entry(float_in)]
        ));
        // Three outputs.
        assert!(!sign_and_run(
            tx(2, vec![(float_in, &float_spk), (REWARD, &vault), (1, &c.elsewhere)]),
            vec![deposit_entry(cost), float_entry(float_in)]
        ));
    }

    #[test]
    fn the_fee_is_capped_on_both_paths_of_a_float_deposit() {
        let vault = vault_spk();
        let cost = REWARD + FEE;
        let float_in = KRX / 2;
        let change_path = |c: &Case, fee: u64| {
            let entries = vec![UtxoEntry::new(DEPOSIT, c.deposit.spk.clone(), 0, false, None)];
            let tx = c
                .deposit
                .sign(tx(1, vec![(DEPOSIT - cost - (fee - FEE), &c.deposit.spk), (REWARD, &vault)]), entries.clone(), &c.service, false)
                .unwrap();
            runs(&tx, &entries)
        };
        let float = case_with(true);
        assert!(change_path(&float, FEE));
        assert!(!change_path(&float, FEE + 1));
        // The old script, without a float, keeps its rules.
        assert!(change_path(&case_with(false), FEE + 1));
        // The last request: a surplus goes to the vault, not to the fee.
        let float_spk = float.deposit.float_spk.clone().unwrap();
        let surplus = KRX / 10;
        assert!(completed(&float, cost + surplus, float_in, vec![(float_in, &float_spk), (REWARD + surplus, &vault)], &float.float));
        assert!(!completed(&float, cost + surplus, float_in, vec![(float_in, &float_spk), (REWARD, &vault)], &float.float));
        assert!(!completed(&float, cost, float_in, vec![(float_in, &float_spk), (REWARD - 1, &vault)], &float.float));
    }

    #[test]
    fn a_cap_above_four_bytes_is_enforced_on_both_paths() {
        let (user, service, float_key) = (key(1), key(2), key(3));
        let big_cap = 30 * KRX;
        let deposit = Deposit::new(
            &escrow_pubkey_of(&user).unwrap(),
            &escrow_pubkey_of(&service).unwrap(),
            Some(&escrow_pubkey_of(&float_key).unwrap()),
            big_cap,
            Prefix::Mainnet,
        )
        .unwrap();
        let c = Case { deposit, user, service, float: float_key, elsewhere: pay_to_script_hash_script(b"x") };
        let vault = vault_spk();
        let float_spk = c.deposit.float_spk.clone().unwrap();
        let float_in = KRX / 2;
        assert!(completed(&c, big_cap, float_in, vec![(float_in, &float_spk), (big_cap - FEE, &vault)], &c.float));
        assert!(!completed(&c, big_cap + 1, float_in, vec![(float_in, &float_spk), (big_cap + 1 - FEE, &vault)], &c.float));
        let run_change = |change: u64, to_vault: u64| {
            let entries = vec![UtxoEntry::new(40 * KRX, c.deposit.spk.clone(), 0, false, None)];
            let tx = c
                .deposit
                .sign(tx(1, vec![(change, &c.deposit.spk), (to_vault, &vault)]), entries.clone(), &c.service, false)
                .unwrap();
            runs(&tx, &entries)
        };
        assert!(run_change(40 * KRX - big_cap, big_cap - FEE));
        assert!(!run_change(40 * KRX - big_cap - 1, big_cap + 1 - FEE));
    }

    #[test]
    fn only_the_user_key_authorizes_an_account() {
        let user = key(1);
        let pubkey = hex::encode(escrow_pubkey_of(&user).unwrap());
        let sign = |digest: [u8; 32], key: &[u8; 32]| {
            let pair = secp256k1::Keypair::from_seckey_slice(secp256k1::SECP256K1, key).unwrap();
            hex::encode(
                pair.sign_schnorr(secp256k1::Message::from_digest(digest)).as_ref(),
            )
        };
        let good = sign(auth_digest("mainnet", &pubkey, CAP, 10 * CAP, 1_800_000_000), &user);
        assert!(verify_auth("mainnet", &pubkey, CAP, 10 * CAP, 1_800_000_000, &good).is_ok());
        // Any changed term, or another signer, is refused.
        assert!(verify_auth("testnet-10", &pubkey, CAP, 10 * CAP, 1_800_000_000, &good).is_err());
        assert!(verify_auth("mainnet", &pubkey, CAP + 1, 10 * CAP, 1_800_000_000, &good).is_err());
        assert!(verify_auth("mainnet", &pubkey, CAP, 11 * CAP, 1_800_000_000, &good).is_err());
        assert!(verify_auth("mainnet", &pubkey, CAP, 10 * CAP, 1_800_000_001, &good).is_err());
        let forged = sign(auth_digest("mainnet", &pubkey, CAP, 10 * CAP, 1_800_000_000), &key(9));
        assert!(verify_auth("mainnet", &pubkey, CAP, 10 * CAP, 1_800_000_000, &forged).is_err());
        assert!(verify_auth("mainnet", &pubkey, CAP, 10 * CAP, 1_800_000_000, "00").is_err());
    }

    #[test]
    fn terms_rebuild_the_same_address() {
        let c = case();
        let terms = Terms {
            user_pubkey: hex::encode(escrow_pubkey_of(&c.user).unwrap()),
            cap_sompi: CAP,
            float_pubkey: None,
            script_version: None,
            address: None,
        };
        let service = escrow_pubkey_of(&c.service).unwrap();
        let again = Deposit::from_terms(&terms, &service, Prefix::Mainnet).unwrap();
        assert_eq!(again.address.to_string(), c.deposit.address.to_string());
        assert!(c.deposit.address.to_string().starts_with("keryx:p"));
        // Another cap or another user gives another address.
        let other = Terms { cap_sompi: CAP + 1, ..terms.clone() };
        assert_ne!(
            Deposit::from_terms(&other, &service, Prefix::Mainnet).unwrap().address.to_string(),
            c.deposit.address.to_string()
        );
        assert!(Deposit::new(&service, &service, None, CAP, Prefix::Mainnet).is_err());
        assert!(Deposit::new(&service, &key(5), Some(&service), CAP, Prefix::Mainnet).is_err());
        // The float key is part of the address; an old deposit keeps its address.
        let with_float = Terms { float_pubkey: Some(hex::encode(escrow_pubkey_of(&c.float).unwrap())), ..terms.clone() };
        // Versions: inferred when absent, checked against the float key, and the saved address.
        assert_eq!(terms.version(), 1);
        assert_eq!(with_float.version(), 2);
        let v2_without_float = Terms { script_version: Some(2), ..terms.clone() };
        assert!(Deposit::from_terms(&v2_without_float, &service, Prefix::Mainnet).is_err());
        let v1_with_float = Terms { script_version: Some(1), ..with_float.clone() };
        assert!(Deposit::from_terms(&v1_with_float, &service, Prefix::Mainnet).is_err());
        let unknown = Terms { script_version: Some(3), ..with_float.clone() };
        assert!(Deposit::from_terms(&unknown, &service, Prefix::Mainnet).is_err());
        let built = Deposit::from_terms(&with_float, &service, Prefix::Mainnet).unwrap();
        let pinned = Terms { address: Some(built.address.to_string()), ..with_float.clone() };
        assert!(Deposit::from_terms(&pinned, &service, Prefix::Mainnet).is_ok());
        let moved = Terms { address: Some(c.deposit.address.to_string()), ..with_float.clone() };
        assert!(Deposit::from_terms(&moved, &service, Prefix::Mainnet).is_err());
        assert_ne!(
            Deposit::from_terms(&with_float, &service, Prefix::Mainnet).unwrap().address.to_string(),
            c.deposit.address.to_string()
        );
    }
}

