//! Sync suite-1 cryptography (`docs/impl/decisions/crypto.md`).
//!
//! Composite ML-KEM-768 + ECDH P-384 KEM (draft-ietf-lamps-pq-composite-kem-24), composite
//! ML-DSA-65 + ECDSA P-384 signatures (RFC 10073), XChaCha20-Poly1305 and STREAM, BLAKE3
//! hash/MAC/KDF with the context registry, key wraps, the space key schedule, chunk, op,
//! live and session primitives, the FSMK1 master key, share links, invitations and safety
//! numbers. Pure Rust; builds for `wasm32-unknown-unknown`.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod error;
pub use error::CryptoError;

pub mod aead;
pub mod chunk;
pub mod ctx;
pub mod device;
pub mod hash;
pub mod ids;
pub mod invite;
pub mod kem;
pub mod link;
pub mod live;
pub mod master;
#[cfg(feature = "playground-meter")]
pub mod meter;
pub mod pad;
pub mod rng;
pub mod secret;
pub mod session;
pub mod sig;
pub mod space;
pub mod stream;
pub mod suite;
pub mod wrap;

mod p384util;

#[cfg(test)]
mod testvectors;
