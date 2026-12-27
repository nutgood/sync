//! E2E scenarios (client.md C-20.3) and tamper tests (C-20.4): a real in-process server
//! and real native clients. Each test runs on a current-thread runtime inside a
//! `LocalSet` with every client's `run()` spawned via `spawn_local`.

mod accounts;
mod checkpoints;
mod compact;
mod document_grants;
mod documents;
mod live;
mod machines;
mod membership;
mod pins;
mod realtime;
mod references;
mod sharing;
mod spaces;
mod sqlite;
mod storage;
mod streams;
mod tamper;
mod typed_metadata;
mod util;
mod versions;
mod views;
