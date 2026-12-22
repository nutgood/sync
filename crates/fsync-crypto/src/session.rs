//! Sessions, request MACs and realtime PROVE (crypto.md C-17; spec 12.1, 14.2; API
//! Sessions, Conventions, Realtime).

use crate::hash::{self, Hasher};
use crate::kem::KemCiphertext;
use crate::secret::{KemSharedSecret, SessionKey};
use crate::sig::{SigKeyPair, SigPublicKey, Signature};
use crate::{CryptoError, ctx};

/// The session proof transcript (C-17.1).
#[derive(Clone, Copy, Debug)]
pub struct SessionTranscript<'a> {
    /// The discovery document's `api` string, byte for byte.
    pub api: &'a str,
    /// Account.
    pub account_id: [u8; 32],
    /// Device.
    pub device_id: [u8; 16],
    /// The full `KemCiphertext` from `POST /v1/sessions`.
    pub kem_ciphertext: &'a KemCiphertext,
    /// Client nonce.
    pub client_nonce: [u8; 32],
    /// Server nonce.
    pub server_nonce: [u8; 32],
}

impl SessionTranscript<'_> {
    /// `B = u16_be(len(api)) ‖ api ‖ account_id ‖ device_id ‖ kem_ciphertext ‖ client_nonce
    /// ‖ server_nonce` (C-17.1). An `api` longer than 65535 bytes is a length error.
    pub fn body(&self) -> Result<Vec<u8>, CryptoError> {
        let len = u16::try_from(self.api.len()).map_err(|_| CryptoError::BadLength {
            what: "session api",
            got: self.api.len(),
        })?;
        let ct = self.kem_ciphertext.as_bytes();
        let mut b = Vec::with_capacity(2 + self.api.len() + 32 + 16 + ct.len() + 64);
        b.extend_from_slice(&len.to_be_bytes());
        b.extend_from_slice(self.api.as_bytes());
        b.extend_from_slice(&self.account_id);
        b.extend_from_slice(&self.device_id);
        b.extend_from_slice(ct);
        b.extend_from_slice(&self.client_nonce);
        b.extend_from_slice(&self.server_nonce);
        Ok(b)
    }
}

/// `sig = Sign(DSig, SESSION_SIG, B)` (C-17.1).
pub fn sign_session(dsig: &SigKeyPair, t: &SessionTranscript) -> Result<Signature, CryptoError> {
    dsig.sign(ctx::SESSION_SIG, &[&t.body()?])
}

/// Verifies a session proof signature with the server's own `api` value in `t` (C-17.1).
pub fn verify_session(
    dsig_pub: &SigPublicKey,
    t: &SessionTranscript,
    sig: &Signature,
) -> Result<(), CryptoError> {
    dsig_pub.verify(ctx::SESSION_SIG, &[&t.body()?], sig)
}

/// `K_sess = KDF(ss, SESSION_KEY, account_id ‖ device_id ‖ client_nonce ‖ server_nonce)`
/// (C-17.2).
pub fn session_key(
    ss: &KemSharedSecret,
    account_id: &[u8; 32],
    device_id: &[u8; 16],
    client_nonce: &[u8; 32],
    server_nonce: &[u8; 32],
) -> SessionKey {
    SessionKey::from_zeroizing(hash::kdf(
        ss.expose_secret(),
        ctx::SESSION_KEY,
        &[account_id, device_id, client_nonce, server_nonce],
    ))
}

/// `body_hash = BLAKE3(body)`, plain, no context (C-17.3, S-11).
pub fn body_hash(body: &[u8]) -> [u8; 32] {
    hash::plain_hash(body)
}

/// Streaming [`body_hash`] for streamed request bodies.
#[derive(Clone, Debug)]
pub struct BodyHasher(Hasher);

impl BodyHasher {
    /// Starts plain BLAKE3.
    pub fn new() -> Self {
        BodyHasher(Hasher::new_plain())
    }

    /// Absorbs more body bytes.
    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    /// The body hash.
    pub fn finalize(self) -> [u8; 32] {
        self.0.finalize()
    }
}

impl Default for BodyHasher {
    fn default() -> Self {
        Self::new()
    }
}

/// `u16_be(len(method)) ‖ method ‖ u32_be(len(target)) ‖ target ‖ body_hash ‖ u64_be(ts)`.
fn request_mac_input(
    method: &str,
    target: &str,
    body_hash: &[u8; 32],
    timestamp: u64,
) -> Result<Vec<u8>, CryptoError> {
    let mlen = u16::try_from(method.len()).map_err(|_| CryptoError::BadLength {
        what: "request method",
        got: method.len(),
    })?;
    let tlen = u32::try_from(target.len()).map_err(|_| CryptoError::BadLength {
        what: "request target",
        got: target.len(),
    })?;
    let mut m = Vec::with_capacity(2 + method.len() + 4 + target.len() + 40);
    m.extend_from_slice(&mlen.to_be_bytes());
    m.extend_from_slice(method.as_bytes());
    m.extend_from_slice(&tlen.to_be_bytes());
    m.extend_from_slice(target.as_bytes());
    m.extend_from_slice(body_hash);
    m.extend_from_slice(&timestamp.to_be_bytes());
    Ok(m)
}

impl SessionKey {
    /// `MAC(K_sess, REQUEST_MAC, m)` (C-17.3). The header value is its base64url (no pad).
    ///
    /// # Panics
    /// If `method` is longer than 65535 bytes or `target` longer than `u32::MAX` bytes; the
    /// client only sends standard methods and real request targets.
    pub fn request_mac(
        &self,
        method: &str,
        target: &str,
        body_hash: &[u8; 32],
        timestamp: u64,
    ) -> [u8; 32] {
        match request_mac_input(method, target, body_hash, timestamp) {
            Ok(m) => hash::mac(self.expose_secret(), ctx::REQUEST_MAC, &[&m]),
            Err(_) => panic!("request method or target too long for the request MAC (C-17.3)"),
        }
    }

    /// Constant-time check of a request MAC (C-17.3). Oversized method/target and a MAC that
    /// is not 32 bytes fail; a mismatch is [`CryptoError::BadMac`].
    pub fn verify_request_mac(
        &self,
        method: &str,
        target: &str,
        body_hash: &[u8; 32],
        timestamp: u64,
        mac: &[u8],
    ) -> Result<(), CryptoError> {
        let m = request_mac_input(method, target, body_hash, timestamp)?;
        let expect = hash::mac(self.expose_secret(), ctx::REQUEST_MAC, &[&m]);
        if hash::ct_eq(&expect, mac) {
            Ok(())
        } else {
            Err(CryptoError::BadMac)
        }
    }

    /// `Prove.mac = MAC(K_sess, CONNECT_MAC, client_nonce ‖ server_nonce)` (C-17.4).
    pub fn connect_mac(&self, client_nonce: &[u8; 32], server_nonce: &[u8; 32]) -> [u8; 32] {
        hash::mac(
            self.expose_secret(),
            ctx::CONNECT_MAC,
            &[client_nonce, server_nonce],
        )
    }

    /// Constant-time check of `Prove.mac` (C-17.4).
    pub fn verify_connect_mac(
        &self,
        client_nonce: &[u8; 32],
        server_nonce: &[u8; 32],
        mac: &[u8],
    ) -> Result<(), CryptoError> {
        if hash::ct_eq(&self.connect_mac(client_nonce, server_nonce), mac) {
            Ok(())
        } else {
            Err(CryptoError::BadMac)
        }
    }
}

/// Largest accepted `|now - timestamp|` for a request MAC, in seconds (C-17.3).
pub const MAX_CLOCK_SKEW_SECS: u64 = 60;

/// Parses `FSync-Timestamp`: decimal unix seconds, no sign, no leading zeros (C-17.3).
/// Returns `None` for any other form, so a timestamp has exactly one accepted spelling.
pub fn parse_timestamp(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.is_empty() || !b.iter().all(u8::is_ascii_digit) || (b.len() > 1 && b[0] == b'0') {
        return None;
    }
    s.parse().ok()
}

/// `|now - timestamp| <= 60` (C-17.3). The server rejects requests outside the window.
pub fn timestamp_in_window(now: u64, timestamp: u64) -> bool {
    now.abs_diff(timestamp) <= MAX_CLOCK_SKEW_SECS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kem::KemKeyPair;
    use crate::secret::KeySeed;

    /// crypto.md C-17.1/C-17.2 (spec 14.2): full handshake. The server encapsulates to DKem,
    /// the device decapsulates, signs the transcript; both derive the same K_sess.
    #[test]
    fn handshake() {
        let dkem = KemKeyPair::from_seed(&KeySeed::from_bytes([1; 32]));
        let dsig = crate::sig::tests::kp(2);
        let (ct, ss_server) = dkem.public_key().encapsulate().unwrap();
        let ss_client = dkem.decapsulate(&ct).unwrap();
        let t = SessionTranscript {
            api: "https://sync.example/api",
            account_id: [3; 32],
            device_id: [4; 16],
            kem_ciphertext: &ct,
            client_nonce: [5; 32],
            server_nonce: [6; 32],
        };
        let sig = sign_session(&dsig, &t).unwrap();
        verify_session(dsig.public_key(), &t, &sig).unwrap();
        // server with a different api string rejects (S-5)
        let t2 = SessionTranscript {
            api: "https://sync.example/api/",
            ..t
        };
        assert_eq!(
            verify_session(dsig.public_key(), &t2, &sig),
            Err(CryptoError::BadSignature)
        );
        let t3 = SessionTranscript {
            server_nonce: [7; 32],
            ..t
        };
        assert_eq!(
            verify_session(dsig.public_key(), &t3, &sig),
            Err(CryptoError::BadSignature)
        );
        let a = session_key(&ss_server, &[3; 32], &[4; 16], &[5; 32], &[6; 32]);
        let b = session_key(&ss_client, &[3; 32], &[4; 16], &[5; 32], &[6; 32]);
        assert!(a.ct_eq(&b));
        let c = session_key(&ss_client, &[3; 32], &[4; 16], &[5; 32], &[7; 32]);
        assert!(!a.ct_eq(&c));
    }

    /// crypto.md C-17.1: exact transcript layout.
    #[test]
    fn transcript_layout() {
        let dkem = KemKeyPair::from_seed(&KeySeed::from_bytes([1; 32]));
        let (ct, _) = dkem.public_key().encapsulate_derand(&[0; 32], &[0; 32]);
        let t = SessionTranscript {
            api: "ab",
            account_id: [3; 32],
            device_id: [4; 16],
            kem_ciphertext: &ct,
            client_nonce: [5; 32],
            server_nonce: [6; 32],
        };
        let b = t.body().unwrap();
        assert_eq!(&b[..4], &[0, 2, b'a', b'b']);
        assert_eq!(b.len(), 2 + 2 + 32 + 16 + 1186 + 64);
        assert_eq!(&b[4 + 48..4 + 48 + 1186], ct.as_bytes());
        let long = "x".repeat(65536);
        let t = SessionTranscript { api: &long, ..t };
        assert!(matches!(t.body(), Err(CryptoError::BadLength { .. })));
    }

    /// crypto.md C-17.3 (API Conventions FSync-MAC): exact input; any changed component
    /// fails; constant-time verify; empty body hash = BLAKE3("").
    #[test]
    fn request_mac() {
        let k = SessionKey::from_bytes([8; 32]);
        let bh = body_hash(b"");
        assert_eq!(bh, *blake3::hash(b"").as_bytes());
        let m = k.request_mac("PUT", "/v1/spaces/x?y=1", &bh, 1_700_000_000);
        let mut input = vec![0, 3];
        input.extend_from_slice(b"PUT");
        input.extend_from_slice(&16u32.to_be_bytes());
        input.extend_from_slice(b"/v1/spaces/x?y=1");
        input.extend_from_slice(&bh);
        input.extend_from_slice(&1_700_000_000u64.to_be_bytes());
        assert_eq!(m, hash::mac(&[8; 32], ctx::REQUEST_MAC, &[&input]));
        k.verify_request_mac("PUT", "/v1/spaces/x?y=1", &bh, 1_700_000_000, &m)
            .unwrap();
        for (meth, tgt, ts) in [
            ("GET", "/v1/spaces/x?y=1", 1_700_000_000u64),
            ("PUT", "/v1/spaces/x?y=2", 1_700_000_000),
            ("PUT", "/v1/spaces/x%3Fy=1", 1_700_000_000),
            ("PUT", "/v1/spaces/x?y=1", 1_700_000_001),
        ] {
            assert_eq!(
                k.verify_request_mac(meth, tgt, &bh, ts, &m),
                Err(CryptoError::BadMac)
            );
        }
        assert_eq!(
            k.verify_request_mac(
                "PUT",
                "/v1/spaces/x?y=1",
                &body_hash(b"x"),
                1_700_000_000,
                &m
            ),
            Err(CryptoError::BadMac)
        );
        assert_eq!(
            k.verify_request_mac("PUT", "/v1/spaces/x?y=1", &bh, 1_700_000_000, &m[..31]),
            Err(CryptoError::BadMac)
        );
        assert_eq!(
            SessionKey::from_bytes([9; 32]).verify_request_mac(
                "PUT",
                "/v1/spaces/x?y=1",
                &bh,
                1_700_000_000,
                &m
            ),
            Err(CryptoError::BadMac)
        );
        // length prefixes make (method, target) injective
        let a = k.request_mac("PU", "T/x", &bh, 1);
        let b = k.request_mac("PUT", "/x", &bh, 1);
        assert_ne!(a, b);
        let long = "M".repeat(70_000);
        assert!(matches!(
            k.verify_request_mac(&long, "/", &bh, 1, &m),
            Err(CryptoError::BadLength { .. })
        ));
        let mut bh2 = BodyHasher::new();
        bh2.update(b"he");
        bh2.update(b"llo");
        assert_eq!(bh2.finalize(), body_hash(b"hello"));
    }

    /// crypto.md C-17.4 (spec 12.1, S-4): PROVE MAC.
    #[test]
    fn connect_mac() {
        let k = SessionKey::from_bytes([8; 32]);
        let m = k.connect_mac(&[1; 32], &[2; 32]);
        assert_eq!(
            m,
            hash::mac(&[8; 32], ctx::CONNECT_MAC, &[&[1u8; 32], &[2u8; 32]])
        );
        k.verify_connect_mac(&[1; 32], &[2; 32], &m).unwrap();
        assert_eq!(
            k.verify_connect_mac(&[2; 32], &[1; 32], &m),
            Err(CryptoError::BadMac)
        );
        assert_eq!(
            k.verify_connect_mac(&[1; 32], &[2; 32], &[]),
            Err(CryptoError::BadMac)
        );
    }

    /// crypto.md C-17.3: timestamp header form and the ±60 s window.
    #[test]
    fn timestamps() {
        assert_eq!(parse_timestamp("1765000000"), Some(1_765_000_000));
        assert_eq!(parse_timestamp("0"), Some(0));
        for bad in [
            "",
            "+1",
            "-1",
            "01",
            " 1",
            "1 ",
            "1.0",
            "0x10",
            "99999999999999999999",
        ] {
            assert_eq!(parse_timestamp(bad), None, "{bad:?}");
        }
        assert!(timestamp_in_window(1000, 1060));
        assert!(timestamp_in_window(1060, 1000));
        assert!(!timestamp_in_window(1000, 1061));
        assert!(!timestamp_in_window(1061, 1000));
        assert!(timestamp_in_window(0, 0));
    }
}
