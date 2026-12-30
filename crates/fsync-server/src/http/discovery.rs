//! Discovery (API Discovery; server.md S-10.1, S-7.11).
//!
//! `GET /.well-known/fsync.json`, with the alias `/.well-known/fsync` (SI-2).

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderValue, header};
use axum::response::Response;
use axum::routing::get;
use fsync_proto::api::{InstanceDocument, Limits, SuiteInfo};

use crate::state::AppState;

/// Largest batch (spec 6.3).
pub const MAX_BATCH_BYTES: u64 = 1_048_576;
/// `2 + Padmé(4 + 4 MiB) + 66 × 16` (S-10.1).
pub const MAX_CHUNK_BYTES: u64 = 4_326_434;
pub const MAX_MANIFEST_BYTES: u64 = 4_194_304;
pub const EDGE_SLICE: u64 = 5000;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/.well-known/fsync.json", get(document))
        .route("/.well-known/fsync", get(document))
}

/// The instance document of this server.
pub fn instance_document(st: &AppState) -> InstanceDocument {
    let issuers: Vec<String> = st
        .cfg
        .oidc
        .issuers
        .iter()
        .map(|i| i.issuer.clone())
        .collect();
    #[cfg(not(target_arch = "wasm32"))]
    let mut issuers = issuers;
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(d) = st.dev_issuer.as_ref().filter(|_| st.cfg.oidc.dev_issuer) {
        issuers.push(d.issuer().to_string());
    }
    InstanceDocument {
        spaces: (st.cfg.spaces != Default::default()).then_some(st.cfg.spaces),
        versions: vec!["1".into()],
        api: st.cfg.public_url.clone(),
        realtime: format!("{}/v1/realtime", st.cfg.public_url),
        profile: "single-node".into(),
        issuers,
        suites: vec![SuiteInfo {
            id: 1,
            name: "p384-mlkem768-mldsa65".into(),
        }],
        regions: vec!["default".into()],
        limits: Limits {
            max_batch_bytes: MAX_BATCH_BYTES,
            max_chunk_bytes: MAX_CHUNK_BYTES,
            max_manifest_bytes: MAX_MANIFEST_BYTES,
            edge_slice: EDGE_SLICE,
            edge_batch: Some(fsync_proto::api::EDGE_BATCH),
            commit_bytes: Some(fsync_proto::api::COMMIT_BYTES),
            read_batch: Some(fsync_proto::api::READ_BATCH),
            shared_refs: st
                .cfg
                .shared_refs
                .then_some(fsync_proto::references::VERSION),
            shared_ref_grants: st
                .cfg
                .shared_ref_grants
                .then_some(fsync_proto::references::VERSION),
            shared_ref_batch: st
                .cfg
                .shared_refs
                .then_some(fsync_proto::references::MAX_IMPORT_ROWS),
            shared_ref_pages: st
                .cfg
                .shared_ref_grants
                .then_some(fsync_proto::references::VERSION),
            // The first readers compare this field with exactly 2.
            shared_ref_additions: st
                .cfg
                .shared_ref_grants
                .then_some(fsync_proto::references::FollowWithReferences::ADDITIONS),
            shared_ref_preparing: st
                .cfg
                .shared_ref_grants
                .then_some(fsync_proto::references::FollowWithReferences::PREPARING),
            shared_ref_query: st
                .cfg
                .shared_refs
                .then_some(fsync_proto::references::VERSION),
            min_pack_bytes: 0,
        },
        metering_keys: st.metering.public_keys(),
    }
}

async fn document(State(st): State<AppState>, _ip: crate::auth::PublicIp) -> Response {
    let mut r = super::json(&instance_document(&st));
    r.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-age=300"),
    );
    r
}
