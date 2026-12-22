//! Session proof, request MAC and connect MAC (E-13.3, E-14.3, E-14.4): forwarders to
//! `fsync_crypto::session`, which is normative byte for byte (crypto.md C-17).
//! Manifest-grant signing input (E-14.6) lives here too.

use fsync_crypto::CryptoError;
use fsync_crypto::secret::SessionKey;
use fsync_crypto::session::{self, SessionTranscript};
use fsync_crypto::sig::{SigKeyPair, SigPublicKey, Signature};

use crate::api::{AppManifest, GrantSigned};
use crate::codec::Encode;
use crate::json::{b64_decode, b64_encode};

/// `FSync-MAC` value (C-17.3).
pub fn request_mac(
    k: &SessionKey,
    method: &str,
    target: &str,
    body_hash: &[u8; 32],
    ts: u64,
) -> [u8; 32] {
    k.request_mac(method, target, body_hash, ts)
}

/// `FSync-MAC` header value: base64url of [`request_mac`].
pub fn request_mac_header(
    k: &SessionKey,
    method: &str,
    target: &str,
    body_hash: &[u8; 32],
    ts: u64,
) -> String {
    b64_encode(&request_mac(k, method, target, body_hash, ts))
}

/// Constant-time check of a request MAC (C-17.3).
pub fn verify_request_mac(
    k: &SessionKey,
    method: &str,
    target: &str,
    body_hash: &[u8; 32],
    ts: u64,
    mac: &[u8],
) -> Result<(), CryptoError> {
    k.verify_request_mac(method, target, body_hash, ts, mac)
}

/// Checks a `FSync-MAC` header value (strict B64, C-17.3).
pub fn verify_request_mac_header(
    k: &SessionKey,
    method: &str,
    target: &str,
    body_hash: &[u8; 32],
    ts: u64,
    header: &str,
) -> Result<(), CryptoError> {
    let mac = b64_decode(header).ok_or(CryptoError::BadMac)?;
    verify_request_mac(k, method, target, body_hash, ts, &mac)
}

/// `Prove.mac` (C-17.4).
pub fn connect_mac(k: &SessionKey, client_nonce: &[u8; 32], server_nonce: &[u8; 32]) -> [u8; 32] {
    k.connect_mac(client_nonce, server_nonce)
}

/// Constant-time check of `Prove.mac` (C-17.4).
pub fn verify_connect_mac(
    k: &SessionKey,
    client_nonce: &[u8; 32],
    server_nonce: &[u8; 32],
    mac: &[u8],
) -> Result<(), CryptoError> {
    k.verify_connect_mac(client_nonce, server_nonce, mac)
}

/// Session proof signature (C-17.1).
pub fn sign_session(dsig: &SigKeyPair, t: &SessionTranscript) -> Result<Signature, CryptoError> {
    session::sign_session(dsig, t)
}

/// Verifies a session proof signature (C-17.1).
pub fn verify_session(
    dsig_pub: &SigPublicKey,
    t: &SessionTranscript,
    sig: &Signature,
) -> Result<(), CryptoError> {
    session::verify_session(dsig_pub, t, sig)
}

/// `cbor(GrantSigned)` of a manifest (E-14.6), the body signed after the context
/// `fsync manifest grant v1`. `None` if the manifest has no grant or its quota does not
/// parse.
pub fn grant_sig_input(m: &AppManifest) -> Option<Vec<u8>> {
    GrantSigned::from_manifest(m).map(|g| g.to_cbor())
}
