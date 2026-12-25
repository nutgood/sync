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
use fsync_client_native::NativeClock;
use tower::ServiceExt;

struct Local {
    origin: String,
    api: Router,
}

impl Transport for Local {
    type Realtime = Disabled;

    async fn connect_realtime(&self, _: &str) -> Result<Disabled, TransportError> {
        Err(TransportError::Unsupported)
    }

    async fn http(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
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
) -> Result<Sync, fsync_client::Error> {
    let origin = st.cfg.public_url.trim_end_matches('/').to_owned();
    let mut cfg = SyncConfig::new(
        &origin,
        ns,
        "org.fsync.native.v1",
        format!("Native files · {}", SpaceId(space)),
    );
    cfg.allow_http = origin.starts_with("http://");
    let transport = Local {
        origin,
        api: crate::http::router(st.clone()),
    };
    Sync::open(cfg, Host::new(transport, store, NativeClock)).await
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
            let sync = open(&st, space, &ns, store.clone())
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
