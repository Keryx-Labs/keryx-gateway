//! Reads a signed payment strictly, so that one payment has one key however it is written.

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;

use super::{canonical, key};

/// What identifies a signed payment.
pub(super) struct Proof {
    /// Same for every way to write one payment.
    pub(super) key: String,
    /// Digest of the payment as it was sent.
    pub(super) digest: String,
    /// Unix time the payment expires at, when it names one.
    pub(super) valid_before: Option<u64>,
}

impl Proof {
    /// `None` when `payload` is not exactly a payment for `network`.
    pub(super) fn read(network: &str, payload: &Value) -> Option<Self> {
        let digest = key(&canonical(payload));
        if network.starts_with("eip155:") {
            let authorization = Authorization::read(payload)?;
            return Some(Self {
                // The USDC contract accepts one nonce per payer, once.
                key: key(&format!("{network}\0{}\0{}", authorization.from, authorization.nonce)),
                digest,
                valid_before: Some(authorization.valid_before),
            });
        }
        let message = solana_message(payload)?;
        Some(Self {
            key: key(&format!("{network}\0{}", hex::encode(message))),
            digest,
            valid_before: None,
        })
    }
}

/// An EIP-3009 authorization, in lowercase hex without `0x`.
pub(super) struct Authorization {
    pub(super) from: String,
    pub(super) to: String,
    pub(super) value: u128,
    pub(super) nonce: String,
    pub(super) valid_before: u64,
}

impl Authorization {
    pub(super) fn read(payload: &Value) -> Option<Self> {
        let fields = |value: &Value, names: &[&str]| {
            value
                .as_object()
                .is_some_and(|map| map.len() == names.len() && names.iter().all(|name| map.contains_key(*name)))
        };
        let signed = &payload["authorization"];
        if !fields(payload, &["signature", "authorization"])
            || !fields(signed, &["from", "to", "value", "validAfter", "validBefore", "nonce"])
        {
            return None;
        }
        let hexadecimal = |name: &str, digits: usize| {
            signed[name]
                .as_str()
                .and_then(|text| text.strip_prefix("0x"))
                .filter(|text| text.len() == digits && text.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(str::to_ascii_lowercase)
        };
        let decimal = |name: &str| signed[name].as_str().filter(|text| text.bytes().all(|b| b.is_ascii_digit()));
        Some(Self {
            from: hexadecimal("from", 40)?,
            to: hexadecimal("to", 40)?,
            value: decimal("value")?.parse().ok()?,
            nonce: hexadecimal("nonce", 64)?,
            valid_before: decimal("validBefore")?.parse().ok()?,
        })
    }
}

/// The signed message of a Solana payment: the signatures around it include the facilitator's,
/// which is empty or anything until it signs.
pub(super) fn solana_message(payload: &Value) -> Option<Vec<u8>> {
    if payload.as_object()?.len() != 1 {
        return None;
    }
    let bytes = STANDARD.decode(payload["transaction"].as_str()?).ok()?;
    message_of(&bytes).map(<[u8]>::to_vec)
}

/// The message of a serialized transaction, with nothing left around it but its signatures.
pub(super) fn message_of(bytes: &[u8]) -> Option<&[u8]> {
    const SIGNATURE: usize = 64;
    const V1: u8 = 0x81;
    let mut rest = Reader(bytes);
    if bytes.first() == Some(&V1) {
        let signers = usize::from(v1_message(&mut rest)?);
        let length = bytes.len() - rest.0.len();
        return (signers > 0 && rest.0.len() == signers * SIGNATURE).then(|| &bytes[..length]);
    }
    let signatures = rest.compact()?;
    rest.take(signatures * SIGNATURE)?;
    let message = rest.0;
    let signers = usize::from(legacy_or_v0_message(&mut rest)?);
    (signers > 0 && signers == signatures && rest.0.is_empty()).then_some(message)
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(count)?;
        self.0 = tail;
        Some(head)
    }

    fn byte(&mut self) -> Option<u8> {
        self.take(1).map(|byte| byte[0])
    }

    /// A length of 1 to 3 bytes, in its shortest form only.
    fn compact(&mut self) -> Option<usize> {
        let mut value = 0usize;
        for index in 0..3 {
            let byte = self.byte()?;
            value |= usize::from(byte & 0x7f) << (7 * index);
            if byte & 0x80 == 0 {
                return ((index == 0 || byte != 0) && value <= usize::from(u16::MAX)).then_some(value);
            }
        }
        None
    }

    /// A compact length and that many items of `size` bytes.
    fn list(&mut self, size: usize) -> Option<&'a [u8]> {
        let count = self.compact()?;
        self.take(count * size)
    }
}

/// Reads past the message and returns how many signatures it asks for.
fn legacy_or_v0_message(rest: &mut Reader) -> Option<u8> {
    let first = rest.byte()?;
    let versioned = first == 0x80;
    let signers = match first {
        0x80 => rest.byte()?,
        0x81.. => return None,
        signers => signers,
    };
    rest.take(2)?;
    rest.list(32)?;
    rest.take(32)?;
    for _ in 0..rest.compact()? {
        rest.byte()?;
        rest.list(1)?;
        rest.list(1)?;
    }
    if versioned {
        for _ in 0..rest.compact()? {
            rest.take(32)?;
            rest.list(1)?;
            rest.list(1)?;
        }
    }
    Some(signers)
}

/// Same, for version 1, whose signatures come after the message.
fn v1_message(rest: &mut Reader) -> Option<u8> {
    rest.byte()?;
    let signers = rest.byte()?;
    rest.take(2)?;
    let settings = u32::from_le_bytes(rest.take(4)?.try_into().ok()?);
    // Bits 0 and 1 stand for one value of 8 bytes, bits 2 to 4 for one of 4 bytes each.
    if settings >= 1 << 5 || matches!(settings & 3, 1 | 2) {
        return None;
    }
    rest.take(32)?;
    let instructions = usize::from(rest.byte()?);
    let addresses = usize::from(rest.byte()?);
    rest.take(addresses * 32)?;
    rest.take(settings.count_ones() as usize * 4)?;
    let sizes: usize = rest
        .take(instructions * 4)?
        .chunks_exact(4)
        .map(|header| usize::from(header[1]) + usize::from(u16::from_le_bytes([header[2], header[3]])))
        .sum();
    rest.take(sizes)?;
    Some(signers)
}

#[cfg(test)]
pub(in crate::gateway) const SETTLED_V1: &str = "810201030f000000bc9c5a5535bb0e4d140c6dfcfb86c3c3d57379e3f30580afab1ae58ac14766b702071cc66ed43751115a42b5905132c4f668328611e5e8deb7d862585d2a3551d001fd193ef2a32c1083cdc3ee4c383d04f7be92860e44c1f4b61afb46622712b33c173138d5a06f3553b0de9de2c06a2e33f6477d188166494e245e6e61887947d7d1a1e55a231bd3791fc00ea6ea67e0fd2c13f88fe3c7a2a84de1eb74ad60c51c3b442cb3912157f13a933d0134282d032b5ffecd01a2dbf1b7790608df002ea7054a535a992921064d24e87160da387c7c35b5ddbc92bb81e41fa8404105448d06ddf6e1d765a193d9cbe146ceeb79ac1cb485ed5f5b37913a8cf5857eff00a90100000000000000204e00000000400006040a0005002000030402010c102700000000000006376132323038343735663335663164323734303131383965333835353765363996f77647ca42ef6d820e36a00b8582e00b33346c70b19f8b0e2a5ee9733ddd6f586e910f4590cb3ab3e24e135f7017503039e9ef3d92727856cb1658593ea10afe9f3c0be089058bc744798f54085bd3745e6280b9ad7abb3a5c1e588ea387d2ceb5510df621b06f7c972bf96be33e23a9c4c2c5d9f1728a10343f183f75800a";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BASE: &str = "eip155:8453";
    const SOLANA: &str = "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp";

    fn authorization() -> Value {
        json!({ "signature": "0x01", "authorization": {
            "from": format!("0x{}", "aB".repeat(20)), "to": format!("0x{}", "11".repeat(20)), "value": "50000",
            "validAfter": "0", "validBefore": "1900000000", "nonce": format!("0x{}", "cD".repeat(32)),
        } })
    }

    #[test]
    fn an_authorization_has_one_key_and_no_room_for_more() {
        let first = Proof::read(BASE, &authorization()).unwrap();
        assert_eq!(first.valid_before, Some(1_900_000_000));
        let mut varied = authorization();
        varied["signature"] = "0x02".into();
        varied["authorization"]["from"] = format!("0x{}", "ab".repeat(20)).into();
        varied["authorization"]["nonce"] = format!("0x{}", "CD".repeat(32)).into();
        let second = Proof::read(BASE, &varied).unwrap();
        assert_eq!(first.key, second.key);
        assert_ne!(first.digest, second.digest);
        varied["authorization"]["nonce"] = format!("0x{}", "ce".repeat(32)).into();
        assert_ne!(first.key, Proof::read(BASE, &varied).unwrap().key);

        for extra in ["x", "permit2Authorization", "transaction"] {
            let mut more = authorization();
            more[extra] = json!({});
            assert!(Proof::read(BASE, &more).is_none(), "{extra} was accepted");
        }
        let mut more = authorization();
        more["authorization"]["x"] = 1.into();
        assert!(Proof::read(BASE, &more).is_none());
        for (field, bad) in [("validBefore", json!(1)), ("validBefore", json!("+1")), ("nonce", json!("0x1")), ("from", json!("ab"))] {
            let mut wrong = authorization();
            wrong["authorization"][field] = bad;
            assert!(Proof::read(BASE, &wrong).is_none(), "{field} was accepted");
        }
        assert!(Proof::read(SOLANA, &authorization()).is_none());
    }

    fn v0(slot: u8, tables: bool) -> Vec<u8> {
        let mut bytes = vec![1];
        bytes.extend([slot; 64]);
        bytes.extend([0x80, 1, 0, 1, 2]);
        bytes.extend([5; 64]);
        bytes.extend([6; 32]);
        bytes.extend([1, 1, 1, 0, 3, 7, 7, 7]);
        if tables {
            bytes.push(1);
            bytes.extend([8; 32]);
            bytes.extend([1, 4, 0]);
        } else {
            bytes.push(0);
        }
        bytes
    }

    #[test]
    fn a_solana_transaction_has_one_key_and_no_room_for_more() {
        let read = |bytes: &[u8]| Proof::read(SOLANA, &json!({ "transaction": STANDARD.encode(bytes) }));
        // A payment settled on Solana devnet.
        let v1 = hex::decode(SETTLED_V1).unwrap();
        let mut legacy = v0(0, false);
        legacy.remove(65);
        legacy.pop();
        for bytes in [v1.clone(), v0(0, false), v0(0, true), legacy] {
            let key = read(&bytes).unwrap().key;
            let mut longer = bytes.clone();
            longer.push(0);
            assert!(read(&longer).is_none());
            for length in 0..bytes.len() {
                assert!(read(&bytes[..length]).is_none(), "{length} bytes were accepted");
            }
            let mut other = bytes.clone();
            other[if bytes[0] == 0x81 { 20 } else { 150 }] ^= 1;
            assert_ne!(read(&other).unwrap().key, key);
        }
        // The facilitator's signature changes nothing.
        assert_eq!(read(&v0(0, false)).unwrap().key, read(&v0(9, false)).unwrap().key);
        let mut signed = v1.clone();
        *signed.last_mut().unwrap() ^= 1;
        assert_eq!(read(&signed).unwrap().key, read(&v1).unwrap().key);

        let junk = json!({ "transaction": STANDARD.encode(&v1), "authorization": authorization()["authorization"] });
        assert!(Proof::read(SOLANA, &junk).is_none());
        assert!(Proof::read(BASE, &json!({ "transaction": STANDARD.encode(&v1) })).is_none());
    }

    #[test]
    fn lengths_have_one_form() {
        assert_eq!(Reader(&[0x7f]).compact(), Some(127));
        assert_eq!(Reader(&[0x80, 0x01]).compact(), Some(128));
        assert_eq!(Reader(&[0x81, 0x00]).compact(), None);
        assert_eq!(Reader(&[0xff, 0xff, 0x03]).compact(), Some(65_535));
        assert_eq!(Reader(&[0xff, 0xff, 0x04]).compact(), None);
        assert_eq!(Reader(&[0x80]).compact(), None);
    }
}
