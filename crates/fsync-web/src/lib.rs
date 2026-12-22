//! The browser host for the same portable Sync engine used by the native client.
//! One dedicated worker owns the engine, the IndexedDB lock and all secret state.
#![forbid(unsafe_code)]
#![cfg(target_arch = "wasm32")]

mod drive;
mod host;
