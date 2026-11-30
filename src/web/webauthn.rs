//! Just enough WebAuthn for passkey login (PLAN.md "Auth"): registration
//! with "none" attestation, and assertions signed with ES256 (P-256) or
//! Ed25519. The public half is stored in the TOML as the authenticator's
//! COSE key, base64url-encoded.

use sha2::{Digest, Sha256};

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

// ---------------------------------------------------------------- CBOR

/// The parts of CBOR that attestation objects and COSE keys use.
#[derive(Debug, Clone, PartialEq)]
pub enum Cbor {
    Int(i128),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Cbor>),
    Map(Vec<(Cbor, Cbor)>),
    Bool(bool),
    Null,
}

impl Cbor {
    pub fn get(&self, key: &Cbor) -> Option<&Cbor> {
        match self {
            Cbor::Map(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn get_int(&self, k: i128) -> Option<&Cbor> {
        self.get(&Cbor::Int(k))
    }
    fn get_text(&self, k: &str) -> Option<&Cbor> {
        self.get(&Cbor::Text(k.into()))
    }
    fn int(&self) -> Option<i128> {
        match self {
            Cbor::Int(i) => Some(*i),
            _ => None,
        }
    }
    fn bytes(&self) -> Option<&[u8]> {
        match self {
            Cbor::Bytes(b) => Some(b),
            _ => None,
        }
    }
}

/// Decode one item; returns it and the number of bytes it took.
pub fn cbor(data: &[u8]) -> Result<(Cbor, usize), String> {
    decode(data, 0, 0)
}

fn decode(d: &[u8], pos: usize, depth: usize) -> Result<(Cbor, usize), String> {
    if depth > 16 {
        return Err("CBOR nested too deeply".into());
    }
    let err = || "truncated CBOR".to_string();
    let first = *d.get(pos).ok_or_else(err)?;
    let major = first >> 5;
    let info = first & 31;
    let mut p = pos + 1;
    let arg: u64 = match info {
        0..=23 => u64::from(info),
        24..=27 => {
            let n = 1usize << (info - 24);
            let b = d.get(p..p + n).ok_or_else(err)?;
            p += n;
            b.iter().fold(0u64, |a, x| (a << 8) | u64::from(*x))
        }
        _ => return Err("unsupported CBOR (indefinite length)".into()),
    };
    let len = |a: u64| usize::try_from(a).map_err(|_| "CBOR length too large".to_string());
    let v = match major {
        0 => Cbor::Int(i128::from(arg)),
        1 => Cbor::Int(-1 - i128::from(arg)),
        2 | 3 => {
            let n = len(arg)?;
            let b = d
                .get(p..p.checked_add(n).ok_or_else(err)?)
                .ok_or_else(err)?;
            p += n;
            if major == 2 {
                Cbor::Bytes(b.to_vec())
            } else {
                Cbor::Text(String::from_utf8(b.to_vec()).map_err(|_| "bad CBOR text")?)
            }
        }
        4 => {
            let n = len(arg)?;
            let mut items = Vec::new();
            for _ in 0..n {
                let (v, used) = decode(d, p, depth + 1)?;
                p += used;
                items.push(v);
            }
            Cbor::Array(items)
        }
        5 => {
            let n = len(arg)?;
            let mut items = Vec::new();
            for _ in 0..n {
                let (k, used) = decode(d, p, depth + 1)?;
                p += used;
                let (v, used) = decode(d, p, depth + 1)?;
                p += used;
                items.push((k, v));
            }
            Cbor::Map(items)
        }
        7 => match info {
            20 => Cbor::Bool(false),
            21 => Cbor::Bool(true),
            22 => Cbor::Null,
            _ => return Err("unsupported CBOR simple value".into()),
        },
        _ => return Err("unsupported CBOR (tag)".into()),
    };
    Ok((v, p - pos))
}

// ---------------------------------------------------------------- keys

#[derive(Debug, Clone, PartialEq)]
pub enum PublicKey {
    Es256 { sec1: Vec<u8> },
    Ed25519 { key: [u8; 32] },
}

/// A COSE_Key: EC2 P-256 with ES256, or OKP Ed25519 with EdDSA.
pub fn cose_key(bytes: &[u8]) -> Result<PublicKey, String> {
    let (k, _) = cbor(bytes)?;
    let kty = k.get_int(1).and_then(Cbor::int);
    let alg = k.get_int(3).and_then(Cbor::int);
    let crv = k.get_int(-1).and_then(Cbor::int);
    let x = k.get_int(-2).and_then(Cbor::bytes);
    match (kty, alg, crv) {
        (Some(2), Some(-7), Some(1)) => {
            let (Some(x), Some(y)) = (x, k.get_int(-3).and_then(Cbor::bytes)) else {
                return Err("EC2 key without x/y".into());
            };
            if x.len() != 32 || y.len() != 32 {
                return Err("EC2 key with bad coordinates".into());
            }
            let mut sec1 = vec![4u8];
            sec1.extend_from_slice(x);
            sec1.extend_from_slice(y);
            p256::ecdsa::VerifyingKey::from_sec1_bytes(&sec1).map_err(|_| "not a P-256 point")?;
            Ok(PublicKey::Es256 { sec1 })
        }
        (Some(1), Some(-8), Some(6)) => {
            let key: [u8; 32] = x
                .and_then(|x| x.try_into().ok())
                .ok_or("Ed25519 key with bad length")?;
            ed25519_dalek::VerifyingKey::from_bytes(&key).map_err(|_| "bad Ed25519 key")?;
            Ok(PublicKey::Ed25519 { key })
        }
        _ => Err(format!(
            "unsupported key type (kty {kty:?}, alg {alg:?}): use a passkey with ES256 or Ed25519"
        )),
    }
}

fn verify_sig(key: &PublicKey, msg: &[u8], sig: &[u8]) -> Result<(), String> {
    match key {
        PublicKey::Es256 { sec1 } => {
            use p256::ecdsa::signature::Verifier;
            let vk = p256::ecdsa::VerifyingKey::from_sec1_bytes(sec1).map_err(|_| "bad key")?;
            let s = p256::ecdsa::Signature::from_der(sig).map_err(|_| "bad signature encoding")?;
            vk.verify(msg, &s)
                .map_err(|_| "signature does not verify".into())
        }
        PublicKey::Ed25519 { key } => {
            let vk = ed25519_dalek::VerifyingKey::from_bytes(key).map_err(|_| "bad key")?;
            let s: [u8; 64] = sig.try_into().map_err(|_| "bad signature length")?;
            vk.verify_strict(msg, &ed25519_dalek::Signature::from_bytes(&s))
                .map_err(|_| "signature does not verify".into())
        }
    }
}

// ---------------------------------------------------------------- ceremonies

const FLAG_UP: u8 = 0x01;
const FLAG_AT: u8 = 0x40;

pub struct AuthData {
    pub rp_id_hash: [u8; 32],
    pub flags: u8,
    pub sign_count: u32,
    /// Registration only: credential id and COSE key bytes.
    pub credential: Option<(Vec<u8>, Vec<u8>)>,
}

pub fn auth_data(d: &[u8]) -> Result<AuthData, String> {
    if d.len() < 37 {
        return Err("authenticator data too short".into());
    }
    let rp_id_hash: [u8; 32] = d[..32].try_into().expect("32 bytes");
    let flags = d[32];
    let sign_count = u32::from_be_bytes(d[33..37].try_into().expect("4 bytes"));
    let credential = if flags & FLAG_AT != 0 {
        // aaguid (16), credential id length (2), id, COSE key
        let rest = &d[37..];
        if rest.len() < 18 {
            return Err("attested credential data too short".into());
        }
        let n = usize::from(u16::from_be_bytes([rest[16], rest[17]]));
        let id = rest
            .get(18..18 + n)
            .ok_or("credential id truncated")?
            .to_vec();
        let key_bytes = &rest[18 + n..];
        let (_, used) = cbor(key_bytes)?;
        Some((id, key_bytes[..used].to_vec()))
    } else {
        None
    };
    Ok(AuthData {
        rp_id_hash,
        flags,
        sign_count,
        credential,
    })
}

/// What the server expects of a ceremony.
pub struct Expect<'a> {
    /// "webauthn.create" or "webauthn.get".
    pub kind: &'a str,
    pub origin: &'a str,
    pub rp_id: &'a str,
}

/// Check clientDataJSON; returns the challenge it carries (base64url), for
/// the caller to match against one it issued.
pub fn client_data(json: &[u8], e: &Expect) -> Result<String, String> {
    #[derive(serde::Deserialize)]
    struct C {
        #[serde(rename = "type")]
        kind: String,
        challenge: String,
        origin: String,
        #[serde(rename = "crossOrigin", default)]
        cross_origin: bool,
    }
    let c: C = serde_json::from_slice(json).map_err(|_| "bad clientDataJSON")?;
    if c.kind != e.kind {
        return Err(format!("expected {}, got {}", e.kind, c.kind));
    }
    if c.origin != e.origin {
        return Err(format!("origin {} is not {}", c.origin, e.origin));
    }
    if c.cross_origin {
        return Err("cross-origin ceremony".into());
    }
    Ok(c.challenge)
}

fn check_rp(a: &AuthData, e: &Expect) -> Result<(), String> {
    if a.rp_id_hash != sha256(e.rp_id.as_bytes()) {
        return Err("the passkey is for another site".into());
    }
    if a.flags & FLAG_UP == 0 {
        return Err("user presence not confirmed".into());
    }
    Ok(())
}

pub struct Registered {
    pub credential_id: String,
    pub public_key: String,
}

/// Registration: check the attestation object (fmt is not verified; we
/// ask for "none") and pull out the credential.
pub fn register(attestation_object: &[u8], e: &Expect) -> Result<Registered, String> {
    let (obj, _) = cbor(attestation_object)?;
    let ad = obj
        .get_text("authData")
        .and_then(Cbor::bytes)
        .ok_or("attestation without authData")?;
    let a = auth_data(ad)?;
    check_rp(&a, e)?;
    let (id, key) = a.credential.ok_or("no credential in the attestation")?;
    cose_key(&key)?;
    Ok(Registered {
        credential_id: b64(&id),
        public_key: b64(&key),
    })
}

/// Login: verify an assertion against a stored COSE key. Returns the new
/// signature counter.
pub fn assert(
    public_key_b64: &str,
    authenticator_data: &[u8],
    client_data_json: &[u8],
    signature: &[u8],
    stored_count: u32,
    e: &Expect,
) -> Result<u32, String> {
    let key = cose_key(&unb64(public_key_b64)?)?;
    let a = auth_data(authenticator_data)?;
    check_rp(&a, e)?;
    let mut msg = authenticator_data.to_vec();
    msg.extend_from_slice(&sha256(client_data_json));
    verify_sig(&key, &msg, signature)?;
    // Synced passkeys always say 0; a hardware key's counter must grow.
    if a.sign_count != 0 && a.sign_count <= stored_count {
        return Err("signature counter went backwards: possibly a cloned key".into());
    }
    Ok(a.sign_count)
}

#[cfg(test)]
pub mod soft {
    //! A software authenticator for tests (ES256).
    use super::*;
    use p256::ecdsa::{SigningKey, signature::Signer};

    pub struct Authenticator {
        key: SigningKey,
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
            ad.push(FLAG_UP | 0x04 | FLAG_AT);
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
            ad.push(FLAG_UP | 0x04);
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

    const RP: &str = "backup.example.com";
    const ORIGIN: &str = "https://backup.example.com";

    fn expect(kind: &str) -> Expect<'_> {
        Expect {
            kind,
            origin: ORIGIN,
            rp_id: RP,
        }
    }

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
    fn register_then_login() {
        let mut auth = soft::Authenticator::new();
        let (cd, obj) = auth.create(RP, ORIGIN, "chal1");
        assert_eq!(
            client_data(&cd, &expect("webauthn.create")).unwrap(),
            "chal1"
        );
        let reg = register(&obj, &expect("webauthn.create")).unwrap();
        assert_eq!(reg.credential_id, b64(&auth.id));

        let (cd, ad, sig) = auth.get(RP, ORIGIN, "chal2");
        assert_eq!(client_data(&cd, &expect("webauthn.get")).unwrap(), "chal2");
        let n = assert(&reg.public_key, &ad, &cd, &sig, 0, &expect("webauthn.get")).unwrap();
        assert_eq!(n, 1);

        // replayed (counter not larger)
        assert!(assert(&reg.public_key, &ad, &cd, &sig, 1, &expect("webauthn.get")).is_err());
        // tampered client data
        let mut bad = cd.clone();
        bad[5] ^= 1;
        assert!(assert(&reg.public_key, &ad, &bad, &sig, 0, &expect("webauthn.get")).is_err());
        // another site's passkey
        let (cd, ad, sig) = auth.get("evil.example.com", ORIGIN, "c");
        assert!(
            assert(&reg.public_key, &ad, &cd, &sig, 0, &expect("webauthn.get"))
                .unwrap_err()
                .contains("another site")
        );
        // another key
        let other = soft::Authenticator::new();
        let (cd, ad, sig) = auth.get(RP, ORIGIN, "c");
        assert!(
            assert(
                &b64(&other.cose()),
                &ad,
                &cd,
                &sig,
                0,
                &expect("webauthn.get")
            )
            .is_err()
        );
    }

    #[test]
    fn client_data_checks() {
        let cd = br#"{"type":"webauthn.get","challenge":"c","origin":"https://evil.example.com"}"#;
        assert!(
            client_data(cd, &expect("webauthn.get"))
                .unwrap_err()
                .contains("origin")
        );
        let cd =
            br#"{"type":"webauthn.create","challenge":"c","origin":"https://backup.example.com"}"#;
        assert!(client_data(cd, &expect("webauthn.get")).is_err());
    }

    #[test]
    fn cbor_rejects_garbage() {
        assert!(cbor(&[0x5f]).is_err()); // indefinite bytes
        assert!(cbor(&[0x58, 10, 1, 2]).is_err()); // truncated
        assert!(cose_key(&[0xa0]).is_err()); // empty map
    }
}
