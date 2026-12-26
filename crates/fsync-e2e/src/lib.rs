//! End-to-end tests of the Sync reference implementation (client.md C-20): a real
//! in-process `fsync-server` on an ephemeral port and real native clients
//! (`fsync-client` over `fsync-client-native`'s transport and file store).
//!
//! - [`env`]: the harness (C-20.1): [`env::TestEnv`], [`env::TestDevice`], the shared
//!   [`env::TestClock`].
//! - [`net`]: the tampering transport wrapper (C-20.2).
//! - [`calls`]: the 40 calls of the API reference and path templates (C-20.5).
//! - [`coverage`]: which scenario covers which call (C-20.5).
//!
//! The scenarios themselves (C-20.3, C-20.4) are the integration tests in `tests/e2e`.
#![forbid(unsafe_code)]
#![allow(async_fn_in_trait)]
#![warn(missing_docs)]

pub mod calls;
pub mod coverage;
pub mod env;
pub mod net;

pub use env::{
    DeviceOpts, Person, StoppedDevice, TestClock, TestDevice, TestEnv, eventually, run_local,
};
pub use net::{Action, Matcher, Pre, TamperHandle, TamperTransport, Traffic};
