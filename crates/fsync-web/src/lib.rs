//! The browser host for the same portable Sync engine used by the native client.
//! One worker owns device keys, the engine and the IndexedDB lock. Short-lived
//! helpers receive only the derived scanning material needed for an upload.
#![forbid(unsafe_code)]
#![cfg(target_arch = "wasm32")]

mod drive;
mod host;
mod scanner;
