//! A native tree is another Sync replica. All writes use the public routes,
//! including normal authentication, membership, integrity and quota checks.
//! Dispatch inside the process so that a public ingress is never required.
use super::*;
use axum::{
    Router,
    body::{self, Body},
    http::Request,
};
use fsync_client::{
    Host, HttpRequest, HttpResponse, LocalStore, MemoryStore, RealtimeConnection, Sync, SyncConfig,
    Transport, TransportError, store::table,
};
use fsync_client_native::FileStore;

struct LocalClock(AppState);

impl fsync_client::Clock for LocalClock {
    fn now_unix_ms(&self) -> u64 {
        self.0.now_ms().max(0) as u64
    }
    async fn sleep_ms(&self, ms: u64) {
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
    }
}
use tower::ServiceExt;

struct Local {
    lease: Option<work::Lease>,
    origin: String,
    api: Router,
}

impl Transport for Local {
    type Realtime = Disabled;

    async fn connect_realtime(&self, _: &str) -> Result<Disabled, TransportError> {
        Err(TransportError::Unsupported)
    }

    async fn http(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        if req.method.as_str() != "GET"
            && let Some(lease) = &self.lease
        {
            lease
                .fence()
                .await
                .map_err(|_| TransportError::Unsupported)?;
        }
        let path = req
            .url
            .strip_prefix(&self.origin)
            .filter(|p| {
                p.starts_with("/v1/")
                    || matches!(*p, "/.well-known/fsync.json" | "/.well-known/fsync")
            })
            .ok_or(TransportError::Unsupported)?;
        let mut builder = Request::builder().method(req.method.as_str()).uri(path);
        for (key, value) in req.headers {
            builder = builder.header(key, value);
        }
        let request = builder
            .body(Body::from(req.body))
            .map_err(|_| TransportError::Unsupported)?;
        let response = tokio::time::timeout(
            std::time::Duration::from_millis(req.timeout_ms),
            self.api.clone().oneshot(request),
        )
        .await
        .map_err(|_| TransportError::Timeout)?
        .expect("infallible API");
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
            .collect();
        // Each SDK request is a bounded log page, checkpoint or object batch.
        let body = body::to_bytes(response.into_body(), 128 * 1024 * 1024)
            .await
            .map_err(|_| TransportError::Broken("invalid local response".into()))?
            .to_vec();
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

struct Disabled;
impl RealtimeConnection for Disabled {
    async fn send(&self, _: Vec<u8>) -> Result<(), TransportError> {
        Err(TransportError::Unsupported)
    }
    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(None)
    }
    async fn close(&self) {}
}

/// The service's private bootstrap lives with the authoritative metadata.
/// Standbys can rebuild a replica without relying on the previous host's disk.
#[derive(Serialize, Deserialize)]
pub(super) struct Identity {
    pub writer: AccountId,
    #[serde(with = "serde_bytes")]
    pub registration: Vec<u8>,
    rows: Vec<Row>,
}

#[derive(Serialize, Deserialize)]
struct Row {
    table: u8,
    #[serde(with = "serde_bytes")]
    key: Vec<u8>,
    #[serde(with = "serde_bytes")]
    value: Vec<u8>,
}

async fn open(
    st: &AppState,
    space: Space,
    ns: &str,
    store: impl LocalStore + 'static,
    lease: Option<work::Lease>,
) -> Result<Sync, fsync_client::Error> {
    let origin = st.cfg.public_url.trim_end_matches('/').to_owned();
    let mut cfg = SyncConfig::new(
        &origin,
        ns,
        "org.fsync.native.v1",
        format!("Native files · {}", SpaceId(space)),
    );
    cfg.allow_http = origin.starts_with("http://");
    // A native writer is colocated with the authoritative immutable store.
    // It needs a durable outbox, but a separate download cache would write
    // every exported file twice and consume up to 1 GiB per active space.
    cfg.policy.cache_limit_bytes = 0;
    let transport = Local {
        lease: lease.clone(),
        origin,
        api: crate::http::router(st.clone()),
    };
    let mut host = Host::new(transport, store, LocalClock(st.clone()));
    if let Some(lease) = lease {
        // Recheck the exact charge after deduplication, before the
        // first group. A small edit to a large file can still fit.
        host = host.with_upload_preflight(move |id, bytes| {
            let lease = lease.clone();
            async move {
                if id.0 != lease.space {
                    return Err(ApiError::unavailable().into_problem());
                }
                if bytes < reconcile::CHECK_QUOTA_FROM {
                    return Ok(());
                }
                lease.check_import(bytes).await.map_err(|why| {
                    match why {
                        tree::Failure::Quota => {
                            ApiError::new(fsync_proto::ErrorCode::QuotaExceeded)
                        }
                        _ => ApiError::unavailable(),
                    }
                    .into_problem()
                })
            }
        });
    }
    Sync::open(cfg, host).await
}

pub(super) async fn generate(
    st: AppState,
    space: Space,
    ns: String,
    owner: Account,
) -> ApiResult<Identity> {
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(async move {
            let store = MemoryStore::new();
            let sync = open(&st, space, &ns, store.clone(), None)
                .await
                .map_err(|_| ApiError::internal("cannot open native replica"))?;
            let request = sync
                .prepare_machine(AccountId(owner))
                .await
                .map_err(|_| ApiError::internal("cannot prepare native identity"))?;
            let mut rows = Vec::new();
            for table in [table::META, table::SECRETS, table::CHAIN, table::CHAIN_PIN] {
                let entries = store
                    .scan(table, &[], None, 64)
                    .await
                    .map_err(|_| ApiError::internal("cannot prepare native replica"))?;
                if entries.len() == 64 {
                    return Err(ApiError::internal("oversized native bootstrap"));
                }
                for (key, value) in entries {
                    rows.push(Row {
                        table: table.0,
                        key,
                        value,
                    });
                }
            }
            Ok(Identity {
                writer: request.account_id(),
                registration: request.as_bytes().to_vec(),
                rows,
            })
        })
    })
    .await
    .map_err(|_| ApiError::internal("native preparation stopped"))?
}

/// Open this host's replica without the changes an earlier pass left unsent.
/// Another server can have imported newer files since, and a late commit
/// would compete with them. The tree and the receipts still describe every
/// unsent change, so the current pass finds it again.
async fn local(base: &std::path::Path) -> Result<FileStore, StoreError> {
    use fsync_client::StoreError as Local;
    let failed = |e: Local| invalid(format!("native replica: {e}"));
    let moved = |e: std::io::Error| invalid(format!("native replica: {}", e.kind()));
    let old = base.with_extension("discarded");
    if old.exists() {
        std::fs::remove_dir_all(&old).map_err(moved)?;
    }
    let store = FileStore::open(base).map_err(failed)?;
    if store
        .scan(table::OUTBOX, &[], None, 1)
        .await
        .map_err(failed)?
        .is_empty()
    {
        return Ok(store);
    }
    // Rename first. An interrupted removal never leaves half a replica.
    drop(store);
    std::fs::rename(base, &old).map_err(moved)?;
    std::fs::remove_dir_all(&old).map_err(moved)?;
    FileStore::open(base).map_err(failed)
}

pub(super) async fn resume(lease: &work::Lease) -> tree::Checked<fsync_client::Space> {
    use fsync_client::{TableId, WriteBatch, store::meta_key};
    use tree::Failure;
    let id = lease.space;
    let writer = lease.writer.ok_or(Failure::Identity)?;
    let st = &lease.st;
    let store = local(
        &st.cfg
            .data_dir
            .join("native-replicas")
            .join(hex::encode(id))
            .join(hex::encode(writer.0)),
    )
    .await?;
    if store
        .get(table::META, meta_key::IDENTITY)
        .await
        .map_err(|_| Failure::Unavailable)?
        .is_none()
    {
        let identity = run_read(st.meta.clone(), move |tx| {
            get::<Identity>(tx, IDENTITY, &id)
        })
        .await?
        .filter(|i| i.writer == writer)
        .ok_or(Failure::Identity)?;
        let mut batch = WriteBatch::default();
        for row in identity.rows {
            batch.put(TableId(row.table), row.key, row.value);
        }
        store
            .commit(batch)
            .await
            .map_err(|_| Failure::Unavailable)?;
    }
    let sync = open(st, id, &lease.ns, store, Some(lease.clone())).await?;
    if sync
        .prepare_machine(AccountId(lease.owner))
        .await?
        .account_id()
        != writer
    {
        return Err(Failure::Identity);
    }
    sync.flush().await?;
    let space = sync.space_by_id(SpaceId(id)).await?;
    let info = space.verified_info()?;
    if info.confidentiality != Some(Confidentiality::Plaintext)
        || info.owner.0 != lease.owner
        || info.role != fsync_client::Role::Writer
        || info.fault.is_some()
    {
        return Err(Failure::Identity);
    }
    Ok(space)
}
