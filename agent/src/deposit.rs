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
//! The user withdraws at any time with their own key. The service key can only pay an inference
//! request, with the change returning to the deposit and at most `cap` sompi leaving per request.

use anyhow::{Result, anyhow, ensure};
use keryx_addresses::{Address, Prefix};
use keryx_consensus_core::{
    hashing::sighash_type::SIG_HASH_ALL,
    sign::sign_input,
    tx::{PopulatedTransaction, ScriptPublicKey, Transaction, UtxoEntry},
};
use keryx_inference::INFERENCE_VAULT_SCRIPT;
use keryx_txscript::{
    extract_script_pub_key_address,
    opcodes::codes::{
        OpCheckSig, OpCheckSigVerify, OpElse, OpEndIf, OpEqualVerify, OpFalse, OpIf,
        OpLessThanOrEqual, OpNumEqualVerify, OpSub, OpTrue, OpTxInputAmount, OpTxInputCount,
        OpTxInputIndex, OpTxInputSpk, OpTxOutputAmount, OpTxOutputCount, OpTxOutputSpk,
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
    pub(crate) fn new(user: &[u8; 32], service: &[u8; 32], cap: u64, prefix: Prefix) -> Result<Self> {
        ensure!(
            cap > 0 && i64::try_from(cap).is_ok(),
            "the deposit cap must be a positive amount"
        );
        ensure!(user != service, "the user and service keys must differ");
        let mut builder = ScriptBuilder::new();
        let script = builder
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
            .add_ops(&[OpTxInputIndex, OpTxInputSpk])?
            .add_i64(0)?
            .add_ops(&[OpTxOutputSpk, OpEqualVerify])?
            .add_ops(&[OpTxInputIndex, OpTxInputAmount])?
            .add_i64(0)?
            .add_ops(&[OpTxOutputAmount, OpSub])?
            .add_i64(cap as i64)?
            .add_op(OpLessThanOrEqual)?
            .add_op(OpEndIf)?
            .drain();
        let spk = pay_to_script_hash_script(&script);
        let address = extract_script_pub_key_address(&spk, prefix).map_err(|e| anyhow!("{e}"))?;
        Ok(Self {
            script,
            spk,
            address,
            cap,
        })
    }

    pub(crate) fn from_terms(terms: &Terms, service: &[u8; 32], prefix: Prefix) -> Result<Self> {
        let mut user = [0u8; 32];
        hex::decode_to_slice(&terms.user_pubkey, &mut user)
            .map_err(|_| anyhow!("the user public key must be 64 hex characters"))?;
        Self::new(&user, service, terms.cap_sompi, prefix)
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
            input.sig_op_count = 1;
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
    use keryx_txscript::{TxScriptEngine, caches::Cache};

    const KRX: u64 = 100_000_000;
    const CAP: u64 = 5 * KRX;
    const DEPOSIT: u64 = 20 * KRX;
    const REWARD: u64 = 150_000_000;
    const FEE: u64 = 30_000_000;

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
            CAP,
            Prefix::Mainnet,
        )
        .unwrap();
        Case {
            deposit,
            user,
            service,
            elsewhere: pay_to_script_hash_script(b"another script"),
        }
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
            .map(|_| UtxoEntry::new(DEPOSIT, case.deposit.spk.clone(), 0, false))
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
        let cache = Cache::new(1_000);
        let reused = SigHashReusedValuesUnsync::new();
        let populated = PopulatedTransaction::new(&tx, entries.clone());
        (0..tx.inputs.len()).all(|index| {
            TxScriptEngine::from_transaction_input(
                &populated,
                &tx.inputs[index],
                index,
                &entries[index],
                &reused,
                &cache,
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
    fn the_service_pays_an_inference_request_up_to_the_cap() {
        let c = case();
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

    #[test]
    fn the_service_cannot_move_funds_anywhere_else() {
        let c = case();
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
        assert!(Deposit::new(&service, &service, CAP, Prefix::Mainnet).is_err());
    }
}
