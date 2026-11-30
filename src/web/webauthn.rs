//! Passkeys (PLAN.md "Auth"), verified by `webauthn-rs`: this module is
//! the glue. A registered passkey goes into the TOML as `webauthn-rs`'s
//! serialized `Passkey`, base64url-encoded; the sign counter lives in
//! SQLite (the config is read-only to borg-cube).

use sha2::{Digest, Sha256};
use webauthn_rs::prelude::{Passkey, Url, Webauthn, WebauthnBuilder};

// ---------------------------------------------------------------- base64url

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// base64url without padding (what WebAuthn uses).
pub fn b64(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..=chunk.len() {
            s.push(B64[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    s
}

/// Decode base64url (padding and the standard alphabet's `+/` accepted).
pub fn unb64(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return Err("not base64url".into()),
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// Random bytes from the kernel.
pub fn random<const N: usize>() -> [u8; N] {
    use std::io::Read;
    let mut b = [0u8; N];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .expect("/dev/urandom");
    b
}

// ---------------------------------------------------------------- glue

/// The relying party for the configured origin; `rp_id` is the origin's host.
pub fn relying_party(origin: &str, rp_id: &str) -> Result<Webauthn, String> {
    let url = Url::parse(origin).map_err(|e| format!("{origin}: {e}"))?;
    WebauthnBuilder::new(rp_id, &url)
        .and_then(|b| b.rp_name("borg-cube").build())
        .map_err(|e| format!("{origin}: not usable for passkeys: {e}"))
}

/// A passkey as the TOML holds it.
pub fn encode_passkey(p: &Passkey) -> String {
    b64(&serde_json::to_vec(p).expect("serializable"))
}

pub fn decode_passkey(s: &str) -> Result<Passkey, String> {
    let bytes = unb64(s)?;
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

    const FLAG_UP: u8 = 0x01;
    const FLAG_UV: u8 = 0x04;
    const FLAG_AT: u8 = 0x40;

    #[derive(Clone)]
    pub struct Authenticator {
        pub key: SigningKey,
        pub id: Vec<u8>,
        pub count: u32,
    }

    fn enc_bytes(major: u8, b: &[u8]) -> Vec<u8> {
        let mut v = head(major, b.len() as u64);
        v.extend_from_slice(b);
        v
    }
    fn head(major: u8, n: u64) -> Vec<u8> {
        if n < 24 {
            vec![(major << 5) | n as u8]
        } else if n < 256 {
            vec![(major << 5) | 24, n as u8]
        } else {
            let mut v = vec![(major << 5) | 25];
            v.extend_from_slice(&(n as u16).to_be_bytes());
            v
        }
    }
    fn int(i: i64) -> Vec<u8> {
        if i >= 0 {
            head(0, i as u64)
        } else {
            head(1, (-1 - i) as u64)
        }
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

        pub fn cose(&self) -> Vec<u8> {
            let p = self.key.verifying_key().to_sec1_point(false);
            let b = p.as_bytes();
            let mut v = head(5, 5);
            v.extend(int(1));
            v.extend(int(2));
            v.extend(int(3));
            v.extend(int(-7));
            v.extend(int(-1));
            v.extend(int(1));
            v.extend(int(-2));
            v.extend(enc_bytes(2, &b[1..33]));
            v.extend(int(-3));
            v.extend(enc_bytes(2, &b[33..65]));
            v
        }

        fn client_data(kind: &str, challenge: &str, origin: &str) -> Vec<u8> {
            serde_json::json!({"type": kind, "challenge": challenge, "origin": origin})
                .to_string()
                .into_bytes()
        }

        /// navigator.credentials.create(): (clientDataJSON, attestationObject)
        pub fn create(&self, rp_id: &str, origin: &str, challenge: &str) -> (Vec<u8>, Vec<u8>) {
            let cd = Self::client_data("webauthn.create", challenge, origin);
            let mut ad = sha256(rp_id.as_bytes()).to_vec();
            ad.push(FLAG_UP | FLAG_UV | FLAG_AT);
            ad.extend_from_slice(&0u32.to_be_bytes());
            ad.extend_from_slice(&[0u8; 16]);
            ad.extend_from_slice(&(self.id.len() as u16).to_be_bytes());
            ad.extend_from_slice(&self.id);
            ad.extend(self.cose());
            let mut obj = head(5, 3);
            obj.extend(enc_bytes(3, b"fmt"));
            obj.extend(enc_bytes(3, b"none"));
            obj.extend(enc_bytes(3, b"attStmt"));
            obj.extend(head(5, 0));
            obj.extend(enc_bytes(3, b"authData"));
            obj.extend(enc_bytes(2, &ad));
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
            let mut ad = sha256(rp_id.as_bytes()).to_vec();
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
    fn base64url_round_trips() {
        for n in 0..40 {
            let data: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(unb64(&b64(&data)).unwrap(), data);
        }
        assert_eq!(b64(b"\xfb\xff"), "-_8");
        assert_eq!(unb64("-_8").unwrap(), b"\xfb\xff");
        assert!(unb64("a b").is_err());
    }

    #[test]
    fn counters() {
        assert!(check_counter(0, 0).is_ok());
        assert!(check_counter(4, 5).is_ok());
        assert!(check_counter(5, 5).is_err());
        assert!(check_counter(5, 0).is_err());
    }

    #[test]
    fn origins() {
        assert!(relying_party("https://backup.example.com", "backup.example.com").is_ok());
        assert!(relying_party("http://localhost:8484", "localhost").is_ok());
        assert!(relying_party("https://backup.example.com", "evil.example.com").is_err());
        assert!(decode_passkey("e30").is_err()); // "{}"
    }
}
