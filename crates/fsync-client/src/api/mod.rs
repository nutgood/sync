//! Typed HTTP calls (client.md C-4 `api/mod.rs`): URL building, auth headers and request
//! MACs (C-7.2), problem parsing, `307` (C-10.4 step 5), retries on `unauthorized`
//! (C-7.3, C-17.4).

pub mod realtime;
#[cfg(any(test, feature = "test-hooks"))]
pub mod testing;

use core::cell::RefCell;
use std::rc::Rc;

use fsync_crypto::session::body_hash;
use fsync_proto::api::{
    AccountCreateRequest, AccountCreateResponse, ChainAppendResponse, Checkpoints, EdgeBatch,
    EdgeBatchResult, EdgesRequest, EdgesResponse, Enrollment, EnrollmentCreateRequest,
    EnrollmentCreateResponse, HaveRequest, HaveResponse, IdTokenRequest, InstanceDocument,
    InviteAdmin, InvitePublic, InviteSendRequest, KeyringAppendResponse, Lease, MasterBlob,
    MasterBlobPut, Me, MyInvite, NamespaceInfo, Page, ReadRequest, Reservation, ReservationRequest,
    ResetResponse, SpaceCreateResponse, SpacePage, SpaceSummary, SpaceUsage, UploadResponse, Usage,
};
use fsync_proto::ids::{AccountId, InviteId, ManifestId, SpaceId};
use fsync_proto::json::b64_encode;
use fsync_proto::{ErrorCode, Problem};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::config::{HTTP_TIMEOUT_MS, LONG_POLL_MARGIN_MS};
use crate::error::Error;
use crate::host::{Host, HttpRequest, HttpResponse, Method};
use crate::session::SessionManager;

/// Media types.
pub(crate) const JSON: &str = "application/json";
/// CBOR body.
pub(crate) const CBOR: &str = "application/cbor";
/// CBOR sequence body.
pub(crate) const CBOR_SEQ: &str = "application/cbor-seq";

/// How a request authenticates (API Conventions "Who may call").
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Auth {
    /// Public.
    None,
    /// Session headers and MAC (C-7.2).
    Session,
    /// `FSync-Id-Token` header (CBOR or empty body, C-7.2).
    IdTokenHeader(String),
    /// `FSync-Link <bearer>` (C-14.6).
    Link(String),
}

/// A shared batch belongs to all its readers. A reference fetch can also
/// be refused temporarily while the server is busy checking access.
pub(crate) enum ContentRead {
    Chunks,
    Batch,
    Reference,
    LinkMetadata,
}

/// One request before authentication.
#[derive(Clone, Debug)]
pub(crate) struct Req {
    pub method: Method,
    /// Path and query, starting with `/v1`.
    pub path: String,
    pub body: Vec<u8>,
    pub content_type: Option<&'static str>,
    pub auth: Auth,
    pub idempotency_key: Option<String>,
    pub timeout_ms: u64,
    /// `wrong_region` override of the API base (C-17.4).
    pub base: Option<String>,
    /// Only a chunk read may be interrupted by a preview closing.
    chunk_read: bool,
}

impl Req {
    pub(crate) fn new(method: Method, path: impl Into<String>) -> Self {
        Req {
            method,
            path: path.into(),
            body: Vec::new(),
            content_type: None,
            auth: Auth::Session,
            idempotency_key: None,
            timeout_ms: HTTP_TIMEOUT_MS,
            base: None,
            chunk_read: false,
        }
    }

    pub(crate) fn json<B: Serialize>(mut self, body: &B) -> Result<Self, Error> {
        self.body = serde_json::to_vec(body)
            .map_err(|e| Error::Protocol(format!("encoding request: {e}")))?;
        self.content_type = Some(JSON);
        Ok(self)
    }

    pub(crate) fn octets(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self.content_type = Some("application/octet-stream");
        self
    }

    pub(crate) fn cancellable_read(mut self) -> Self {
        self.chunk_read = true;
        self
    }

    pub(crate) fn cbor(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self.content_type = Some(CBOR);
        self
    }

    #[allow(dead_code)] // chunk uploads (C-10.2)
    pub(crate) fn cbor_seq(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self.content_type = Some(CBOR_SEQ);
        self
    }

    pub(crate) fn auth(mut self, a: Auth) -> Self {
        self.auth = a;
        self
    }

    pub(crate) fn idem(mut self, key: String) -> Self {
        self.idempotency_key = Some(key);
        self
    }

    pub(crate) fn base(mut self, base: Option<String>) -> Self {
        self.base = base;
        self
    }

    pub(crate) fn timeout(mut self, ms: u64) -> Self {
        self.timeout_ms = ms;
        self
    }
}

/// The path part of an API base URL (`https://h/prefix` → `/prefix`, `https://h` → ``).
pub(crate) fn base_path(api: &str) -> &str {
    let api = api.trim_end_matches('/');
    let after_scheme = api.find("://").map(|i| i + 3).unwrap_or(0);
    match api[after_scheme..].find('/') {
        Some(i) => &api[after_scheme + i..],
        None => "",
    }
}

/// Parses a problem document, or synthesizes one from the status when the body is not a
/// problem (proxies, crashes). `Retry-After` fills `retry_after` when the body has none.
pub(crate) fn parse_problem(resp: &HttpResponse) -> Problem {
    let mut p = match serde_json::from_slice::<Problem>(&resp.body) {
        Ok(p) => p,
        Err(_) => {
            let code = match resp.status {
                401 => ErrorCode::Unauthorized,
                403 => ErrorCode::NotMember,
                404 => ErrorCode::NotFound,
                413 => ErrorCode::BatchTooLarge,
                421 => ErrorCode::WrongRegion,
                429 => ErrorCode::RateLimited,
                503 => ErrorCode::Unavailable,
                s if s >= 500 => ErrorCode::Internal,
                _ => ErrorCode::InvalidRequest,
            };
            let mut p = Problem::new(code, format!("HTTP {}", resp.status));
            p.status = resp.status;
            p
        }
    };
    if p.retry_after.is_none()
        && let Some(v) = resp.header("retry-after")
        && let Ok(s) = v.trim().parse::<u64>()
    {
        p.retry_after = Some(s);
    }
    p
}

/// The HTTP layer shared by every module.
#[derive(Clone)]
pub(crate) struct Api {
    pub(crate) host: Host,
    pub(crate) origin: String,
    pub(crate) discovery: Rc<RefCell<Option<Rc<InstanceDocument>>>>,
    pub(crate) sessions: Rc<SessionManager>,
    pub(crate) file_rates: Rc<crate::filesystem::Rates>,
    /// A share link's bearer (B64): every session-level request uses link auth instead
    /// (C-14.6 step 5).
    pub(crate) link_bearer: Rc<RefCell<Option<String>>>,
}

// Several endpoints are called only by the C-10..C-14 modules.
#[allow(dead_code)]
impl Api {
    pub(crate) fn new(host: Host, origin: String, db: crate::store::Db) -> Self {
        Api {
            sessions: Rc::new(SessionManager::new(host.clone(), db)),
            file_rates: Rc::default(),
            host,
            origin,
            discovery: Rc::default(),
            link_bearer: Rc::default(),
        }
    }

    /// The discovery document (C-3.1).
    pub(crate) fn instance(&self) -> Result<Rc<InstanceDocument>, Error> {
        self.discovery
            .borrow()
            .clone()
            .ok_or_else(|| Error::Protocol("discovery document not loaded".into()))
    }

    /// The `api` base URL.
    pub(crate) fn api_base(&self) -> Result<String, Error> {
        Ok(self.instance()?.api.trim_end_matches('/').to_string())
    }

    /// An ID token from the host (C-2.6).
    pub(crate) async fn id_token(&self, fresh: bool) -> Result<String, Error> {
        let src =
            self.host.id_tokens.clone().ok_or_else(|| {
                Error::Host(crate::host::HostError::Other("no IdTokenSource".into()))
            })?;
        Ok(src.id_token(fresh).await?)
    }

    /// One exchange with the transport; transport errors become `Offline`.
    pub(crate) async fn raw(&self, req: HttpRequest) -> Result<HttpResponse, Error> {
        self.host
            .transport
            .http(req)
            .await
            .map_err(|_| Error::Offline)
    }

    /// Builds the transport request (C-7.2 header order: authorization, timestamp, MAC,
    /// content type, idempotency key).
    fn build(&self, req: &Req, base: &str, auth_headers: Vec<(String, String)>) -> HttpRequest {
        let url = format!("{base}{}", req.path);
        let mut headers = auth_headers;
        if let Some(ct) = req.content_type {
            headers.push(("content-type".into(), ct.into()));
        }
        if let Some(k) = &req.idempotency_key {
            headers.push(("idempotency-key".into(), k.clone()));
        }
        HttpRequest {
            method: req.method,
            url,
            headers,
            body: req.body.clone(),
            timeout_ms: req.timeout_ms,
        }
    }

    fn base_of(&self, req: &Req) -> Result<String, Error> {
        match &req.base {
            Some(b) => Ok(b.trim_end_matches('/').to_string()),
            None => self.api_base(),
        }
    }

    /// Headers of the non-session auth levels.
    fn static_auth(auth: &Auth) -> Vec<(String, String)> {
        match auth {
            Auth::None | Auth::Session => Vec::new(),
            Auth::IdTokenHeader(t) => vec![("fsync-id-token".into(), t.clone())],
            Auth::Link(b) => vec![("authorization".into(), format!("FSync-Link {b}"))],
        }
    }

    /// One exchange: 2xx → `Ok`; `307` on `GET` → unauthenticated `GET` of `location`
    /// (C-10.4 step 5); otherwise the parsed problem.
    async fn exchange(&self, req: &Req, http: HttpRequest) -> Result<HttpResponse, Error> {
        let timeout_ms = http.timeout_ms;
        let fetch = self.raw(http);
        let resp = if req.chunk_read
            && let Some(cancel) = self.host.read_cancel()
        {
            use futures::future::{Either, select};
            futures::pin_mut!(fetch);
            match select(cancel, fetch).await {
                Either::Left(_) => return Err(crate::host::HostError::Cancelled.into()),
                Either::Right((result, _)) => result?,
            }
        } else {
            fetch.await?
        };
        if (200..300).contains(&resp.status) {
            return Ok(resp);
        }
        if resp.status == 307 && req.method == Method::Get {
            let loc = resp
                .header("location")
                .ok_or_else(|| Error::Protocol("307 without location".into()))?
                .to_string();
            let r = self
                .raw(HttpRequest {
                    method: Method::Get,
                    url: loc,
                    headers: Vec::new(),
                    body: Vec::new(),
                    timeout_ms,
                })
                .await?;
            if (200..300).contains(&r.status) {
                return Ok(r);
            }
            return Err(Error::server(parse_problem(&r)));
        }
        Err(Error::server(parse_problem(&resp)))
    }

    /// Sends a request that never uses the session (public and ID-token calls, session
    /// opening itself).
    pub(crate) async fn send_public(&self, req: Req) -> Result<HttpResponse, Error> {
        self.without_session(&req).await
    }

    async fn without_session(&self, req: &Req) -> Result<HttpResponse, Error> {
        let base = self.base_of(req)?;
        let http = self.build(req, &base, Self::static_auth(&req.auth));
        self.exchange(req, http).await
    }

    /// Sends a request. On `unauthorized` for a session request, opens a new session and
    /// retries once (C-7.3, C-17.4).
    pub(crate) async fn send(&self, mut req: Req) -> Result<HttpResponse, Error> {
        // Opening a share needs several reads before the first chunk. The
        // viewer has no session sync loop to schedule a rate-limited read.
        if req.method == Method::Get
            && req.auth == Auth::Session
            && self.link_bearer.borrow().is_some()
        {
            return self.read_with_retry(req, ContentRead::LinkMetadata).await;
        }
        self.send_ref(&mut req).await
    }

    /// Allow an idempotent caller to retain its request across transport
    /// failures without copying the payload for a retry that may never happen.
    pub(crate) async fn send_ref(&self, req: &mut Req) -> Result<HttpResponse, Error> {
        if req.auth == Auth::Session
            && let Some(b) = self.link_bearer.borrow().clone()
        {
            req.auth = Auth::Link(b);
        }
        if req.auth != Auth::Session {
            return self.without_session(req).await;
        }
        let base = self.base_of(req)?;
        let target = format!("{}{}", base_path(&base), req.path);
        let mut retried = false;
        loop {
            let s = self.sessions.current(self).await?;
            let ts = s.timestamp(self.host.now_ms());
            let mac = s.mac(req.method.as_str(), &target, &body_hash(&req.body), ts);
            let headers = vec![
                ("authorization".to_string(), format!("FSync {}", s.token())),
                ("fsync-timestamp".to_string(), ts.to_string()),
                ("fsync-mac".to_string(), b64_encode(&mac)),
            ];
            let http = self.build(req, &base, headers);
            match self.exchange(req, http).await {
                Ok(r) => return Ok(r),
                Err(Error::Server { code, .. }) if code == ErrorCode::Unauthorized && !retried => {
                    retried = true;
                    self.sessions.rejected(&s);
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub(crate) async fn json_resp<T: DeserializeOwned>(&self, req: Req) -> Result<T, Error> {
        let r = self.send(req).await?;
        serde_json::from_slice(&r.body).map_err(|e| Error::Protocol(format!("response: {e}")))
    }

    // ------------------------------------------------------------------ discovery

    /// `GET {instance}/.well-known/fsync.json` (C-18.1 step 1); returns the raw bytes.
    pub(crate) async fn fetch_discovery(&self) -> Result<Vec<u8>, Error> {
        let url = format!("{}/.well-known/fsync.json", self.origin);
        let r = self
            .raw(HttpRequest {
                method: Method::Get,
                url,
                headers: Vec::new(),
                body: Vec::new(),
                timeout_ms: HTTP_TIMEOUT_MS,
            })
            .await?;
        if !(200..300).contains(&r.status) {
            return Err(Error::server(parse_problem(&r)));
        }
        Ok(r.body)
    }

    // ------------------------------------------------------------------ sessions (C-7)

    pub(crate) async fn session_delete(&self) -> Result<(), Error> {
        self.send(Req::new(Method::Delete, "/v1/sessions/current"))
            .await
            .map(|_| ())
    }

    // ------------------------------------------------------------------ accounts

    pub(crate) async fn account_create(
        &self,
        body: &AccountCreateRequest,
        seed: &str,
    ) -> Result<AccountCreateResponse, Error> {
        let auth = match body {
            AccountCreateRequest::Person { .. } => Auth::None,
            AccountCreateRequest::Machine { .. } => Auth::Session,
        };
        let req = Req::new(Method::Post, "/v1/accounts")
            .json(body)?
            .auth(auth);
        // A new login replaces the ID token in this JSON body. S-7.10
        // rejects a changed body under the same Idempotency-Key. Keep the
        // account and key material, but scope the key to the exact request.
        let key = fsync_crypto::hash::hash(
            fsync_crypto::ctx::SIGNUP_REQUEST,
            &[seed.as_bytes(), &req.body],
        );
        self.json_resp(req.idem(hex::encode(&key[..16]))).await
    }

    pub(crate) async fn plaintext_access(
        &self,
    ) -> Result<fsync_proto::api::PlaintextAccess, Error> {
        self.json_resp(
            Req::new(Method::Post, "/v1/me/plaintext").idem(crate::retry::idempotency_key()?),
        )
        .await
    }

    pub(crate) async fn me(&self) -> Result<Me, Error> {
        self.json_resp(Req::new(Method::Get, "/v1/me")).await
    }

    /// `GET /v1/accounts/{id}/chain` → raw CBOR sequence (C-6.2).
    pub(crate) async fn chain_get(
        &self,
        account: &AccountId,
        after: Option<u32>,
        auth: Auth,
    ) -> Result<Vec<u8>, Error> {
        let mut path = format!("/v1/accounts/{}/chain", account.to_hex());
        if let Some(a) = after {
            path.push_str(&format!("?after={a}"));
        }
        Ok(self
            .send(Req::new(Method::Get, path).auth(auth))
            .await?
            .body)
    }

    pub(crate) async fn chain_append(
        &self,
        account: &AccountId,
        entry: Vec<u8>,
        auth: Auth,
    ) -> Result<ChainAppendResponse, Error> {
        self.json_resp(
            Req::new(
                Method::Post,
                format!("/v1/accounts/{}/chain", account.to_hex()),
            )
            .cbor(entry)
            .auth(auth),
        )
        .await
    }

    pub(crate) async fn enrollment_create(
        &self,
        body: &EnrollmentCreateRequest,
        idem: String,
    ) -> Result<EnrollmentCreateResponse, Error> {
        self.json_resp(
            Req::new(Method::Post, "/v1/enrollments")
                .json(body)?
                .auth(Auth::None)
                .idem(idem),
        )
        .await
    }

    pub(crate) async fn enrollments_list(&self) -> Result<Vec<Enrollment>, Error> {
        self.all_pages("/v1/enrollments".into()).await
    }

    /// Every item of a cursor-paged list (API "Pagination": `after` and `limit`, follow
    /// `next` until it is absent).
    async fn all_pages<T: serde::de::DeserializeOwned>(
        &self,
        path: String,
    ) -> Result<Vec<T>, Error> {
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut q = Vec::new();
            if let Some(a) = &after {
                q.push(format!("after={a}"));
            }
            q.push(format!("limit={}", crate::config::LIST_PAGE_LIMIT));
            let p: Page<T> = self
                .json_resp(Req::new(Method::Get, format!("{path}?{}", q.join("&"))))
                .await?;
            out.extend(p.items);
            match p.next {
                Some(n) if after.as_deref() != Some(n.as_str()) => after = Some(n),
                Some(_) => return Err(Error::Protocol("page cursor did not advance".into())),
                None => return Ok(out),
            }
        }
    }

    pub(crate) async fn enrollment_get(
        &self,
        id: &str,
        id_token: String,
    ) -> Result<Enrollment, Error> {
        self.json_resp(
            Req::new(Method::Get, format!("/v1/enrollments/{id}"))
                .auth(Auth::IdTokenHeader(id_token)),
        )
        .await
    }

    pub(crate) async fn enrollment_delete(&self, id: &str) -> Result<(), Error> {
        self.send(Req::new(Method::Delete, format!("/v1/enrollments/{id}")))
            .await
            .map(|_| ())
    }

    pub(crate) async fn recovery_master_blob(&self, id_token: String) -> Result<MasterBlob, Error> {
        self.json_resp(
            Req::new(Method::Post, "/v1/recovery/master-blob")
                .json(&IdTokenRequest { id_token })?
                .auth(Auth::None),
        )
        .await
    }

    pub(crate) async fn master_blob_put(&self, blob: Vec<u8>) -> Result<(), Error> {
        self.send(
            Req::new(Method::Put, "/v1/me/master-blob").json(&MasterBlobPut {
                blob: fsync_proto::json::B64(blob),
            })?,
        )
        .await
        .map(|_| ())
    }

    pub(crate) async fn reset_start(&self, id_token: String) -> Result<ResetResponse, Error> {
        self.json_resp(
            Req::new(Method::Post, "/v1/me/reset")
                .json(&IdTokenRequest { id_token })?
                .auth(Auth::None),
        )
        .await
    }

    pub(crate) async fn reset_cancel(&self) -> Result<(), Error> {
        self.send(Req::new(Method::Delete, "/v1/me/reset"))
            .await
            .map(|_| ())
    }

    // ------------------------------------------------------------------ namespaces, usage

    pub(crate) async fn namespace(&self, ns: &str) -> Result<NamespaceInfo, Error> {
        self.json_resp(Req::new(Method::Get, format!("/v1/namespaces/{ns}")))
            .await
    }

    pub(crate) async fn usage(&self) -> Result<Usage, Error> {
        self.json_resp(Req::new(Method::Get, "/v1/me/usage")).await
    }

    pub(crate) async fn space_usage(
        &self,
        s: &SpaceId,
        base: Option<String>,
    ) -> Result<SpaceUsage, Error> {
        self.json_resp(Req::new(Method::Get, format!("/v1/spaces/{}/usage", s.to_hex())).base(base))
            .await
    }

    // ------------------------------------------------------------------ spaces

    pub(crate) async fn sign_in_options(
        &self,
        namespace: &str,
    ) -> Result<fsync_proto::api::SignInOptions, Error> {
        let token = self.id_token(false).await?;
        self.json_resp(
            Req::new(Method::Get, format!("/v1/me/sign-in/{namespace}"))
                .auth(Auth::IdTokenHeader(token)),
        )
        .await
    }

    pub(crate) async fn home_settings(
        &self,
        namespace: &str,
    ) -> Result<fsync_proto::api::HomeSettings, Error> {
        self.json_resp(Req::new(Method::Get, format!("/v1/me/homes/{namespace}")))
            .await
    }

    pub(crate) async fn inventory(
        &self,
        id: SpaceId,
        page: &fsync_proto::native::Inventory,
    ) -> Result<bool, Error> {
        self.json_resp(
            Req::new(Method::Put, format!("/v1/spaces/{id}/storage/inventory"))
                .json(page)?
                .idem(crate::retry::idempotency_key()?),
        )
        .await
    }

    pub(crate) async fn storage_status(
        &self,
        id: SpaceId,
    ) -> Result<fsync_proto::native::StorageStatus, Error> {
        self.json_resp(Req::new(Method::Get, format!("/v1/spaces/{id}/storage")))
            .await
    }

    pub(crate) async fn server_recipient(
        &self,
        id: SpaceId,
        prepare: bool,
    ) -> Result<fsync_proto::native::ServerRecipient, Error> {
        let path = format!("/v1/spaces/{id}/storage/server-recipient");
        let request = if prepare {
            Req::new(Method::Post, path).idem(crate::retry::idempotency_key()?)
        } else {
            Req::new(Method::Get, path)
        };
        self.json_resp(request).await
    }

    pub(crate) async fn server_grant(
        &self,
        id: SpaceId,
    ) -> Result<fsync_proto::native::ServerGrant, Error> {
        self.json_resp(Req::new(
            Method::Get,
            format!("/v1/spaces/{id}/storage/server-grant"),
        ))
        .await
    }

    pub(crate) async fn review_native(&self, id: SpaceId) -> Result<crate::ImportPlan, Error> {
        self.json_resp(Req::new(
            Method::Get,
            format!("/v1/spaces/{id}/storage/import"),
        ))
        .await
    }

    pub(crate) async fn import_review(
        &self,
        id: SpaceId,
        command: Option<&crate::ReviewCommand>,
    ) -> Result<crate::ImportReview, Error> {
        let path = format!("/v1/spaces/{id}/storage/import/review");
        let request = match command {
            Some(command) => Req::new(Method::Post, path)
                .json(command)?
                .idem(crate::retry::idempotency_key()?),
            None => Req::new(Method::Get, path),
        };
        self.json_resp(request).await
    }

    pub(crate) async fn publisher_offer(
        &self,
        id: SpaceId,
        import: bool,
    ) -> Result<fsync_proto::native::PublisherOffer, Error> {
        let suffix = if import { "/import" } else { "" };
        self.json_resp(
            Req::new(Method::Post, format!("/v1/spaces/{id}/storage{suffix}"))
                .idem(crate::retry::idempotency_key()?),
        )
        .await
    }

    pub(crate) async fn activate_publisher(
        &self,
        id: SpaceId,
        writer: AccountId,
        placement: u64,
        import: Option<crate::ImportPlan>,
    ) -> Result<fsync_proto::native::StorageStatus, Error> {
        self.json_resp(
            Req::new(Method::Put, format!("/v1/spaces/{id}/storage"))
                .json(&fsync_proto::native::Activate {
                    writer,
                    placement,
                    import,
                })?
                .idem(crate::retry::idempotency_key()?),
        )
        .await
    }

    pub(crate) async fn adopt_home(
        &self,
        namespace: &str,
        root: fsync_proto::api::HomeRoot,
    ) -> Result<fsync_proto::api::HomeRoot, Error> {
        self.json_resp(
            Req::new(Method::Put, format!("/v1/me/homes/{namespace}"))
                .json(&root)?
                .idem(crate::retry::idempotency_key()?),
        )
        .await
    }

    pub(crate) async fn space_create(
        &self,
        home: bool,
        body: Vec<u8>,
        idem: String,
    ) -> Result<SpaceCreateResponse, Error> {
        let endpoint = if home { "/v1/me/homes" } else { "/v1/spaces" };
        self.json_resp(Req::new(Method::Post, endpoint).cbor(body).idem(idem))
            .await
    }

    /// One page of direct memberships, for keyring reconciliation and
    /// compatibility with clients that do not request app recovery.
    pub(crate) async fn spaces_page(
        &self,
        namespace: Option<&str>,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Page<SpaceSummary>, Error> {
        Ok(self
            .space_listing(namespace, after, limit, false, false)
            .await?
            .page)
    }

    pub(crate) async fn space_listing(
        &self,
        namespace: Option<&str>,
        after: Option<&str>,
        limit: u32,
        partial: bool,
        recoverable: bool,
    ) -> Result<SpacePage, Error> {
        let mut q = Vec::new();
        if let Some(n) = namespace {
            q.push(format!("namespace={n}"));
        }
        if let Some(a) = after {
            q.push(format!("after={a}"));
        }
        q.push(format!("limit={limit}"));
        if partial {
            q.push("partial=true".to_owned());
        }
        // Opt into application spaces readable through a primary grant.
        // Servers from before this capability list direct memberships only.
        if recoverable {
            q.push("recoverable=true".to_owned());
        }
        let listing: SpacePage = self
            .json_resp(Req::new(Method::Get, format!("/v1/spaces?{}", q.join("&"))))
            .await?;
        if !partial && !listing.unavailable.is_empty() {
            return Err(Error::Protocol("incomplete space list".into()));
        }
        Ok(listing)
    }

    pub(crate) async fn space_get(
        &self,
        s: &SpaceId,
        base: Option<String>,
    ) -> Result<SpaceSummary, Error> {
        self.json_resp(Req::new(Method::Get, format!("/v1/spaces/{}", s.to_hex())).base(base))
            .await
    }

    /// `GET /v1/spaces/{id}/keyring` → raw CBOR sequence (C-8.1).
    pub(crate) async fn keyring_get(
        &self,
        s: &SpaceId,
        after: Option<u32>,
        base: Option<String>,
    ) -> Result<Vec<u8>, Error> {
        let mut path = format!("/v1/spaces/{}/keyring", s.to_hex());
        if let Some(a) = after {
            path.push_str(&format!("?after={a}"));
        }
        Ok(self
            .send(Req::new(Method::Get, path).base(base))
            .await?
            .body)
    }

    pub(crate) async fn keyring_append(
        &self,
        body: Vec<u8>,
    ) -> Result<KeyringAppendResponse, Error> {
        self.json_resp(Req::new(Method::Post, "/v1/keyring").cbor(body))
            .await
    }

    /// `GET /v1/spaces/{id}/log?after&limit[&wait]` → raw CBOR sequence (C-15.3, C-15.4).
    pub(crate) async fn log_get(
        &self,
        s: &SpaceId,
        after: u64,
        limit: u32,
        wait_s: Option<u64>,
        base: Option<String>,
    ) -> Result<Vec<u8>, Error> {
        let mut path = format!("/v1/spaces/{}/log?after={after}&limit={limit}", s.to_hex());
        let mut req = Req::new(Method::Get, String::new()).base(base);
        if let Some(w) = wait_s {
            path.push_str(&format!("&wait={w}"));
            req = req.timeout(w * 1000 + LONG_POLL_MARGIN_MS);
        }
        req.path = path;
        Ok(self.send(req).await?.body)
    }

    pub(crate) async fn commit(
        &self,
        s: &SpaceId,
        body: Vec<u8>,
        base: Option<String>,
    ) -> Result<Option<fsync_proto::api::CommitResponse>, Error> {
        let response = self
            .send(
                Req::new(Method::Post, format!("/v1/spaces/{}/commit", s.to_hex()))
                    .cbor(body)
                    .base(base),
            )
            .await?;
        // A damaged or missing receipt can still be reconciled by a pull.
        Ok(serde_json::from_slice(&response.body).ok())
    }

    pub(crate) async fn log_append(
        &self,
        s: &SpaceId,
        batch: Vec<u8>,
        base: Option<String>,
        discard: bool,
        derivative: Option<crate::store::Derivative>,
    ) -> Result<(), Error> {
        let action = match (discard, derivative) {
            (false, None) => "log".to_string(),
            (true, None) => "trash/log".to_string(),
            (false, Some(d)) if d.slot < 2 => format!(
                "derived/{}/{}/{}/log",
                d.tag.to_hex(),
                d.version.to_hex(),
                d.slot
            ),
            _ => return Err(Error::Protocol("invalid append target".into())),
        };
        // A 2xx response is a hint to fetch and verify the signed log.
        // Unused response fields, including a malformed or missing JSON
        // envelope, cannot establish acceptance or prevent verification.
        self.send(
            Req::new(Method::Post, format!("/v1/spaces/{}/{action}", s.to_hex()))
                .cbor(batch)
                .base(base),
        )
        .await
        .map(|_| ())
    }

    pub(crate) async fn lease(&self, s: &SpaceId, base: Option<String>) -> Result<Lease, Error> {
        // API reference: "Request: no body".
        self.json_resp(
            Req::new(Method::Post, format!("/v1/spaces/{}/lease", s.to_hex())).base(base),
        )
        .await
    }

    pub(crate) async fn checkpoints(
        &self,
        s: &SpaceId,
        base: Option<String>,
    ) -> Result<Checkpoints, Error> {
        self.json_resp(
            Req::new(
                Method::Get,
                format!("/v1/spaces/{}/checkpoints", s.to_hex()),
            )
            .base(base),
        )
        .await
    }

    pub(crate) async fn space_delete(&self, s: &SpaceId) -> Result<(), Error> {
        self.send(Req::new(
            Method::Delete,
            format!("/v1/spaces/{}", s.to_hex()),
        ))
        .await
        .map(|_| ())
    }

    // ------------------------------------------------------------------ invitations

    pub(crate) async fn invite_send(&self, s: &SpaceId, i: &InviteId) -> Result<(), Error> {
        self.send(
            Req::new(
                Method::Post,
                format!("/v1/spaces/{}/invites/{}/send", s.to_hex(), i.to_hex()),
            )
            .json(&InviteSendRequest::default())?,
        )
        .await
        .map(|_| ())
    }

    pub(crate) async fn invite_public(&self, i: &InviteId) -> Result<InvitePublic, Error> {
        self.json_resp(
            Req::new(Method::Get, format!("/v1/invites/{}", i.to_hex())).auth(Auth::None),
        )
        .await
    }

    pub(crate) async fn invite_accept(
        &self,
        i: &InviteId,
        acceptance: Vec<u8>,
        idem: String,
    ) -> Result<(), Error> {
        self.send(
            Req::new(Method::Post, format!("/v1/invites/{}/accept", i.to_hex()))
                .cbor(acceptance)
                .idem(idem),
        )
        .await
        .map(|_| ())
    }

    pub(crate) async fn invites_admin(&self, s: &SpaceId) -> Result<Vec<InviteAdmin>, Error> {
        self.all_pages(format!("/v1/spaces/{}/invites", s.to_hex()))
            .await
    }

    pub(crate) async fn my_invites(&self) -> Result<Vec<MyInvite>, Error> {
        self.all_pages("/v1/me/invites".into()).await
    }

    // ------------------------------------------------------------------ storage

    pub(crate) async fn reserve(
        &self,
        s: &SpaceId,
        bytes: u64,
        idem: String,
        base: Option<String>,
    ) -> Result<Reservation, Error> {
        self.json_resp(
            Req::new(
                Method::Post,
                format!("/v1/spaces/{}/reservations", s.to_hex()),
            )
            .json(&ReservationRequest { bytes })?
            .idem(idem)
            .base(base),
        )
        .await
    }

    pub(crate) async fn chunks_have(
        &self,
        s: &SpaceId,
        body: &HaveRequest,
        base: Option<String>,
    ) -> Result<HaveResponse, Error> {
        self.json_resp(
            Req::new(
                Method::Post,
                format!("/v1/spaces/{}/chunks/have", s.to_hex()),
            )
            .json(body)?
            .base(base),
        )
        .await
    }

    pub(crate) async fn chunks_put(
        &self,
        s: &SpaceId,
        reservation: &str,
        body: Vec<u8>,
        base: Option<String>,
    ) -> Result<UploadResponse, Error> {
        self.json_resp(
            Req::new(
                Method::Put,
                format!("/v1/spaces/{}/chunks?reservation={reservation}", s.to_hex()),
            )
            .cbor_seq(body)
            .base(base),
        )
        .await
    }

    pub(crate) async fn edge_batch(
        &self,
        s: &SpaceId,
        body: &EdgeBatch,
        base: Option<String>,
    ) -> Result<EdgeBatchResult, Error> {
        self.json_resp(
            Req::new(
                Method::Post,
                format!("/v1/spaces/{}/manifests/edges", s.to_hex()),
            )
            .json(body)?
            .base(base),
        )
        .await
    }

    pub(crate) async fn edges(
        &self,
        s: &SpaceId,
        m: &ManifestId,
        body: &EdgesRequest,
        base: Option<String>,
    ) -> Result<EdgesResponse, Error> {
        self.json_resp(
            Req::new(
                Method::Post,
                format!("/v1/spaces/{}/manifests/{}/edges", s.to_hex(), m.to_hex()),
            )
            .json(body)?
            .base(base),
        )
        .await
    }

    pub(crate) async fn read_content(&self, req: Req, kind: ContentRead) -> Result<Vec<u8>, Error> {
        Ok(self.read_with_retry(req, kind).await?.body)
    }

    /// Keep the original request together across a short rate limit.
    /// Each attempt goes through session handling and authorization again.
    async fn read_with_retry(
        &self,
        mut req: Req,
        kind: ContentRead,
    ) -> Result<HttpResponse, Error> {
        // Only a single preview owns its read. Batches serve independent
        // readers and link metadata belongs to the whole space.
        let cancellable = matches!(kind, ContentRead::Chunks | ContentRead::Reference);
        if cancellable {
            req = req.cancellable_read();
        }
        let mut backoff = crate::retry::Backoff::new();
        for _ in 0..2 {
            let error = match self.send_ref(&mut req).await {
                Ok(response) => return Ok(response),
                Err(e) => e,
            };
            let limit = match error.code() {
                // Match the filesystem transfer budget. Leave longer waits
                // to the caller with the original Retry-After intact.
                Some(ErrorCode::RateLimited) => crate::config::TRANSFER_RETRY_AFTER_MS,
                Some(ErrorCode::Unavailable) if matches!(kind, ContentRead::Reference) => {
                    crate::config::BACKOFF_CAP_MS
                }
                _ => return Err(error),
            };
            let delay = error
                .problem()
                .and_then(|p| p.retry_after)
                .map_or_else(|| backoff.next_delay(), |s| s.saturating_mul(1000));
            if delay > limit {
                return Err(error);
            }
            if cancellable {
                self.host.read_delay(delay).await?;
            } else {
                self.host.clock.sleep_ms(delay).await;
            }
        }
        self.send_ref(&mut req).await
    }

    /// The shared request is owned by all live readers. Each waits on its
    /// own cancellation signal, so no individual caller owns the transport.
    pub(crate) async fn chunks_read_batch(
        &self,
        s: &SpaceId,
        body: &fsync_proto::api::ReadBatch,
        base: Option<String>,
    ) -> Result<Vec<u8>, Error> {
        let req = Req::new(
            Method::Post,
            format!("/v1/spaces/{}/chunks/read-batch", s.to_hex()),
        )
        .json(body)?
        .base(base);
        self.read_content(req, ContentRead::Batch).await
    }

    /// `POST .../chunks/read` → raw CBOR sequence of `ChunkRead`.
    pub(crate) async fn chunks_read(
        &self,
        s: &SpaceId,
        body: &ReadRequest,
        base: Option<String>,
    ) -> Result<Vec<u8>, Error> {
        let req = Req::new(
            Method::Post,
            format!("/v1/spaces/{}/chunks/read", s.to_hex()),
        )
        .json(body)?
        .base(base);
        self.read_content(req, ContentRead::Chunks).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_path_cases() {
        assert_eq!(base_path("https://h.example"), "");
        assert_eq!(base_path("https://h.example/"), "");
        assert_eq!(base_path("https://h.example/api"), "/api");
        assert_eq!(base_path("http://h:8080/a/b/"), "/a/b");
    }

    /// API Errors: a problem body is parsed; a non-problem body gets a code from the
    /// status, and `Retry-After` fills `retry_after` (C-17.2).
    #[test]
    fn problem_parsing() {
        let p = Problem::new(ErrorCode::StaleKeyring, "s");
        let r = HttpResponse {
            status: 409,
            headers: vec![],
            body: serde_json::to_vec(&p).unwrap(),
        };
        assert_eq!(parse_problem(&r).code, ErrorCode::StaleKeyring);
        let r = HttpResponse {
            status: 503,
            headers: vec![("retry-after".into(), "7".into())],
            body: b"<html>".to_vec(),
        };
        let p = parse_problem(&r);
        assert_eq!(p.code, ErrorCode::Unavailable);
        assert_eq!(p.retry_after, Some(7));
        let r = HttpResponse {
            status: 502,
            headers: vec![],
            body: vec![],
        };
        assert_eq!(parse_problem(&r).code, ErrorCode::Internal);
    }
}
