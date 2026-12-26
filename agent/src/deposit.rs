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
//! ENDIF
//! ```
//!
//! The user withdraws at any time with their own key. The service key can only pay an inference
//! request; the service takes the price of that request and returns the rest to the deposit.

use anyhow::{Result, anyhow, ensure};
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
        OpNumEqualVerify, OpTrue, OpTxInputCount, OpTxInputSpk, OpTxOutputCount, OpTxOutputSpk,
    },
    pay_to_script_hash_script,
    script_builder::ScriptBuilder,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// What the user agreed to when opening the deposit.
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct Terms {
    /// The user's x-only public key, in hex.
    pub(crate) user_pubkey: String,
    /// Which script the deposit address commits to.
    pub(crate) script_version: u8,
    /// The deposit address computed when the deposit was opened, checked on every load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) address: Option<String>,
}

/// Script version of every deposit. Versions 1 and 2 were only used in trials.
pub(crate) const SCRIPT_VERSION: u8 = 3;

/// Digest the user's wallet signs to open an account, or to get a new API key for it.
pub(crate) fn auth_digest(network: &str, user_pubkey: &str, daily: u64, timestamp: u64) -> [u8; 32] {
    Sha256::digest(format!("KeryxDepositAuthV2|{network}|{user_pubkey}|{daily}|{timestamp}")).into()
}

/// Checks the user's schnorr signature over `auth_digest`.
pub(crate) fn verify_auth(
    network: &str,
    user_pubkey: &str,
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
    let digest = secp256k1::Message::from_digest(auth_digest(network, user_pubkey, daily, timestamp));
    secp256k1::SECP256K1
        .verify_schnorr(&sig, &digest, &key)
        .map_err(|_| anyhow!("the signature does not match the user key"))
}

#[derive(Clone)]
pub(crate) struct Deposit {
    pub(crate) script: Vec<u8>,
    pub(crate) spk: ScriptPublicKey,
    pub(crate) address: Address,
}

pub(crate) fn vault_spk() -> ScriptPublicKey {
    ScriptPublicKey::new(0, INFERENCE_VAULT_SCRIPT.to_vec().into())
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
    pub(crate) fn new(user: &[u8; 32], service: &[u8; 32], prefix: Prefix) -> Result<Self> {
        ensure!(user != service, "the user and service keys must differ");
        let mut builder = ScriptBuilder::new();
        builder
            .add_op(OpIf)?
            .add_data(user)?
            .add_op(OpCheckSig)?
            .add_op(OpElse)?
            .add_data(service)?
            .add_op(OpCheckSigVerify)?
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
            .add_i64(0)?
            .add_op(OpTxInputSpk)?
            .add_i64(0)?
            .add_ops(&[OpTxOutputSpk, OpEqual])?
            .add_op(OpEndIf)?;
        let script = builder.drain();
        let spk = pay_to_script_hash_script(&script);
        let address = extract_script_pub_key_address(&spk, prefix).map_err(|e| anyhow!("{e}"))?;
        Ok(Self { script, spk, address })
    }

    pub(crate) fn from_terms(terms: &Terms, service: &[u8; 32], prefix: Prefix) -> Result<Self> {
        ensure!(
            terms.script_version == SCRIPT_VERSION,
            "unknown deposit script version {}",
            terms.script_version
        );
        let mut user = [0u8; 32];
        hex::decode_to_slice(&terms.user_pubkey, &mut user)
            .map_err(|_| anyhow!("the user public key must be 64 hex characters"))?;
        let deposit = Self::new(&user, service, prefix)?;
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
    const DEPOSIT: u64 = 20 * KRX;
    const REWARD: u64 = 150_000_000;
    const FEE: u64 = KRX / 10;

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
        elsewhere: ScriptPublicKey,
    }

    fn case() -> Case {
        let (user, service) = (key(1), key(2));
        let deposit = Deposit::new(
            &escrow_pubkey_of(&user).unwrap(),
            &escrow_pubkey_of(&service).unwrap(),
            Prefix::Mainnet,
        )
        .unwrap();
        Case { deposit, user, service, elsewhere: pay_to_script_hash_script(b"another script") }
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
        let c = case();
        let withdraw = || tx(1, vec![(DEPOSIT - FEE, &c.elsewhere)]);
        assert!(accepted(&c, withdraw(), Some(&c.user), true));
        assert!(!accepted(&c, withdraw(), Some(&c.service), true));
        assert!(!accepted(&c, withdraw(), Some(&key(9)), true));
    }

    #[test]
    fn the_service_only_pays_an_inference_request() {
        let c = case();
        let vault = vault_spk();
        let change = DEPOSIT - REWARD - FEE;
        let good = || tx(1, vec![(change, &c.deposit.spk), (REWARD, &vault)]);
        assert!(accepted(&c, good(), Some(&c.service), false));
        assert!(!accepted(&c, good(), Some(&c.user), false));
        assert!(!accepted(&c, good(), Some(&key(9)), false));
        assert!(!accepted(&c, good(), None, false));
        let refused = |tx| !accepted(&c, tx, Some(&c.service), false);
        // Change to another address.
        assert!(refused(tx(1, vec![(change, &c.elsewhere), (REWARD, &vault)])));
        // Second output is not the vault.
        assert!(refused(tx(1, vec![(change, &c.deposit.spk), (REWARD, &c.elsewhere)])));
        // No change output, or a third output.
        assert!(refused(tx(1, vec![(DEPOSIT - FEE, &vault)])));
        assert!(refused(tx(1, vec![(change - KRX, &c.deposit.spk), (REWARD, &vault), (KRX, &c.elsewhere)])));
        // Two deposit outputs merged.
        assert!(refused(tx(2, vec![(change, &c.deposit.spk), (REWARD, &vault)])));
        // Outputs in the wrong order.
        assert!(refused(tx(1, vec![(REWARD, &vault), (change, &c.deposit.spk)])));
    }

    /// The site rebuilds the script itself: its tests check these same values.
    #[test]
    fn the_script_is_pinned() {
        let c = case();
        assert_eq!(
            hex::encode(&c.deposit.script),
            concat!(
                "63201b84c5567b126440995d3ed5aaba0565d71e1834604819ff9c17f5e9d5dd078fac67204d4b6cd1361032ca9bd2aeb9d900aa",
                "4d45d9ead80ac9423374c451a7254d0766adb3519db4529d51c30b00006a0761697661756c748800bf00c38768"
            )
        );
        assert_eq!(
            c.deposit.address.to_string(),
            "keryx:pqrydrm6uat3x4p9wntt9s3w9ua9pxtycrf85t9yfq76hzdmaavjzudnadf20"
        );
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
        let good = sign(auth_digest("mainnet", &pubkey, 50 * KRX, 1_800_000_000), &user);
        assert!(verify_auth("mainnet", &pubkey, 50 * KRX, 1_800_000_000, &good).is_ok());
        // Any changed term, or another signer, is refused.
        assert!(verify_auth("testnet-10", &pubkey, 50 * KRX, 1_800_000_000, &good).is_err());
        assert!(verify_auth("mainnet", &pubkey, 51 * KRX, 1_800_000_000, &good).is_err());
        assert!(verify_auth("mainnet", &pubkey, 50 * KRX, 1_800_000_001, &good).is_err());
        let forged = sign(auth_digest("mainnet", &pubkey, 50 * KRX, 1_800_000_000), &key(9));
        assert!(verify_auth("mainnet", &pubkey, 50 * KRX, 1_800_000_000, &forged).is_err());
        assert!(verify_auth("mainnet", &pubkey, 50 * KRX, 1_800_000_000, "00").is_err());
    }

    #[test]
    fn terms_rebuild_the_same_address() {
        let c = case();
        let service = escrow_pubkey_of(&c.service).unwrap();
        let built = |terms: &Terms| Deposit::from_terms(terms, &service, Prefix::Mainnet);
        let terms = Terms {
            user_pubkey: hex::encode(escrow_pubkey_of(&c.user).unwrap()),
            script_version: SCRIPT_VERSION,
            address: Some(c.deposit.address.to_string()),
        };
        assert_eq!(built(&terms).unwrap().address.to_string(), c.deposit.address.to_string());
        assert!(c.deposit.address.to_string().starts_with("keryx:p"));
        // Another user gives another address, which no longer matches the saved one.
        let other = Terms { user_pubkey: hex::encode(escrow_pubkey_of(&key(5)).unwrap()), ..terms.clone() };
        assert!(built(&other).is_err());
        assert_ne!(
            built(&Terms { address: None, ..other }).unwrap().address.to_string(),
            c.deposit.address.to_string()
        );
        assert!(built(&Terms { script_version: 2, ..terms.clone() }).is_err());
        assert!(Deposit::new(&service, &service, Prefix::Mainnet).is_err());
    }
}
