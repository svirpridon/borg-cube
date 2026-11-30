//! Passkeys (PLAN.md "Auth"), verified by `webauthn-rs`: this module is
//! the glue. A registered passkey goes into the TOML as `webauthn-rs`'s
//! serialized `Passkey`, base64url-encoded; the sign counter lives in
//! SQLite (the config is read-only to borg-cube).

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use webauthn_rs::prelude::{Passkey, Url, Webauthn, WebauthnBuilder};

/// Random bytes from the OS.
pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("the OS has no randomness to give");
    b
}

// ---------------------------------------------------------------- glue

/// The relying party for the configured origin; its ID is the origin's
/// domain name.
pub fn relying_party(origin: &str) -> Result<Webauthn, String> {
    let url = Url::parse(origin).map_err(|e| format!("{origin}: {e}"))?;
    let rp_id = url
        .domain()
        .ok_or_else(|| format!("{origin}: passkeys need a domain name, not an address"))?;
    WebauthnBuilder::new(rp_id, &url)
        .and_then(|b| b.rp_name("borg-cube").build())
        .map_err(|e| format!("{origin}: not usable for passkeys: {e}"))
}

/// A passkey as the TOML holds it.
pub fn encode_passkey(p: &Passkey) -> String {
    URL_SAFE_NO_PAD.encode(serde_json::to_vec(p).expect("serializable"))
}

pub fn decode_passkey(s: &str) -> Result<Passkey, String> {
    let bytes = URL_SAFE_NO_PAD
        .decode(s)
        .map_err(|e| format!("not base64url: {e}"))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("not a passkey: {e}"))
}

/// The sign counter must grow, unless the authenticator doesn't keep one
/// (always 0). A counter that doesn't grow means a cloned key or a replay.
pub fn check_counter(stored: u32, now: u32) -> Result<(), String> {
    if (now == 0 && stored == 0) || now > stored {
        Ok(())
    } else {
        Err("signature counter went backwards: possibly a cloned key".into())
    }
}

#[cfg(test)]
pub mod soft {
    //! A software authenticator for tests (ES256).
    use super::*;
    use p256::ecdsa::{SigningKey, signature::Signer};
    use serde_cbor_2::Value as C;
    use sha2::{Digest, Sha256};

    fn sha256(data: &[u8]) -> Vec<u8> {
        Sha256::digest(data).to_vec()
    }

    const FLAG_UP: u8 = 0x01;
    const FLAG_UV: u8 = 0x04;
    const FLAG_AT: u8 = 0x40;

    #[derive(Clone)]
    pub struct Authenticator {
        pub key: SigningKey,
        pub id: Vec<u8>,
        pub count: u32,
    }

    fn cbor(pairs: Vec<(C, C)>) -> Vec<u8> {
        serde_cbor_2::to_vec(&C::Map(pairs.into_iter().collect())).unwrap()
    }

    impl Authenticator {
        pub fn new() -> Authenticator {
            let key = SigningKey::from_slice(&random::<32>()).unwrap();
            Authenticator {
                key,
                id: random::<16>().to_vec(),
                count: 0,
            }
        }

        /// The public key as COSE: EC2 (kty 2), ES256 (alg -7), P-256
        /// (crv 1), x and y.
        pub fn cose(&self) -> Vec<u8> {
            let p = self.key.verifying_key().to_sec1_point(false);
            let b = p.as_bytes();
            cbor(vec![
                (C::Integer(1), C::Integer(2)),
                (C::Integer(3), C::Integer(-7)),
                (C::Integer(-1), C::Integer(1)),
                (C::Integer(-2), C::Bytes(b[1..33].to_vec())),
                (C::Integer(-3), C::Bytes(b[33..65].to_vec())),
            ])
        }

        fn client_data(kind: &str, challenge: &str, origin: &str) -> Vec<u8> {
            serde_json::json!({"type": kind, "challenge": challenge, "origin": origin})
                .to_string()
                .into_bytes()
        }

        /// navigator.credentials.create(): (clientDataJSON, attestationObject)
        pub fn create(&self, rp_id: &str, origin: &str, challenge: &str) -> (Vec<u8>, Vec<u8>) {
            let cd = Self::client_data("webauthn.create", challenge, origin);
            let mut ad = sha256(rp_id.as_bytes());
            ad.push(FLAG_UP | FLAG_UV | FLAG_AT);
            ad.extend_from_slice(&0u32.to_be_bytes());
            ad.extend_from_slice(&[0u8; 16]);
            ad.extend_from_slice(&(self.id.len() as u16).to_be_bytes());
            ad.extend_from_slice(&self.id);
            ad.extend(self.cose());
            let obj = cbor(vec![
                (C::Text("fmt".into()), C::Text("none".into())),
                (C::Text("attStmt".into()), C::Map(Default::default())),
                (C::Text("authData".into()), C::Bytes(ad)),
            ]);
            (cd, obj)
        }

        /// navigator.credentials.get(): (clientDataJSON, authenticatorData, signature)
        pub fn get(
            &mut self,
            rp_id: &str,
            origin: &str,
            challenge: &str,
        ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
            self.count += 1;
            let cd = Self::client_data("webauthn.get", challenge, origin);
            let mut ad = sha256(rp_id.as_bytes());
            ad.push(FLAG_UP | FLAG_UV);
            ad.extend_from_slice(&self.count.to_be_bytes());
            let mut msg = ad.clone();
            msg.extend_from_slice(&sha256(&cd));
            let sig: p256::ecdsa::Signature = self.key.sign(&msg);
            (cd, ad, sig.to_der().as_bytes().to_vec())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters() {
        assert!(check_counter(0, 0).is_ok());
        assert!(check_counter(4, 5).is_ok());
        assert!(check_counter(5, 5).is_err());
        assert!(check_counter(5, 0).is_err());
    }

    #[test]
    fn origins() {
        assert!(relying_party("https://backup.example.com").is_ok());
        assert!(relying_party("http://localhost:8484").is_ok());
        assert!(relying_party("https://192.168.1.5").is_err());
        assert!(decode_passkey("e30").is_err()); // "{}"
    }
}
