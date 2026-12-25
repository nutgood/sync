//! Domain logic: every state change, each inside one `run_write` (server.md S-1.2, S-9).

pub mod accounts;
pub mod commit;
pub mod home;
pub mod invites;
pub mod keyring;
pub mod manifests;
pub(crate) mod objects;
pub(crate) mod plaintext;
pub mod quota;
pub mod references;
pub mod refs;
pub mod retention;
pub mod spaces;
pub mod state;
pub mod truncation;
pub mod usage;
