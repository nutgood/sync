//! Sync protocol structures (`docs/impl/decisions/encoding.md`).
//!
//! A hand-written deterministic CBOR codec (FS-CBOR, E-2) that rejects every non-canonical
//! input; every signed, hashed or encrypted protocol structure with its exact bytes; IDs;
//! error codes and the problem document; the JSON API types; and the verification state
//! machines shared by server and client (E-21): [`chain::state::AccountState`],
//! [`keyring::state::KeyringState`], [`log::verify_batch_static`] and
//! [`plain::server_view`]. Portable: builds for `wasm32-unknown-unknown`, no I/O, no clock.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod macros;

pub mod api;
pub mod auth;
pub mod chain;
pub mod codec;
pub mod error;
pub mod filesystem;
#[doc(hidden)]
pub mod fuzz;
pub mod ids;
pub mod invite;
pub mod json;
pub mod keyring;
pub mod live;
pub mod log;
pub mod native;
pub mod op;
pub mod pin;
pub mod plain;
pub mod realtime;
pub mod references;
pub mod storage;

/// Alias of [`codec`] (client.md names it `fsync_proto::cbor`).
pub use codec as cbor;
pub use codec::{Bytes, Decode, DecodeError, Encode, from_slice};
pub use error::{ErrorCode, Problem};
pub use keyring::Confidentiality;

#[cfg(test)]
mod adversarial;
#[cfg(test)]
mod testutil;
#[cfg(test)]
mod testvectors;
