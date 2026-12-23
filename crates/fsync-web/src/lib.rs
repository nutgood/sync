//! The browser host for the same portable Sync engine used by the native client.
//! One worker owns device keys, the engine and the IndexedDB lock. Short-lived
//! helpers receive only derived scan material or a single download chunk key.
#![forbid(unsafe_code)]
#![cfg(target_arch = "wasm32")]

#[cfg(not(feature = "drive"))]
mod client;
#[cfg(feature = "drive")]
mod drive;
pub mod host;
mod scanner;
mod session;
#[cfg(feature = "sqlite")]
mod sql;
mod verify;
