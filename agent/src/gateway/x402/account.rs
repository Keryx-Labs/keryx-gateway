//! The operator's PayAI account: each call to the facilitator carries a short-lived token signed
//! with its API key.

use anyhow::{Context, Result, bail, ensure};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD},
};
use ring::signature::Ed25519KeyPair;
use serde_json::json;
use zeroize::Zeroizing;

/// Seconds a token is valid.
const LIFETIME: u64 = 120;

pub(crate) struct Account {
    id: String,
    key: Ed25519KeyPair,
}

impl Account {
    /// The account named by `PAYAI_API_KEY_ID` and `PAYAI_API_KEY_SECRET`, if they are set.
    pub(crate) fn from_env() -> Result<Option<Self>> {
        let read = |name| std::env::var(name).ok().filter(|value| !value.trim().is_empty());
        match (read("PAYAI_API_KEY_ID"), read("PAYAI_API_KEY_SECRET").map(Zeroizing::new)) {
            (None, None) => Ok(None),
            (Some(id), Some(secret)) => Self::new(&id, &secret).map(Some),
            _ => bail!("set both PAYAI_API_KEY_ID and PAYAI_API_KEY_SECRET, or neither"),
        }
    }

    pub(crate) fn new(id: &str, secret: &str) -> Result<Self> {
        let id = id.trim().to_owned();
        ensure!(!id.is_empty(), "PAYAI_API_KEY_ID is empty");
        let secret = secret.trim();
        let secret = secret.strip_prefix("payai_sk_").unwrap_or(secret).trim_end_matches('=');
        let secret = Zeroizing::new(secret.replace('-', "+").replace('_', "/"));
        let der = STANDARD_NO_PAD.decode(secret.as_bytes()).map(Zeroizing::new);
        let key = der
            .ok()
            .and_then(|der| Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der).ok())
            .context("PAYAI_API_KEY_SECRET is not a PayAI API key secret")?;
        Ok(Self { id, key })
    }

    /// A token valid from `now`, in Unix seconds.
    pub(super) fn token(&self, now: u64) -> String {
        let nonce: [u8; 16] = rand::random();
        let part = |value: serde_json::Value| URL_SAFE_NO_PAD.encode(value.to_string());
        let message = format!(
            "{}.{}",
            part(json!({ "alg": "EdDSA", "typ": "JWT", "kid": self.id })),
            part(json!({
                "sub": self.id, "iss": "payai-merchant", "iat": now, "exp": now + LIFETIME, "jti": hex::encode(nonce),
            })),
        );
        let signature = URL_SAFE_NO_PAD.encode(self.key.sign(message.as_bytes()));
        format!("{message}.{signature}")
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ring::signature::{ED25519, UnparsedPublicKey};
    use serde_json::Value;

    /// Key pair of the first test of RFC 8032.
    pub(crate) const SECRET: &str = "payai_sk_MC4CAQAwBQYDK2VwBCIEIJ1hsZ3v/VpguoRK9JLsLMREScVpezJpGXA7rAMcrn9g";
    const PUBLIC: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";

    /// The claims of a token signed with `SECRET`.
    pub(crate) fn claims(token: &str) -> Option<Value> {
        let (message, signature) = token.rsplit_once('.')?;
        let public = UnparsedPublicKey::new(&ED25519, hex::decode(PUBLIC).unwrap());
        public.verify(message.as_bytes(), &URL_SAFE_NO_PAD.decode(signature).ok()?).ok()?;
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(message.split_once('.')?.1).ok()?).ok()
    }

    #[test]
    fn tokens_are_signed_with_the_account_key() {
        let account = Account::new(" merchant ", SECRET).unwrap();
        let claims = claims(&account.token(1_000)).unwrap();
        assert_eq!((&claims["sub"], &claims["iss"]), (&json!("merchant"), &json!("payai-merchant")));
        assert_eq!((&claims["iat"], &claims["exp"]), (&json!(1_000), &json!(1_120)));
        assert_ne!(account.token(1_000), account.token(1_000));
        assert!(Account::new("merchant", SECRET.trim_start_matches("payai_sk_")).is_ok());
        for bad in ["", "payai_sk_", "not base64!", "bm90IGEga2V5"] {
            assert!(Account::new("merchant", bad).is_err(), "{bad} was accepted");
        }
        assert!(Account::new("", SECRET).is_err());
    }
}
