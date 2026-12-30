//! An in-memory fake server implementing the subset of the API the client core uses
//! (sessions, accounts and chains, enrollments, recovery blob, spaces, keyrings, logs),
//! with the server's commit rules from proto's shared validators (spec 6.4, 7.3), and a
//! tamper hook that rewrites responses (the "malicious server" of the tests).

use core::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

use fsync_crypto::kem::{KemCiphertext, KemPublicKey};
use fsync_crypto::rng;
use fsync_crypto::secret::SessionKey;
use fsync_crypto::session::{SessionTranscript, body_hash, session_key, verify_session};
use fsync_crypto::sig::Signature;
use fsync_proto::api::{
    AccountCreateRequest, AccountCreateResponse, ChainAppendResponse, Enrollment,
    EnrollmentCreateRequest, EnrollmentCreateResponse, EnrollmentStatus, IdTokenRequest,
    InstanceDocument, KeyringAppend, KeyringAppendResponse, KeyringPosition, Limits,
    LogAppendResponse, MasterBlob, MasterBlobPut, Me, Page, SessionCreateRequest,
    SessionCreateResponse, SessionProveRequest, SessionProveResponse, SpaceCreate,
    SpaceCreateResponse, SpaceSummary, SuiteInfo,
};
use fsync_proto::chain::state::AccountState;
use fsync_proto::codec::from_slice;
use fsync_proto::ids::{
    self, AccountId, ChunkId, DeviceId, EdgesHash, HEAD_0, Head, InviteId, KeyId, ManifestId,
    MemberId, SpaceId,
};
use fsync_proto::json::{B64, Time, b64_decode};
use fsync_proto::keyring::KeyringEntry;
use fsync_proto::keyring::state::{CurrentDevices, KeyringState};
use fsync_proto::log::LogRecord;
use fsync_proto::log::{
    BatchError, check_device_seq, check_epoch, check_keyring_current, check_seen, log_record_bytes,
    next_head, verify_batch_static,
};
use fsync_proto::realtime::{Ack, Batches, Challenge, Frame, KeyringPush, Message, Welcome};
use fsync_proto::{ErrorCode, Problem};

use crate::host::{HttpRequest, HttpResponse, Method, Transport, TransportError};
use crate::testing::TestClock;

/// Origin of the fake instance.
pub(crate) const ORIGIN: &str = "https://sync.test";
/// API base.
pub(crate) const API: &str = "https://sync.test/api";

/// The discovery document.
pub(crate) fn discovery_doc() -> InstanceDocument {
    InstanceDocument {
        spaces: Some(fsync_proto::api::SpacePolicy {
            allow_plaintext: true,
            ..Default::default()
        }),
        versions: vec!["1".into()],
        api: API.into(),
        realtime: "https://sync.test/api/v1/realtime".into(),
        profile: "single-node".into(),
        issuers: vec!["https://issuer.test".into()],
        suites: vec![SuiteInfo {
            id: 1,
            name: "suite-1".into(),
        }],
        regions: vec!["default".into()],
        limits: Limits {
            max_batch_bytes: 1 << 20,
            max_chunk_bytes: 4 << 20,
            max_manifest_bytes: 1 << 20,
            edge_slice: 5000,
            edge_batch: None,
            commit_bytes: None,
            read_batch: None,
            shared_refs: None,
            shared_ref_grants: None,
            shared_ref_batch: None,
            shared_ref_pages: None,
            shared_ref_additions: None,
            shared_ref_preparing: None,
            shared_ref_query: None,
            min_pack_bytes: 0,
        },
        metering_keys: Vec::new(),
    }
}

struct PendingSession {
    account: AccountId,
    device: DeviceId,
    kct: Vec<u8>,
    client_nonce: [u8; 32],
    server_nonce: [u8; 32],
    key: SessionKey,
}

#[derive(Clone)]
pub(crate) struct Tok {
    account: AccountId,
    key: SessionKey,
    expires_ms: u64,
}

#[derive(Clone)]
pub(crate) struct FakeSpace {
    pub(crate) keyring: KeyringState,
    pub(crate) entries: Vec<Vec<u8>>,
    pub(crate) log: Vec<(Head, Vec<u8>)>,
    pub(crate) dev_seqs: HashMap<DeviceId, u64>,
    /// Oldest retained seq (records below it answer `seq_truncated`).
    pub(crate) oldest: u64,
    /// Commit time (s) of each keyring entry.
    pub(crate) signed_at: Vec<u64>,
}

/// A registered edge list.
#[derive(Clone, Debug, Default)]
pub(crate) struct FakeManifest {
    pub(crate) edges: Vec<ChunkId>,
    pub(crate) edges_hash: Option<EdgesHash>,
    pub(crate) ready: bool,
}

/// A stored acceptance.
#[derive(Clone, Debug)]
pub(crate) struct FakeAcceptance {
    pub(crate) raw: Vec<u8>,
    pub(crate) account: AccountId,
    pub(crate) key: KeyId,
    pub(crate) at: u64,
}

impl FakeSpace {
    fn new(keyring: KeyringState, entries: Vec<Vec<u8>>, now_s: u64) -> Self {
        let n = entries.len();
        FakeSpace {
            keyring,
            entries,
            log: Vec::new(),
            dev_seqs: HashMap::new(),
            oldest: 1,
            signed_at: vec![now_s; n],
        }
    }

    pub(crate) fn head(&self) -> Head {
        self.log.last().map(|(h, _)| *h).unwrap_or(HEAD_0)
    }
}

type Tamper = Box<dyn Fn(&HttpRequest, &mut HttpResponse)>;
type Intercept = Box<dyn Fn(&HttpRequest) -> Option<HttpResponse>>;
type Stall = Rc<dyn Fn(&HttpRequest) -> bool>;
type BreakAfter = Box<dyn Fn(&HttpRequest) -> bool>;

/// Server state.
#[derive(Default)]
pub(crate) struct State {
    accounts: HashMap<AccountId, (Arc<AccountState>, Vec<Vec<u8>>)>,
    emails: HashMap<String, AccountId>,
    blobs: HashMap<AccountId, Vec<u8>>,
    pending: HashMap<String, PendingSession>,
    tokens: HashMap<String, Tok>,
    pub(crate) spaces: BTreeMap<SpaceId, FakeSpace>,
    /// Stored chunks by ID (`PUT .../chunks`).
    pub(crate) chunks: HashMap<ChunkId, Vec<u8>>,
    /// Opt into grouped complete registrations. Defaults to a legacy server.
    pub(crate) edge_batch: Option<u16>,
    /// Registered edge lists (`POST .../manifests/{id}/edges`).
    pub(crate) manifests: HashMap<ManifestId, FakeManifest>,
    /// Reservations: id -> bytes.
    pub(crate) reservations: HashMap<String, u64>,
    /// Bytes stored by chunk uploads, and the optional quota.
    pub(crate) used_bytes: u64,
    pub(crate) quota: Option<u64>,
    /// Acceptances by invite.
    pub(crate) acceptances: HashMap<InviteId, FakeAcceptance>,
    /// Invitations sent by the instance.
    pub(crate) invites_sent: Vec<InviteId>,
    /// Account creation times (s), for the new-account warning.
    pub(crate) created_at: HashMap<AccountId, u64>,
    enrollments: BTreeMap<String, (Enrollment, String)>,
    counter: u64,
    tamper: Option<Tamper>,
    intercept: Option<Intercept>,
    break_after: Option<BreakAfter>,
    stall: Option<Stall>,
    /// Requests seen (method, path).
    pub log: Vec<(Method, String)>,
    /// Session lifetime.
    session_ms: u64,
    realtime: bool,
    pub(crate) suppress_pushes: bool,
    pub(crate) stall_uploads: bool,
    rt_connects: u32,
    pub(crate) reject_subscriptions: VecDeque<Problem>,
    /// Clock, HTTP request count, requested positions.
    pub(crate) subscriptions: Vec<(u64, usize, Vec<fsync_proto::realtime::SubscribeSpace>)>,
    upgrade_blocked: bool,
    /// Entries per `GET .../keyring` and `GET .../chain` response (server: 10,000).
    pub(crate) page_max: usize,
    /// Largest `limit` of a cursor-paged list (server: 1,000).
    pub(crate) list_max: usize,
    /// A server from before note server-spaces-3: an ancestor's change is required in
    /// every inherited copy, also beneath a nearer direct grant.
    pub(crate) old_propagation: bool,
}

/// The fake server; clones share state.
#[derive(Clone)]
pub(crate) struct FakeServer {
    pub state: Rc<RefCell<State>>,
    pub clock: TestClock,
}

fn problem(code: ErrorCode, title: &str) -> HttpResponse {
    problem_response(Problem::new(code, title))
}

fn problem_response(p: Problem) -> HttpResponse {
    HttpResponse {
        status: p.status,
        headers: vec![("content-type".into(), "application/problem+json".into())],
        body: serde_json::to_vec(&p).unwrap(),
    }
}

fn json<T: serde::Serialize>(v: &T) -> HttpResponse {
    HttpResponse {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: serde_json::to_vec(v).unwrap(),
    }
}

fn cbor(body: Vec<u8>) -> HttpResponse {
    HttpResponse {
        status: 200,
        headers: vec![("content-type".into(), "application/cbor-seq".into())],
        body,
    }
}

fn email_of(token: &str) -> Option<String> {
    token.strip_prefix("idtok:").map(str::to_string)
}

type R = Result<HttpResponse, HttpResponse>;

/// Cursor paging of the fake's lists (API "Pagination"): default 100 items, `limit` capped
/// at `max` (the server's 1,000 unless a test lowers it), `next` = opaque offset while more
/// remain.
fn paged<T: serde::Serialize>(items: Vec<T>, q: &HashMap<&str, &str>, max: usize) -> HttpResponse {
    let start: usize = q.get("after").and_then(|a| a.parse().ok()).unwrap_or(0);
    let limit: usize = q
        .get("limit")
        .and_then(|l| l.parse().ok())
        .unwrap_or(100)
        .clamp(1, max);
    let total = items.len();
    let items: Vec<T> = items.into_iter().skip(start).take(limit).collect();
    let next = (start + limit < total).then(|| (start + limit).to_string());
    json(&Page { items, next })
}

impl FakeServer {
    pub(crate) fn new(clock: TestClock) -> Self {
        let s = FakeServer {
            state: Rc::new(RefCell::new(State::default())),
            clock,
        };
        s.state.borrow_mut().session_ms = 3_600_000;
        s.state.borrow_mut().page_max = crate::config::SERVED_PAGE_MAX;
        s.state.borrow_mut().list_max = 1000;
        s
    }

    /// Installs a response rewriter (malicious server).
    pub(crate) fn set_tamper(&self, f: impl Fn(&HttpRequest, &mut HttpResponse) + 'static) {
        self.state.borrow_mut().tamper = Some(Box::new(f));
    }

    /// Answers matching requests without processing them (a rejecting server).
    pub(crate) fn set_intercept(&self, f: impl Fn(&HttpRequest) -> Option<HttpResponse> + 'static) {
        self.state.borrow_mut().intercept = Some(Box::new(f));
    }

    /// Processes matching requests but fails the transport afterwards (outcome unknown).
    pub(crate) fn set_break_after(&self, f: impl Fn(&HttpRequest) -> bool + 'static) {
        self.state.borrow_mut().break_after = Some(Box::new(f));
    }

    /// Leaves matching requests unanswered until the hook returns false.
    pub(crate) fn set_stall(&self, f: impl Fn(&HttpRequest) -> bool + 'static) {
        self.state.borrow_mut().stall = Some(Rc::new(f));
    }

    pub(crate) fn clear_tamper(&self) {
        self.state.borrow_mut().tamper = None;
    }

    /// Raw log records of a space.
    pub(crate) fn log_len(&self, s: &SpaceId) -> usize {
        self.state
            .borrow()
            .spaces
            .get(s)
            .map(|x| x.log.len())
            .unwrap_or(0)
    }

    /// Appends a raw (already signed) batch as a malicious server would, bypassing the
    /// commit rules; returns its seq.
    pub(crate) fn inject_batch(&self, s: &SpaceId, batch: Vec<u8>) -> u64 {
        let mut st = self.state.borrow_mut();
        let sp = st.spaces.get_mut(s).unwrap();
        let h = fsync_proto::log::log_head(&sp.head(), &batch);
        sp.log.push((h, batch));
        sp.log.len() as u64
    }

    /// The batch bytes at log index `i` (0-based).
    pub(crate) fn log_bytes(&self, s: &SpaceId, i: usize) -> Vec<u8> {
        self.state.borrow().spaces[s].log[i].1.clone()
    }

    /// Sets the session lifetime.
    pub(crate) fn set_session_ms(&self, ms: u64) {
        self.state.borrow_mut().session_ms = ms;
    }

    /// Revokes every session token (as after a server restart).
    pub(crate) fn drop_sessions(&self) {
        self.state.borrow_mut().tokens.clear();
    }

    fn now(&self) -> u64 {
        self.clock.now.get()
    }

    fn session(&self, req: &HttpRequest, path: &str) -> Result<Tok, HttpResponse> {
        let auth = req
            .header("authorization")
            .and_then(|a| a.strip_prefix("FSync "))
            .ok_or_else(|| problem(ErrorCode::Unauthorized, "no session"))?;
        let tok = self
            .state
            .borrow()
            .tokens
            .get(auth)
            .cloned()
            .ok_or_else(|| problem(ErrorCode::Unauthorized, "unknown token"))?;
        if self.now() >= tok.expires_ms {
            return Err(problem(ErrorCode::Unauthorized, "expired"));
        }
        let ts: u64 = req
            .header("fsync-timestamp")
            .and_then(|t| t.parse().ok())
            .ok_or_else(|| problem(ErrorCode::Unauthorized, "timestamp"))?;
        if ts.abs_diff(self.now() / 1000) > 60 {
            return Err(problem(ErrorCode::Unauthorized, "skew"));
        }
        let mac = req
            .header("fsync-mac")
            .and_then(b64_decode)
            .ok_or_else(|| problem(ErrorCode::Unauthorized, "mac"))?;
        let target = format!("/api{path}");
        tok.key
            .verify_request_mac(
                req.method.as_str(),
                &target,
                &body_hash(&req.body),
                ts,
                &mac,
            )
            .map_err(|_| problem(ErrorCode::Unauthorized, "bad mac"))?;
        Ok(tok)
    }

    fn id_account(&self, req: &HttpRequest) -> Result<AccountId, HttpResponse> {
        let t = req
            .header("fsync-id-token")
            .ok_or_else(|| problem(ErrorCode::Unauthorized, "no id token"))?;
        let e = email_of(t).ok_or_else(|| problem(ErrorCode::Unauthorized, "bad id token"))?;
        self.state
            .borrow()
            .emails
            .get(&e)
            .copied()
            .ok_or_else(|| problem(ErrorCode::NotFound, "no account"))
    }

    fn handle(&self, req: &HttpRequest) -> R {
        if req.url == format!("{ORIGIN}/.well-known/fsync.json") {
            let mut doc = discovery_doc();
            doc.limits.edge_batch = self.state.borrow().edge_batch;
            return Ok(json(&doc));
        }
        let full = req
            .url
            .strip_prefix(API)
            .ok_or_else(|| problem(ErrorCode::NotFound, "no route"))?
            .to_string();
        let (path, query) = match full.split_once('?') {
            Some((p, q)) => (p.to_string(), q.to_string()),
            None => (full.clone(), String::new()),
        };
        let q: HashMap<&str, &str> = query
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .collect();
        let seg: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        self.state.borrow_mut().log.push((req.method, path.clone()));
        match (req.method, seg.as_slice()) {
            (Method::Post, ["v1", "sessions"]) => self.session_create(req),
            (Method::Post, ["v1", "sessions", id, "prove"]) => self.session_prove(id, req),
            (Method::Delete, ["v1", "sessions", "current"]) => {
                self.session(req, &full)?;
                let tok = req
                    .header("authorization")
                    .unwrap_or("")
                    .trim_start_matches("FSync ")
                    .to_string();
                self.state.borrow_mut().tokens.remove(&tok);
                Ok(HttpResponse {
                    status: 204,
                    headers: vec![],
                    body: vec![],
                })
            }
            (Method::Post, ["v1", "accounts"]) => self.account_create(req),
            (Method::Get, ["v1", "me"]) => {
                let t = self.session(req, &full)?;
                let email = self
                    .state
                    .borrow()
                    .emails
                    .iter()
                    .find(|(_, a)| **a == t.account)
                    .map(|(e, _)| e.clone())
                    .unwrap_or_default();
                Ok(json(&Me {
                    account_id: t.account,
                    issuer: "https://issuer.test".into(),
                    subject: email.clone(),
                    email,
                    plan: "free".into(),
                    created_at: Time(0),
                    reset: None,
                    kind: Default::default(),
                    owner: None,
                }))
            }
            (Method::Get, ["v1", "accounts", a, "chain"]) => {
                let a = AccountId::from_hex(a).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                if req.header("fsync-id-token").is_some() {
                    if self.id_account(req)? != a {
                        return Err(problem(ErrorCode::Unauthorized, "not own account"));
                    }
                } else {
                    // Sessions, and link clients (C-23.5 item 9).
                    self.caller(req, &full)?;
                }
                let st = self.state.borrow();
                let (_, entries) = st
                    .accounts
                    .get(&a)
                    .ok_or_else(|| problem(ErrorCode::NotFound, "account"))?;
                let start = q
                    .get("after")
                    .and_then(|x| x.parse::<usize>().ok())
                    .map(|x| x + 1)
                    .unwrap_or(0);
                let mut out = Vec::new();
                for e in entries.iter().skip(start).take(st.page_max) {
                    out.extend_from_slice(e);
                }
                Ok(cbor(out))
            }
            (Method::Post, ["v1", "accounts", a, "chain"]) => {
                let a = AccountId::from_hex(a).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                if req.header("fsync-id-token").is_some() {
                    if self.id_account(req)? != a {
                        return Err(problem(ErrorCode::Unauthorized, "not own account"));
                    }
                } else {
                    let t = self.session(req, &full)?;
                    if t.account != a {
                        return Err(problem(ErrorCode::Unauthorized, "not own account"));
                    }
                }
                let mut st = self.state.borrow_mut();
                let (chain, entries) = st
                    .accounts
                    .get_mut(&a)
                    .ok_or_else(|| problem(ErrorCode::NotFound, "account"))?;
                let mut c = (**chain).clone();
                match c.apply(&req.body) {
                    Ok(applied) => {
                        entries.push(req.body.clone());
                        *chain = Arc::new(c);
                        Ok(json(&ChainAppendResponse {
                            n: applied.n,
                            hash: applied.hash,
                        }))
                    }
                    Err(fsync_proto::chain::state::ChainError::Stale { .. }) => {
                        Err(problem(ErrorCode::ChainConflict, "stale"))
                    }
                    Err(fsync_proto::chain::state::ChainError::Unauthorized) => {
                        Err(problem(ErrorCode::Unauthorized, "signer"))
                    }
                    Err(_) => Err(problem(ErrorCode::InvalidRequest, "entry")),
                }
            }
            (Method::Post, ["v1", "enrollments"]) => {
                let r: EnrollmentCreateRequest = serde_json::from_slice(&req.body)
                    .map_err(|_| problem(ErrorCode::InvalidRequest, "json"))?;
                let email =
                    email_of(&r.id_token).ok_or_else(|| problem(ErrorCode::Unauthorized, "tok"))?;
                let account = self.state.borrow().emails.get(&email).copied();
                if r.device_id != ids::device_id(&r.dsig_public.0, &r.dkem_public.0) {
                    return Err(problem(ErrorCode::InvalidRequest, "device id"));
                }
                let mut st = self.state.borrow_mut();
                st.counter += 1;
                let id = format!("en{}", st.counter);
                let code = format!("{:06}", st.counter * 7919 % 1_000_000);
                let e = Enrollment {
                    enrollment_id: id.clone(),
                    device_id: r.device_id,
                    dkem_public: r.dkem_public,
                    dsig_public: r.dsig_public,
                    client_id: r.client_id,
                    namespace: r.namespace,
                    requested_key: r.requested_key,
                    device_label: r.device_label,
                    code: code.clone(),
                    status: EnrollmentStatus::Pending,
                    created_at: Time(self.now() / 1000),
                    expires_at: Time(self.now() / 1000 + 600),
                    account_id: account,
                };
                st.enrollments.insert(id.clone(), (e, email));
                Ok(json(&EnrollmentCreateResponse {
                    enrollment_id: id,
                    code,
                    expires_at: Time(self.now() / 1000 + 600),
                    account_id: account,
                }))
            }
            (Method::Get, ["v1", "enrollments"]) => {
                let t = self.session(req, &full)?;
                let st = self.state.borrow();
                let items: Vec<Enrollment> = st
                    .enrollments
                    .values()
                    .filter(|(e, _)| e.account_id == Some(t.account))
                    .map(|(e, _)| e.clone())
                    .collect();
                Ok(paged(items, &q, self.state.borrow().list_max))
            }
            (Method::Get, ["v1", "enrollments", id]) => {
                let t = req.header("fsync-id-token").and_then(email_of);
                let mut st = self.state.borrow_mut();
                let account = st.enrollments.get(*id).and_then(|(e, _)| e.account_id);
                let accounts = &st.accounts;
                let (e, email) = st
                    .enrollments
                    .get(*id)
                    .ok_or_else(|| problem(ErrorCode::NotFound, "enrollment"))?;
                if t.as_deref() != Some(email.as_str()) {
                    return Err(problem(ErrorCode::Unauthorized, "tok"));
                }
                if e.expires_at.0 * 1000 <= self.now() {
                    return Err(problem(ErrorCode::NotFound, "expired"));
                }
                let mut e = e.clone();
                // Approved once the device is in the chain.
                if let Some(a) = account
                    && let Some((c, _)) = accounts.get(&a)
                    && c.device(&e.device_id).is_some()
                {
                    e.status = EnrollmentStatus::Approved;
                }
                let out = e.clone();
                if let Some(slot) = st.enrollments.get_mut(*id) {
                    slot.0.status = e.status;
                }
                Ok(json(&out))
            }
            (Method::Delete, ["v1", "enrollments", id]) => {
                self.session(req, &full)?;
                let mut st = self.state.borrow_mut();
                if let Some((e, _)) = st.enrollments.get_mut(*id) {
                    e.status = EnrollmentStatus::Declined;
                }
                Ok(HttpResponse {
                    status: 204,
                    headers: vec![],
                    body: vec![],
                })
            }
            (Method::Post, ["v1", "recovery", "master-blob"]) => {
                let r: IdTokenRequest = serde_json::from_slice(&req.body)
                    .map_err(|_| problem(ErrorCode::InvalidRequest, "json"))?;
                let e =
                    email_of(&r.id_token).ok_or_else(|| problem(ErrorCode::Unauthorized, "tok"))?;
                let st = self.state.borrow();
                let a = *st
                    .emails
                    .get(&e)
                    .ok_or_else(|| problem(ErrorCode::NotFound, "acct"))?;
                let blob = st
                    .blobs
                    .get(&a)
                    .cloned()
                    .ok_or_else(|| problem(ErrorCode::NotFound, "blob"))?;
                Ok(json(&MasterBlob {
                    blob: B64(blob),
                    updated_at: Time(0),
                    account_id: Some(a),
                }))
            }
            (Method::Put, ["v1", "me", "master-blob"]) => {
                let t = self.session(req, &full)?;
                let r: MasterBlobPut = serde_json::from_slice(&req.body)
                    .map_err(|_| problem(ErrorCode::InvalidRequest, "json"))?;
                self.state.borrow_mut().blobs.insert(t.account, r.blob.0);
                Ok(HttpResponse {
                    status: 204,
                    headers: vec![],
                    body: vec![],
                })
            }
            (Method::Post, ["v1", "spaces"]) => {
                let t = self.session(req, &full)?;
                self.space_create(&t, &req.body)
            }
            (Method::Get, ["v1", "spaces"]) => {
                let t = self.session(req, &full)?;
                let ns = q.get("namespace").copied();
                let st = self.state.borrow();
                let items: Vec<SpaceSummary> = st
                    .spaces
                    .iter()
                    .filter(|(_, sp)| {
                        sp.keyring
                            .member_at(sp.keyring.len(), &MemberId::from(t.account))
                            .is_some()
                            && ns.is_none_or(|n| sp.keyring.namespace() == n)
                    })
                    .map(|(id, sp)| summary(id, sp, &t.account))
                    .collect();
                let mut response = paged(items, &q, st.list_max);
                if q.get("recoverable") == Some(&"true") {
                    let mut page: fsync_proto::api::SpacePage =
                        serde_json::from_slice(&response.body).unwrap();
                    page.account_chain_len = Some(st.accounts[&t.account].0.len());
                    response = json(&page);
                }
                Ok(response)
            }
            (Method::Get, ["v1", "spaces", s]) => {
                let s = SpaceId::from_hex(s).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                let c = self.caller(req, &full)?;
                self.check_access(&c, &s)?;
                let st = self.state.borrow();
                let sp = st
                    .spaces
                    .get(&s)
                    .ok_or_else(|| problem(ErrorCode::NotFound, "space"))?;
                let me = match &c {
                    Caller::Account(t) => t.account,
                    Caller::Link(_) => AccountId::default(),
                };
                Ok(json(&summary(&s, sp, &me)))
            }
            (Method::Get, ["v1", "spaces", s, "keyring"]) => {
                let s = SpaceId::from_hex(s).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                let c = self.caller(req, &full)?;
                self.check_access(&c, &s)?;
                let st = self.state.borrow();
                let sp = st
                    .spaces
                    .get(&s)
                    .ok_or_else(|| problem(ErrorCode::NotFound, "space"))?;
                let start = q
                    .get("after")
                    .and_then(|x| x.parse::<usize>().ok())
                    .map(|x| x + 1)
                    .unwrap_or(0);
                let mut out = Vec::new();
                for e in sp.entries.iter().skip(start).take(st.page_max) {
                    out.extend_from_slice(e);
                }
                Ok(cbor(out))
            }
            (Method::Get, ["v1", "spaces", s, "log"]) => {
                let s = SpaceId::from_hex(s).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                let c = self.caller(req, &full)?;
                self.check_access(&c, &s)?;
                let after: usize = q.get("after").and_then(|x| x.parse().ok()).unwrap_or(0);
                let limit: usize = q.get("limit").and_then(|x| x.parse().ok()).unwrap_or(1000);
                let st = self.state.borrow();
                let sp = st
                    .spaces
                    .get(&s)
                    .ok_or_else(|| problem(ErrorCode::NotFound, "space"))?;
                if (after as u64) + 1 < sp.oldest && (after as u64) < sp.log.len() as u64 {
                    let mut p = Problem::new(ErrorCode::SeqTruncated, "truncated");
                    p.oldest_seq = Some(sp.oldest);
                    return Err(HttpResponse {
                        status: p.status,
                        headers: vec![],
                        body: serde_json::to_vec(&p).unwrap(),
                    });
                }
                let mut out = Vec::new();
                for (i, (h, b)) in sp.log.iter().enumerate().skip(after).take(limit) {
                    out.extend_from_slice(&log_record_bytes(i as u64 + 1, h, b));
                }
                let empty = out.is_empty();
                drop(st);
                if empty && let Some(w) = q.get("wait").and_then(|x| x.parse::<u64>().ok()) {
                    self.clock.advance(w * 1000);
                }
                Ok(cbor(out))
            }
            (
                Method::Post,
                ["v1", "spaces", s, "log"]
                | ["v1", "spaces", s, "trash", "log"]
                | ["v1", "spaces", s, "derived", _, _, _, "log"],
            ) => {
                let t = self.session(req, &full)?;
                let s = SpaceId::from_hex(s).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                if full.ends_with("/trash/log") {
                    let state = self.state.borrow();
                    let sp = state
                        .spaces
                        .get(&s)
                        .ok_or_else(|| problem(ErrorCode::NotFound, "space"))?;
                    if t.account != sp.keyring.owner() {
                        return Err(problem(ErrorCode::NotAdmin, "owner"));
                    }
                    let batch: fsync_proto::log::Batch = from_slice(&req.body)
                        .map_err(|_| problem(ErrorCode::InvalidRequest, "batch"))?;
                    if batch.seen_head != sp.head() && !sp.log.iter().any(|(_, b)| b == &req.body) {
                        return Err(problem(ErrorCode::HeadConflict, "changed"));
                    }
                }
                self.log_append(&t, &s, &req.body)
            }
            (Method::Post, ["v1", "keyring"]) => {
                let t = self.session(req, &full)?;
                self.keyring_append(&t, &req.body)
            }
            (Method::Get, ["v1", "spaces", s, "checkpoints"]) => {
                let s = SpaceId::from_hex(s).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                let c = self.caller(req, &full)?;
                self.check_access(&c, &s)?;
                self.checkpoints(&s)
            }
            (Method::Post, ["v1", "spaces", s, "lease"]) => {
                let t = self.session(req, &full)?;
                let s = SpaceId::from_hex(s).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                self.check_access(&Caller::Account(t), &s)?;
                let mut st = self.state.borrow_mut();
                st.counter += 1;
                Ok(json(&fsync_proto::api::Lease {
                    lease_id: format!("lease{}", st.counter),
                    expires_at: Time(self.now() / 1000 + 5),
                }))
            }
            (Method::Post, ["v1", "spaces", s, "chunks", "have"]) => {
                let t = self.session(req, &full)?;
                let s = SpaceId::from_hex(s).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                self.check_access(&Caller::Account(t), &s)?;
                let r: fsync_proto::api::HaveRequest = serde_json::from_slice(&req.body)
                    .map_err(|_| problem(ErrorCode::InvalidRequest, "json"))?;
                if r.chunk_ids.len() > fsync_proto::api::MAX_HAVE {
                    return Err(problem(ErrorCode::InvalidRequest, "too many"));
                }
                let st = self.state.borrow();
                let have = r
                    .chunk_ids
                    .into_iter()
                    .filter(|c| st.chunks.contains_key(c))
                    .collect();
                Ok(json(&fsync_proto::api::HaveResponse { have }))
            }
            (Method::Post, ["v1", "spaces", s, "reservations"]) => {
                let t = self.session(req, &full)?;
                let s = SpaceId::from_hex(s).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                self.check_access(&Caller::Account(t), &s)?;
                let r: fsync_proto::api::ReservationRequest = serde_json::from_slice(&req.body)
                    .map_err(|_| problem(ErrorCode::InvalidRequest, "json"))?;
                let mut st = self.state.borrow_mut();
                if let Some(q) = st.quota
                    && st.used_bytes + r.bytes > q
                {
                    return Err(problem(ErrorCode::QuotaExceeded, "quota"));
                }
                st.counter += 1;
                let id = format!("res{}", st.counter);
                st.reservations.insert(id.clone(), r.bytes);
                Ok(json(&fsync_proto::api::Reservation {
                    reservation_id: id,
                    bytes: r.bytes,
                    expires_at: Time(self.now() / 1000 + 600),
                }))
            }
            (Method::Put, ["v1", "spaces", s, "chunks"]) => {
                let t = self.session(req, &full)?;
                let s = SpaceId::from_hex(s).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                self.check_access(&Caller::Account(t), &s)?;
                let res = q
                    .get("reservation")
                    .map(|x| x.to_string())
                    .ok_or_else(|| problem(ErrorCode::InvalidRequest, "reservation"))?;
                self.chunks_put(&res, &req.body)
            }
            (Method::Post, ["v1", "spaces", s, "manifests", "edges"]) => {
                let t = self.session(req, &full)?;
                let s = SpaceId::from_hex(s).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                self.check_access(&Caller::Account(t), &s)?;
                let request: fsync_proto::api::EdgeBatch = serde_json::from_slice(&req.body)
                    .map_err(|_| problem(ErrorCode::InvalidRequest, "json"))?;
                let limit = self
                    .state
                    .borrow()
                    .edge_batch
                    .ok_or_else(|| problem(ErrorCode::NotFound, "no route"))?;
                if request.items.is_empty() || request.items.len() > usize::from(limit) {
                    return Err(problem(ErrorCode::InvalidRequest, "batch size"));
                }
                let before = self.state.borrow().manifests.clone();
                let mut items = Vec::new();
                for item in request.items {
                    let r = fsync_proto::api::EdgesRequest {
                        offset: 0,
                        chunk_ids: item.chunk_ids,
                        r#final: true,
                        edges_hash: Some(item.edges_hash),
                    };
                    match self.edges(&item.manifest_id, r) {
                        Ok(response) => items.push(serde_json::from_slice(&response.body).unwrap()),
                        Err(error) => {
                            self.state.borrow_mut().manifests = before;
                            return Err(error);
                        }
                    }
                }
                Ok(json(&fsync_proto::api::EdgeBatchResult { items }))
            }
            (Method::Post, ["v1", "spaces", s, "manifests", m, "edges"]) => {
                let t = self.session(req, &full)?;
                let s = SpaceId::from_hex(s).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                self.check_access(&Caller::Account(t), &s)?;
                let m =
                    ManifestId::from_hex(m).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                let r: fsync_proto::api::EdgesRequest = serde_json::from_slice(&req.body)
                    .map_err(|_| problem(ErrorCode::InvalidRequest, "json"))?;
                self.edges(&m, r)
            }
            (Method::Post, ["v1", "spaces", s, "chunks", "read"]) => {
                let s = SpaceId::from_hex(s).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                let c = self.caller(req, &full)?;
                self.check_access(&c, &s)?;
                let r: fsync_proto::api::ReadRequest = serde_json::from_slice(&req.body)
                    .map_err(|_| problem(ErrorCode::InvalidRequest, "json"))?;
                self.chunks_read(r)
            }
            (Method::Get, ["v1", "invites", i]) => {
                let i = InviteId::from_hex(i).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                let (_, p) = self.invite_public(&i)?;
                Ok(json(&p))
            }
            (Method::Get, ["v1", "me", "invites"]) => {
                let t = self.session(req, &full)?;
                {
                    let max = self.state.borrow().list_max;
                    Ok(paged(self.my_invites(&t.account), &q, max))
                }
            }
            (Method::Post, ["v1", "invites", i, "accept"]) => {
                let t = self.session(req, &full)?;
                let i = InviteId::from_hex(i).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                self.accept(&t.account, &i, &req.body)
            }
            (Method::Get, ["v1", "spaces", s, "invites"]) => {
                let t = self.session(req, &full)?;
                let s = SpaceId::from_hex(s).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                {
                    let max = self.state.borrow().list_max;
                    Ok(paged(self.invites_admin(&t.account, &s)?, &q, max))
                }
            }
            (Method::Post, ["v1", "spaces", s, "invites", i, "send"]) => {
                let t = self.session(req, &full)?;
                let s = SpaceId::from_hex(s).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                self.check_access(&Caller::Account(t), &s)?;
                let i = InviteId::from_hex(i).ok_or_else(|| problem(ErrorCode::NotFound, "id"))?;
                self.invite_public(&i)?;
                self.state.borrow_mut().invites_sent.push(i);
                Ok(HttpResponse {
                    status: 202,
                    headers: vec![],
                    body: b"{}".to_vec(),
                })
            }
            _ => Err(problem(ErrorCode::NotFound, "no route")),
        }
    }

    fn session_create(&self, req: &HttpRequest) -> R {
        let r: SessionCreateRequest = serde_json::from_slice(&req.body)
            .map_err(|_| problem(ErrorCode::InvalidRequest, "json"))?;
        let email = r.id_token.as_deref().and_then(email_of);
        let st = self.state.borrow();
        let (chain, _) = st
            .accounts
            .get(&r.account_id)
            .ok_or_else(|| problem(ErrorCode::NotFound, "account"))?;
        if email.as_ref().and_then(|e| st.emails.get(e)) != Some(&r.account_id) {
            return Err(problem(ErrorCode::Unauthorized, "identity"));
        }
        if !chain.device_current(&r.device_id) {
            return Err(problem(ErrorCode::Unauthorized, "device not current"));
        }
        let dkem: KemPublicKey = chain.device(&r.device_id).unwrap().dkem_public.clone();
        drop(st);
        let (kct, ss) = dkem.encapsulate().unwrap();
        let server_nonce = rng::random32().unwrap();
        let client_nonce: [u8; 32] = r.client_nonce.0.as_slice().try_into().unwrap();
        let key = session_key(
            &ss,
            &r.account_id.0,
            &r.device_id.0,
            &client_nonce,
            &server_nonce,
        );
        let mut st = self.state.borrow_mut();
        st.counter += 1;
        let id = format!("s{}", st.counter);
        st.pending.insert(
            id.clone(),
            PendingSession {
                account: r.account_id,
                device: r.device_id,
                kct: kct.as_bytes().to_vec(),
                client_nonce,
                server_nonce,
                key,
            },
        );
        Ok(json(&SessionCreateResponse {
            session_id: id,
            server_nonce: B64(server_nonce.to_vec()),
            kem_ciphertext: B64(kct.as_bytes().to_vec()),
        }))
    }

    fn session_prove(&self, id: &str, req: &HttpRequest) -> R {
        let r: SessionProveRequest = serde_json::from_slice(&req.body)
            .map_err(|_| problem(ErrorCode::InvalidRequest, "json"))?;
        let mut st = self.state.borrow_mut();
        let p = st
            .pending
            .remove(id)
            .ok_or_else(|| problem(ErrorCode::Unauthorized, "no pending session"))?;
        let (chain, _) = st.accounts.get(&p.account).unwrap();
        let dsig = chain.device(&p.device).unwrap().dsig_public.clone();
        let kct = KemCiphertext::from_bytes(&p.kct).unwrap();
        let t = SessionTranscript {
            api: API,
            account_id: p.account.0,
            device_id: p.device.0,
            kem_ciphertext: &kct,
            client_nonce: p.client_nonce,
            server_nonce: p.server_nonce,
        };
        let sig =
            Signature::from_bytes(&r.sig.0).map_err(|_| problem(ErrorCode::Unauthorized, "sig"))?;
        verify_session(&dsig, &t, &sig).map_err(|_| problem(ErrorCode::Unauthorized, "sig"))?;
        st.counter += 1;
        let token = format!("tok{}", st.counter);
        let expires_ms = (self.now() + st.session_ms) / 1000 * 1000;
        st.tokens.insert(
            token.clone(),
            Tok {
                account: p.account,
                key: p.key,
                expires_ms,
            },
        );
        Ok(json(&SessionProveResponse {
            session_token: token,
            expires_at: Time(expires_ms / 1000),
        }))
    }

    fn account_create(&self, req: &HttpRequest) -> R {
        let r: AccountCreateRequest = serde_json::from_slice(&req.body)
            .map_err(|_| problem(ErrorCode::InvalidRequest, "json"))?;
        let AccountCreateRequest::Person {
            id_token,
            entry,
            master_blob,
        } = r
        else {
            return Err(problem(ErrorCode::InvalidRequest, "machine"));
        };
        let email = email_of(&id_token).ok_or_else(|| problem(ErrorCode::Unauthorized, "tok"))?;
        let mut st = self.state.borrow_mut();
        if let Some(a) = st.emails.get(&email) {
            // Like create_person on the real server, the same signed
            // genesis is a successful retry even after a lost response.
            if st.accounts.get(a).and_then(|(_, chain)| chain.first()) == Some(&entry.0) {
                return Ok(json(&AccountCreateResponse { account_id: *a }));
            }
            let mut p = Problem::new(ErrorCode::InvalidRequest, "identity already bound");
            p.account_id = Some(*a);
            return Err(HttpResponse {
                status: 400,
                headers: vec![],
                body: serde_json::to_vec(&p).unwrap(),
            });
        }
        let (chain, _) = AccountState::genesis(&entry.0)
            .map_err(|_| problem(ErrorCode::InvalidRequest, "entry"))?;
        let a = chain.account_id();
        st.accounts.insert(a, (Arc::new(chain), vec![entry.0]));
        let now_s = self.now() / 1000;
        st.created_at.insert(a, now_s);
        st.emails.insert(email, a);
        st.blobs.insert(a, master_blob.0);
        Ok(json(&AccountCreateResponse { account_id: a }))
    }

    fn lookup(&self) -> CurrentDevices<impl Fn(&AccountId) -> Option<Arc<AccountState>> + '_> {
        CurrentDevices(move |a: &AccountId| {
            self.state.borrow().accounts.get(a).map(|x| x.0.clone())
        })
    }

    fn space_create(&self, _t: &Tok, body: &[u8]) -> R {
        let (g, e) =
            SpaceCreate::split_raw(body).map_err(|_| problem(ErrorCode::InvalidRequest, "body"))?;
        let look = self.lookup();
        let (mut kr, _) = KeyringState::genesis(g, &look)
            .map_err(|_| problem(ErrorCode::InvalidRequest, "genesis"))?;
        kr.apply(e, &look)
            .map_err(|_| problem(ErrorCode::InvalidRequest, "epoch0"))?;
        let s = kr.space_id();
        let now_s = self.now() / 1000;
        self.state
            .borrow_mut()
            .spaces
            .insert(s, FakeSpace::new(kr, vec![g.to_vec(), e.to_vec()], now_s));
        Ok(json(&SpaceCreateResponse { space_id: s }))
    }

    /// The account chains as of now (lookups must not borrow `state` while it is mutably
    /// borrowed).
    fn chains_snapshot(&self) -> HashMap<AccountId, Arc<AccountState>> {
        self.state
            .borrow()
            .accounts
            .iter()
            .map(|(a, (c, _))| (*a, c.clone()))
            .collect()
    }

    /// `POST /v1/keyring` (server.md S-9.3): `expect`, entries (a genesis may create a child
    /// space, SI-21), anchors, then batches in array order; all or nothing.
    fn keyring_append(&self, t: &Tok, body: &[u8]) -> R {
        let raw = KeyringAppend::decode_raw(body)
            .map_err(|_| problem(ErrorCode::InvalidRequest, "body"))?;
        let chains = self.chains_snapshot();
        let look = CurrentDevices(|a: &AccountId| chains.get(a).cloned());
        let now_s = self.now() / 1000;
        let mut st = self.state.borrow_mut();
        let mut spaces = st.spaces.clone();
        for (s, h) in &raw.expect {
            let sp = spaces
                .get(s)
                .ok_or_else(|| problem(ErrorCode::NotFound, "space"))?;
            if sp.head() != *h {
                return Err(problem(ErrorCode::HeadConflict, "moved"));
            }
        }
        let mut touched = Vec::new();
        let mut parent_keys: Vec<(SpaceId, Vec<u8>, Option<Vec<u8>>)> = Vec::new();
        // (space, subject, add/remove/change, inherited, link) of every member entry.
        let mut changes: Vec<(SpaceId, MemberId, u8, bool, bool)> = Vec::new();
        for e in &raw.entries {
            let entry: KeyringEntry =
                from_slice(e).map_err(|_| problem(ErrorCode::InvalidRequest, "entry"))?;
            if entry.n == 0 {
                let (kr, _) = KeyringState::genesis(e, &look)
                    .map_err(|_| problem(ErrorCode::InvalidRequest, "genesis"))?;
                let s = kr.space_id();
                if spaces.contains_key(&s) {
                    return Err(problem(ErrorCode::InvalidRequest, "space exists"));
                }
                let Some(p) = kr.parent() else {
                    return Err(problem(ErrorCode::InvalidRequest, "root genesis"));
                };
                let parent = spaces
                    .get(&p)
                    .ok_or_else(|| problem(ErrorCode::NotFound, "parent"))?;
                let me = MemberId::from(t.account);
                if !parent
                    .keyring
                    .role_at(parent.keyring.len(), &me)
                    .is_some_and(|r| r.is_admin())
                {
                    return Err(problem(ErrorCode::NotAdmin, "parent"));
                }
                if let fsync_proto::keyring::KeyringBody::Genesis(g) = &entry.body {
                    fsync_proto::keyring::state::check_mounted_genesis(
                        g,
                        &parent.keyring,
                        parent.keyring.len(),
                    )
                    .map_err(|m| problem(ErrorCode::InvalidRequest, m))?;
                }
                spaces.insert(s, FakeSpace::new(kr, vec![e.to_vec()], now_s));
                touched.push(s);
                continue;
            }
            let sp = spaces
                .get_mut(&entry.space_id)
                .ok_or_else(|| problem(ErrorCode::NotFound, "space"))?;
            if (entry.log_seq, entry.log_head) != (sp.log.len() as u64, sp.head()) {
                return Err(problem(ErrorCode::HeadConflict, "anchor"));
            }
            if let fsync_proto::keyring::KeyringBody::Invite(
                fsync_proto::keyring::InviteBody::Create(i),
            ) = &entry.body
            {
                // server.md S-9.3.1 `invite`: email shape, expiry in (now, now + 90 days].
                let bad_email = i.email.len() < 3
                    || i.email.len() > 254
                    || i.email.bytes().filter(|b| *b == b'@').count() != 1;
                if bad_email || i.expires <= now_s || i.expires > now_s + 90 * 86_400 {
                    return Err(problem(ErrorCode::InvalidRequest, "invite"));
                }
            }
            if let fsync_proto::keyring::KeyringBody::Checkpoint(c) = &entry.body {
                // S-9.3.1: the CheckpointRoot's registered edges_hash.
                let ok = st
                    .manifests
                    .get(&c.manifest_id)
                    .is_some_and(|m| m.ready && m.edges_hash == Some(c.edges_hash));
                if !ok {
                    return Err(problem(ErrorCode::InvalidRequest, "checkpoint manifest"));
                }
            }
            if let fsync_proto::keyring::KeyringBody::Member(mb) = &entry.body {
                use fsync_proto::keyring::{MemberBody, MemberKind};
                let c = match mb {
                    MemberBody::Add(a) => Some((
                        a.record.member,
                        0u8,
                        a.record.inherited,
                        a.record.kind == MemberKind::Link,
                    )),
                    MemberBody::Change { record } => Some((
                        record.member,
                        2,
                        record.inherited,
                        record.kind == MemberKind::Link,
                    )),
                    MemberBody::Remove { member } => sp
                        .keyring
                        .member_at(sp.keyring.len(), member)
                        .map(|r| (*member, 1, r.inherited, r.kind == MemberKind::Link)),
                };
                if let Some((m, act, inh, link)) = c {
                    changes.push((entry.space_id, m, act, inh, link));
                }
            }
            if let fsync_proto::keyring::KeyringBody::Epoch(b) = &entry.body
                && let Some(w) = &b.parent_wrap
            {
                let previous = sp.keyring.parent_mount_at(sp.keyring.len());
                parent_keys.push((
                    entry.space_id,
                    w.mount_public.0.clone(),
                    previous.map(|w| w.mount_public.0.clone()),
                ));
            }
            let mut kr = sp.keyring.clone();
            kr.apply(e, &look).map_err(|err| match err {
                fsync_proto::keyring::state::KeyringError::Stale { .. } => {
                    problem(ErrorCode::StaleKeyring, "entry")
                }
                fsync_proto::keyring::state::KeyringError::NotAdmin => {
                    problem(ErrorCode::NotAdmin, "entry")
                }
                other => problem(ErrorCode::InvalidRequest, &other.to_string()),
            })?;
            sp.keyring = kr;
            sp.entries.push(e.to_vec());
            sp.signed_at.push(now_s);
            touched.push(entry.space_id);
        }
        // SEC-2 (server.md note server-review-1): every parent wrap names a mount key of the
        // parent, not older than the space's previous one.
        for (s, key, previous) in &parent_keys {
            let Some(p) = spaces[s].keyring.parent().and_then(|p| spaces.get(&p)) else {
                continue;
            };
            let at = |k: &[u8]| {
                p.keyring
                    .mount_keys()
                    .position(|(_, pk, _)| pk.as_bytes() == k)
            };
            if at(key).is_none() || previous.as_ref().is_some_and(|k| at(key) < at(k)) {
                return Err(problem(ErrorCode::InvalidRequest, "parent mount key"));
            }
        }
        for s in &touched {
            if spaces[s].keyring.pending_epoch() {
                return Err(problem(
                    ErrorCode::InvalidRequest,
                    "removal run without epoch",
                ));
            }
        }
        // Spec 7.4 step 5 / S-9.3.2: a direct person/machine change reaches every mounted
        // descendant that existed before the request, except beneath a nearer direct
        // grant (note server-spaces-3).
        for (p, m, act, inh, link) in &changes {
            if *inh || *link {
                continue;
            }
            let mut frontier = vec![(*p, false)];
            while let Some((x, nearer)) = frontier.pop() {
                for (d, ds) in &spaces {
                    if ds.keyring.parent() != Some(x) {
                        continue;
                    }
                    let direct = ds
                        .keyring
                        .member_at(ds.keyring.len(), m)
                        .is_some_and(|r| !r.inherited);
                    frontier.push((*d, nearer || direct));
                    let Some(before) = st.spaces.get(d) else {
                        continue;
                    };
                    let start = before.keyring.member_at(before.keyring.len(), m);
                    let required = match act {
                        0 => start.is_none(),
                        _ => start.is_some_and(|r| r.inherited) && (!nearer || st.old_propagation),
                    };
                    if required
                        && !changes
                            .iter()
                            .any(|c| c.0 == *d && c.1 == *m && c.2 == *act && c.3)
                    {
                        let mut p = Problem::new(ErrorCode::InvalidRequest, "invalid request");
                        p.detail = Some("a membership change omits the mounted space".into());
                        return Err(HttpResponse {
                            status: p.status,
                            headers: vec![(
                                "content-type".into(),
                                "application/problem+json".into(),
                            )],
                            body: serde_json::to_vec(&p).unwrap(),
                        });
                    }
                }
            }
        }
        let mut batch_pos = Vec::new();
        for b in &raw.batches {
            let batch: fsync_proto::log::Batch =
                from_slice(b).map_err(|_| problem(ErrorCode::InvalidRequest, "batch"))?;
            let sp = spaces
                .get_mut(&batch.space_id)
                .ok_or_else(|| problem(ErrorCode::NotFound, "space"))?;
            let (seq, head) =
                append_batch(&chains, &st.manifests, sp, &batch.space_id, &t.account, b)?;
            batch_pos.push(fsync_proto::api::BatchPosition {
                space_id: batch.space_id,
                seq,
                head,
            });
        }
        let positions = touched
            .iter()
            .map(|s| KeyringPosition {
                space_id: *s,
                keyring_n: spaces[s].keyring.len() - 1,
                keyring_hash: spaces[s].keyring.head_hash(),
            })
            .collect();
        st.spaces = spaces;
        Ok(json(&KeyringAppendResponse {
            spaces: positions,
            batches: batch_pos,
        }))
    }

    fn log_append(&self, t: &Tok, s: &SpaceId, body: &[u8]) -> R {
        let chains = self.chains_snapshot();
        let mut st = self.state.borrow_mut();
        let st = &mut *st;
        let sp = st
            .spaces
            .get_mut(s)
            .ok_or_else(|| problem(ErrorCode::NotFound, "space"))?;
        let (seq, head) = append_batch(&chains, &st.manifests, sp, s, &t.account, body)?;
        Ok(json(&LogAppendResponse { seq, head }))
    }
}

/// The server's batch commit rules (spec 6.4, server.md S-9.2) for the fake.
fn append_batch(
    chains: &HashMap<AccountId, Arc<AccountState>>,
    manifests: &HashMap<ManifestId, FakeManifest>,
    sp: &mut FakeSpace,
    s: &SpaceId,
    account: &AccountId,
    body: &[u8],
) -> Result<(u64, Head), HttpResponse> {
    // Byte-identical resend of a committed batch: the original answer (SI-25).
    if let Some(i) = sp.log.iter().position(|(_, b)| b == body) {
        return Ok((i as u64 + 1, sp.log[i].0));
    }
    let look = CurrentDevices(|a: &AccountId| chains.get(a).cloned());
    let b = verify_batch_static(body, s, sp.keyring.min_suite(), |a, d, len| {
        use fsync_proto::keyring::state::SignerLookup;
        let pk = look.signer_key(a, d, 0).map_err(BatchError::Signer)?;
        // As the server: the signing device holds the member record's key (note proto-3).
        if len <= sp.keyring.len()
            && let Some((k, g)) = sp
                .keyring
                .key_at(len, &fsync_proto::ids::MemberId::from(*a))
        {
            look.check_key_held(a, d, &k, g, 0)
                .map_err(BatchError::Signer)?;
        }
        Ok(pk)
    })
    .map_err(|e| match e {
        BatchError::Signer(fsync_proto::keyring::state::SignerError::KeyNotHeld) => {
            problem(ErrorCode::KeyNotHeld, "key")
        }
        _ => problem(ErrorCode::InvalidRequest, "batch"),
    })?;
    if b.account_id != *account {
        return Err(problem(ErrorCode::Unauthorized, "account"));
    }
    check_keyring_current(&b, sp.keyring.len())
        .map_err(|_| problem(ErrorCode::StaleKeyring, "stale"))?;
    sp.keyring
        .check_batch_author(&b)
        .map_err(|_| problem(ErrorCode::NotWriter, "role"))?;
    check_epoch(&sp.keyring, &b).map_err(|_| problem(ErrorCode::InvalidRequest, "epoch"))?;
    for op in &b.ops {
        if let fsync_proto::op::OpPlain::Version(p) = &op.plain
            && !manifests.get(&p.manifest_id).is_some_and(|m| m.ready)
        {
            return Err(problem(ErrorCode::MissingChunk, "manifest not ready"));
        }
    }
    let last = sp.dev_seqs.get(&b.device_id).copied();
    if check_device_seq(&b, last, false).is_err() {
        let mut p = Problem::new(ErrorCode::BadDeviceSeq, "device_seq");
        p.seq = Some(last.unwrap_or(0));
        return Err(HttpResponse {
            status: 409,
            headers: vec![],
            body: serde_json::to_vec(&p).unwrap(),
        });
    }
    let seq = sp.log.len() as u64 + 1;
    let heads: Vec<Head> = sp.log.iter().map(|(h, _)| *h).collect();
    check_seen(&b, seq, |x| heads.get(x as usize - 1).copied())
        .map_err(|_| problem(ErrorCode::InvalidRequest, "seen"))?;
    let h = next_head(&sp.head(), &b.id());
    sp.log.push((h, body.to_vec()));
    sp.dev_seqs.insert(b.device_id, b.device_seq);
    Ok((seq, h))
}

/// Who is calling: a session's account, or a share link's bearer (one space).
pub(crate) enum Caller {
    Account(Tok),
    Link(SpaceId),
}

impl FakeServer {
    /// Session or link authentication (API Conventions "Who may call").
    fn caller(&self, req: &HttpRequest, path: &str) -> Result<Caller, HttpResponse> {
        if let Some(b) = req
            .header("authorization")
            .and_then(|a| a.strip_prefix("FSync-Link "))
        {
            let bearer: [u8; 32] = b64_decode(b)
                .and_then(|v| v.try_into().ok())
                .ok_or_else(|| problem(ErrorCode::Unauthorized, "bearer"))?;
            let h = fsync_crypto::link::bearer_hash(&bearer);
            let st = self.state.borrow();
            for (id, sp) in &st.spaces {
                let k = sp.keyring.len();
                if sp
                    .keyring
                    .members_at(k)
                    .any(|r| r.link.as_ref().is_some_and(|l| l.bearer_hash.0 == h))
                {
                    return Ok(Caller::Link(*id));
                }
            }
            return Err(problem(ErrorCode::Unauthorized, "unknown link"));
        }
        self.session(req, path).map(Caller::Account)
    }

    /// Members (direct or inherited) and the space's own links may read it.
    fn check_access(&self, c: &Caller, s: &SpaceId) -> Result<(), HttpResponse> {
        let st = self.state.borrow();
        let sp = st
            .spaces
            .get(s)
            .ok_or_else(|| problem(ErrorCode::NotFound, "space"))?;
        let ok = match c {
            Caller::Link(l) => l == s,
            Caller::Account(t) => sp
                .keyring
                .member_at(sp.keyring.len(), &MemberId::from(t.account))
                .is_some(),
        };
        if ok {
            Ok(())
        } else {
            Err(problem(ErrorCode::NotMember, "not a member"))
        }
    }

    fn checkpoints(&self, s: &SpaceId) -> R {
        let st = self.state.borrow();
        let sp = st
            .spaces
            .get(s)
            .ok_or_else(|| problem(ErrorCode::NotFound, "space"))?;
        // Objections from the log (the server reads `ObjectionPlain`).
        let mut objections: HashMap<u32, Vec<fsync_proto::api::ObjectionInfo>> = HashMap::new();
        for (i, (_, b)) in sp.log.iter().enumerate() {
            if let Ok(batch) = from_slice::<fsync_proto::log::Batch>(b) {
                for op in &batch.ops {
                    if let fsync_proto::op::OpPlain::Objection(p) = &op.plain {
                        objections.entry(p.checkpoint_n).or_default().push(
                            fsync_proto::api::ObjectionInfo {
                                seq: i as u64 + 1,
                                account_id: batch.account_id,
                            },
                        );
                    }
                }
            }
        }
        let checkpoints = sp
            .keyring
            .checkpoints()
            .map(|(n, c)| fsync_proto::api::CheckpointInfo {
                keyring_n: n,
                seq: c.seq,
                head: c.head,
                manifest_id: c.manifest_id,
                state_hash: c.state_hash,
                signed_at: Time(sp.signed_at.get(n as usize).copied().unwrap_or(0)),
                objections: objections.remove(&n).unwrap_or_default(),
            })
            .collect();
        Ok(json(&fsync_proto::api::Checkpoints {
            checkpoints,
            oldest_seq: sp.oldest,
        }))
    }

    fn chunks_put(&self, reservation: &str, body: &[u8]) -> R {
        let mut st = self.state.borrow_mut();
        let reserved = st
            .reservations
            .remove(reservation)
            .ok_or_else(|| problem(ErrorCode::InvalidRequest, "unknown reservation"))?;
        let mut staged = Vec::new();
        let mut total = 0u64;
        for item in fsync_proto::codec::from_seq::<fsync_proto::api::ChunkUpload>(body) {
            let u = item.map_err(|_| problem(ErrorCode::InvalidRequest, "upload"))?;
            total += u.ciphertext.len() as u64;
            if total > reserved {
                return Err(problem(ErrorCode::ReservationExceeded, "reservation"));
            }
            if fsync_chunk::chunk_id(&u.ciphertext) != u.chunk_id {
                return Ok(json(&fsync_proto::api::UploadResponse {
                    staged,
                    failed: Some(fsync_proto::api::UploadFailure {
                        chunk_id: u.chunk_id,
                        code: ErrorCode::BadChunkId,
                    }),
                }));
            }
            if !st.chunks.contains_key(&u.chunk_id) {
                st.used_bytes += u.ciphertext.len() as u64;
                st.chunks.insert(u.chunk_id, u.ciphertext.0);
            }
            staged.push(u.chunk_id);
        }
        Ok(json(&fsync_proto::api::UploadResponse {
            staged,
            failed: None,
        }))
    }

    fn edges(&self, m: &ManifestId, r: fsync_proto::api::EdgesRequest) -> R {
        let mut st = self.state.borrow_mut();
        let st = &mut *st;
        if !st.chunks.contains_key(&ChunkId(m.0)) {
            return Err(problem(ErrorCode::MissingChunk, "manifest chunk"));
        }
        let e = st.manifests.entry(*m).or_default();
        if e.ready {
            return Ok(json(&fsync_proto::api::EdgesResponse {
                state: fsync_proto::api::EdgesState::Ready,
                received: e.edges.len() as u64,
            }));
        }
        if r.offset != e.edges.len() as u64 {
            return Err(problem(ErrorCode::InvalidRequest, "offset"));
        }
        if r.offset == 0 {
            e.edges_hash = Some(
                r.edges_hash
                    .ok_or_else(|| problem(ErrorCode::InvalidRequest, "edges_hash"))?,
            );
        }
        for c in &r.chunk_ids {
            if !st.chunks.contains_key(c) {
                return Err(problem(ErrorCode::MissingChunk, "edge target"));
            }
        }
        e.edges.extend(r.chunk_ids);
        if r.r#final {
            if Some(fsync_chunk::edges_hash(&e.edges)) != e.edges_hash {
                e.edges.clear();
                e.edges_hash = None;
                return Err(problem(ErrorCode::InvalidRequest, "edges_hash mismatch"));
            }
            e.ready = true;
        }
        Ok(json(&fsync_proto::api::EdgesResponse {
            state: if e.ready {
                fsync_proto::api::EdgesState::Ready
            } else {
                fsync_proto::api::EdgesState::Pending
            },
            received: e.edges.len() as u64,
        }))
    }

    fn chunks_read(&self, r: fsync_proto::api::ReadRequest) -> R {
        let st = self.state.borrow();
        let edges = st.manifests.get(&r.manifest_id).map(|m| &m.edges);
        let mut out = Vec::new();
        for c in &r.chunks {
            // SI-8: the manifest's own chunk; otherwise an edge of the manifest.
            let allowed =
                c.chunk_id.0 == r.manifest_id.0 || edges.is_some_and(|e| e.contains(&c.chunk_id));
            let data = st
                .chunks
                .get(&c.chunk_id)
                .filter(|_| allowed)
                .ok_or_else(|| problem(ErrorCode::NotFound, "chunk"))?;
            let bytes = if c.first_segment.is_some() || c.last_segment.is_some() {
                let rg = fsync_proto::storage::segment_byte_range(
                    data.len() as u64,
                    c.first_segment,
                    c.last_segment,
                )
                .ok_or_else(|| problem(ErrorCode::InvalidRequest, "range"))?;
                data[rg.start as usize..rg.end as usize].to_vec()
            } else {
                data.clone()
            };
            out.extend(fsync_proto::codec::Encode::to_cbor(
                &fsync_proto::api::ChunkRead {
                    chunk_id: c.chunk_id,
                    ciphertext: fsync_proto::codec::Bytes(bytes),
                },
            ));
        }
        Ok(cbor(out))
    }

    fn email_of_account(&self, a: &AccountId) -> String {
        self.state
            .borrow()
            .emails
            .iter()
            .find(|(_, x)| *x == a)
            .map(|(e, _)| e.clone())
            .unwrap_or_default()
    }

    /// The acceptance of `i`, unless its device was removed or its account was reset since
    /// (server.md S-9.9).
    fn live_acceptance(&self, i: &InviteId) -> Option<FakeAcceptance> {
        let st = self.state.borrow();
        let a = st.acceptances.get(i)?;
        if !st.emails.values().any(|x| *x == a.account) {
            return None;
        }
        let acc: fsync_proto::invite::Acceptance = from_slice(&a.raw).ok()?;
        st.accounts
            .get(&a.account)?
            .0
            .holds_key(&acc.device_id, &a.key)
            .then(|| a.clone())
    }

    fn invite_status(
        &self,
        sp: &FakeSpace,
        info: &fsync_proto::keyring::state::InviteInfo,
    ) -> fsync_proto::api::InviteStatus {
        use fsync_proto::api::InviteStatus;
        if info.completed_n.is_some() {
            InviteStatus::Completed
        } else if info.cancelled_n.is_some() {
            InviteStatus::Cancelled
        } else if info.invite.expires < self.now() / 1000 {
            InviteStatus::Expired
        } else if self.live_acceptance(&info.invite.invite_id).is_some() {
            let _ = sp;
            InviteStatus::Accepted
        } else {
            InviteStatus::Pending
        }
    }

    /// The space holding invite `i` and its public view.
    fn invite_public(
        &self,
        i: &InviteId,
    ) -> Result<(SpaceId, fsync_proto::api::InvitePublic), HttpResponse> {
        let st = self.state.borrow();
        for (s, sp) in &st.spaces {
            if let Some(info) = sp.keyring.invite_at(sp.keyring.len(), i) {
                let owner = sp.keyring.owner();
                let s = *s;
                let sp = sp.clone();
                drop(st);
                let status = self.invite_status(&sp, &info);
                return Ok((
                    s,
                    fsync_proto::api::InvitePublic {
                        invite_id: *i,
                        namespace: sp.keyring.namespace().to_string(),
                        namespace_name: None,
                        inviter_email: self.email_of_account(&owner),
                        role: info.invite.role,
                        expires_at: Time(info.invite.expires),
                        status,
                    },
                ));
            }
        }
        Err(problem(ErrorCode::NotFound, "invite"))
    }

    fn my_invites(&self, a: &AccountId) -> Vec<fsync_proto::api::MyInvite> {
        let email = self.email_of_account(a);
        let spaces: Vec<(SpaceId, FakeSpace)> = self
            .state
            .borrow()
            .spaces
            .iter()
            .map(|(s, sp)| (*s, sp.clone()))
            .collect();
        let mut out = Vec::new();
        for (s, sp) in spaces {
            for info in sp.keyring.invites_at(sp.keyring.len()) {
                if !fsync_proto::invite::emails_match(&info.invite.email, &email) {
                    continue;
                }
                let status = self.invite_status(&sp, &info);
                out.push(fsync_proto::api::MyInvite {
                    invite_id: info.invite.invite_id,
                    namespace: sp.keyring.namespace().to_string(),
                    namespace_name: None,
                    inviter_email: self.email_of_account(&sp.keyring.owner()),
                    role: info.invite.role,
                    expires_at: Time(info.invite.expires),
                    status,
                    space_id: s,
                    confidentiality: Some(sp.keyring.confidentiality()),
                });
            }
        }
        out
    }

    fn accept(&self, a: &AccountId, i: &InviteId, body: &[u8]) -> R {
        use fsync_proto::api::InviteStatus;
        let (s, p) = self.invite_public(i)?;
        let acc: fsync_proto::invite::Acceptance =
            from_slice(body).map_err(|_| problem(ErrorCode::InvalidRequest, "acceptance"))?;
        let accepted = || HttpResponse {
            status: 202,
            headers: vec![],
            body: b"{}".to_vec(),
        };
        let member = {
            let st = self.state.borrow();
            let k = &st.spaces[&s].keyring;
            k.member_at(k.len(), &MemberId::from(*a)).is_some()
        };
        if p.status != InviteStatus::Pending {
            let first = self.live_acceptance(i).filter(|f| f.account == *a);
            let first =
                first.and_then(|f| from_slice::<fsync_proto::invite::Acceptance>(&f.raw).ok());
            let current =
                p.status == InviteStatus::Accepted || p.status == InviteStatus::Completed && member;
            if current && first.is_some_and(|f| f.signed_body() == acc.signed_body()) {
                return Ok(accepted());
            }
            return Err(problem(ErrorCode::InviteUsed, "not pending"));
        }
        if acc.invite_id != *i || acc.space_id != s || acc.account_id != *a {
            return Err(problem(ErrorCode::InvalidRequest, "acceptance fields"));
        }
        let email = self.email_of_account(a);
        let st = self.state.borrow();
        let sp = &st.spaces[&s];
        let info = sp.keyring.invite_at(sp.keyring.len(), i).unwrap();
        if !fsync_proto::invite::emails_match(&info.invite.email, &email) {
            return Err(problem(ErrorCode::InviteEmailMismatch, "email"));
        }
        let chain = st
            .accounts
            .get(a)
            .map(|x| x.0.clone())
            .ok_or_else(|| problem(ErrorCode::NotFound, "account"))?;
        let dev = chain
            .device(&acc.device_id)
            .filter(|_| chain.holds_key(&acc.device_id, &acc.account_key_id))
            .filter(|_| {
                sp.keyring.confidentiality() == fsync_proto::Confidentiality::Plaintext
                    || chain
                        .key(&acc.account_key_id)
                        .is_some_and(|k| !k.plaintext_only())
            })
            .ok_or_else(|| problem(ErrorCode::KeyNotHeld, "device or key"))?;
        acc.verify(&dev.dsig_public)
            .map_err(|_| problem(ErrorCode::InvalidRequest, "signature"))?;
        drop(st);
        if member {
            let mut p = Problem::new(ErrorCode::InvalidRequest, "already a member");
            p.r#type.push_str(":already_member");
            return Err(problem_response(p));
        }
        let now = self.now() / 1000;
        self.state.borrow_mut().acceptances.insert(
            *i,
            FakeAcceptance {
                raw: body.to_vec(),
                account: *a,
                key: acc.account_key_id,
                at: now,
            },
        );
        Ok(accepted())
    }

    fn invites_admin(
        &self,
        a: &AccountId,
        s: &SpaceId,
    ) -> Result<Vec<fsync_proto::api::InviteAdmin>, HttpResponse> {
        let sp = self
            .state
            .borrow()
            .spaces
            .get(s)
            .cloned()
            .ok_or_else(|| problem(ErrorCode::NotFound, "space"))?;
        if !sp
            .keyring
            .role_at(sp.keyring.len(), &MemberId::from(*a))
            .is_some_and(|r| r.is_admin())
        {
            return Err(problem(ErrorCode::NotAdmin, "not admin"));
        }
        let mut out = Vec::new();
        for info in sp.keyring.invites_at(sp.keyring.len()) {
            let status = self.invite_status(&sp, &info);
            let acc = self.live_acceptance(&info.invite.invite_id);
            let created =
                |x: &AccountId| self.state.borrow().created_at.get(x).copied().unwrap_or(0);
            out.push(fsync_proto::api::InviteAdmin {
                invite_id: info.invite.invite_id,
                email: info.invite.email.clone(),
                role: info.invite.role,
                with_history: info.invite.with_history,
                expires_at: Time(info.invite.expires),
                status,
                acceptance: acc.map(|x| fsync_proto::api::AcceptanceInfo {
                    account_id: x.account,
                    account_key_id: x.key,
                    accepted_at: Time(x.at),
                    account_created_at: Time(created(&x.account)),
                    account_reset_at: None,
                    raw: B64(x.raw),
                }),
            });
        }
        Ok(out)
    }

    /// The reset of an account took effect: its identity is free for a new account. The
    /// chain stays readable, as on the real server.
    pub(crate) fn reset_account(&self, email: &str) {
        self.state.borrow_mut().emails.remove(email).unwrap();
    }

    /// Sets an upload quota (bytes) for every account.
    pub(crate) fn set_quota(&self, bytes: Option<u64>) {
        self.state.borrow_mut().quota = bytes;
    }

    /// Truncates the log of `s` below `oldest` (retention, spec 6.7).
    pub(crate) fn truncate(&self, s: &SpaceId, oldest: u64) {
        self.state.borrow_mut().spaces.get_mut(s).unwrap().oldest = oldest;
    }

    /// Removes a stored chunk (retention or a lost blob).
    pub(crate) fn drop_chunk(&self, c: &ChunkId) {
        self.state.borrow_mut().chunks.remove(c);
    }
}

fn summary(id: &SpaceId, sp: &FakeSpace, me: &AccountId) -> SpaceSummary {
    let k = sp.keyring.len();
    let rec = sp.keyring.member_at(k, &MemberId::from(*me));
    SpaceSummary {
        inventory_at: None,
        space_id: *id,
        namespace: sp.keyring.namespace().to_string(),
        owner: sp.keyring.owner(),
        parent: sp.keyring.parent(),
        role: rec
            .map(|r| r.role)
            .unwrap_or(fsync_proto::keyring::Role::Reader),
        checkpointer: rec.is_some_and(|r| r.checkpointer),
        seq: sp.log.len() as u64,
        head: sp.head(),
        keyring_n: k - 1,
        keyring_hash: sp.keyring.head_hash(),
        oldest_seq: sp.oldest,
        region: "default".into(),
    }
}

impl Transport for FakeServer {
    async fn http(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        if req.method == Method::Put
            && req.url.contains("/chunks?")
            && self.state.borrow().stall_uploads
        {
            let path = req.url.split('?').next().unwrap().to_owned();
            self.state.borrow_mut().log.push((req.method, path));
            return futures::future::pending().await;
        }
        loop {
            let hook = self.state.borrow().stall.clone();
            if !hook.is_some_and(|f| f(&req)) {
                break;
            }
            crate::testing::yield_now().await;
        }
        // Hooks are taken out while they run, so they may use the server themselves.
        let hook = self.state.borrow_mut().intercept.take();
        let intercepted = hook.as_ref().and_then(|f| f(&req));
        if self.state.borrow().intercept.is_none() {
            self.state.borrow_mut().intercept = hook;
        }
        let mut resp = match intercepted {
            Some(r) => r,
            None => match self.handle(&req) {
                Ok(r) | Err(r) => r,
            },
        };
        let date = crate::testing::fake::imf(self.now() / 1000);
        resp.headers.push(("date".into(), date));
        let hook = self.state.borrow_mut().tamper.take();
        if let Some(t) = &hook {
            t(&req, &mut resp);
        }
        if self.state.borrow().tamper.is_none() {
            self.state.borrow_mut().tamper = hook;
        }
        crate::testing::yield_now().await;
        let hook = self.state.borrow_mut().break_after.take();
        let broken = hook.as_ref().is_some_and(|f| f(&req));
        if self.state.borrow().break_after.is_none() {
            self.state.borrow_mut().break_after = hook;
        }
        if broken {
            return Err(TransportError::Broken("connection reset".into()));
        }
        Ok(resp)
    }

    type Realtime = FakeRt;

    async fn connect_realtime(&self, url: &str) -> Result<FakeRt, TransportError> {
        if self.state.borrow().upgrade_blocked {
            return Err(TransportError::Unavailable("upgrade blocked".into()));
        }
        if !self.state.borrow().realtime {
            return Err(TransportError::Unsupported);
        }
        if url != "wss://sync.test/api/v1/realtime" {
            return Err(TransportError::Unavailable(format!("bad url {url}")));
        }
        self.state.borrow_mut().rt_connects += 1;
        Ok(FakeRt {
            server: self.clone(),
            st: Rc::new(RefCell::new(RtState::default())),
        })
    }
}

#[derive(Default)]
struct RtState {
    out: std::collections::VecDeque<Vec<u8>>,
    pending_hello: Option<([u8; 32], [u8; 32], String)>,
    authed: Option<Tok>,
    subs: BTreeMap<SpaceId, (u64, u32)>,
    closed: bool,
}

/// A realtime connection to the fake server (API Realtime): handshake, SUBSCRIBE/ACK,
/// PING/PONG, and BATCHES/KEYRING pushes of anything newer than the subscribed position.
pub(crate) struct FakeRt {
    server: FakeServer,
    st: Rc<RefCell<RtState>>,
}

impl FakeRt {
    fn push(&self, id: u64, f: Frame) {
        self.st
            .borrow_mut()
            .out
            .push_back(fsync_proto::codec::Encode::to_cbor(&Message::new(id, f)));
    }

    fn pushes(&self) {
        let mut rt = self.st.borrow_mut();
        if rt.authed.is_none() {
            return;
        }
        let srv = self.server.state.borrow();
        if srv.suppress_pushes {
            return;
        }
        let mut out = Vec::new();
        for (s, (seq, kn)) in rt.subs.iter_mut() {
            let Some(sp) = srv.spaces.get(s) else {
                continue;
            };
            if (sp.entries.len() as u32) > *kn + 1 {
                let entries: Vec<KeyringEntry> = sp.entries[(*kn as usize + 1)..]
                    .iter()
                    .map(|e| from_slice(e).unwrap())
                    .collect();
                *kn = sp.entries.len() as u32 - 1;
                out.push(Frame::Keyring(KeyringPush {
                    entries,
                    space_id: *s,
                }));
            }
            if sp.log.len() as u64 > *seq {
                let records: Vec<LogRecord> = sp.log[(*seq as usize)..]
                    .iter()
                    .enumerate()
                    .map(|(i, (h, b))| LogRecord {
                        seq: *seq + i as u64 + 1,
                        head: *h,
                        batch: from_slice(b).unwrap(),
                    })
                    .collect();
                *seq = sp.log.len() as u64;
                out.push(Frame::Batches(Batches {
                    records,
                    space_id: *s,
                }));
            }
        }
        for f in out {
            rt.out
                .push_back(fsync_proto::codec::Encode::to_cbor(&Message::new(0, f)));
        }
    }
}

impl crate::host::RealtimeConnection for FakeRt {
    async fn send(&self, frame: Vec<u8>) -> Result<(), TransportError> {
        let m: Message = from_slice(&frame).map_err(|e| TransportError::Broken(e.to_string()))?;
        match m.frame {
            Frame::Hello(h) => {
                let server_nonce = rng::random32().unwrap();
                self.st.borrow_mut().pending_hello =
                    Some((h.client_nonce, server_nonce, h.session_token));
                self.push(m.id, Frame::Challenge(Challenge { server_nonce }));
            }
            Frame::Prove(p) => {
                let ph = self.st.borrow_mut().pending_hello.take();
                let tok = ph
                    .as_ref()
                    .and_then(|(_, _, t)| self.server.state.borrow().tokens.get(t).cloned());
                match (ph, tok) {
                    (Some((cn, sn, _)), Some(tok))
                        if tok.key.verify_connect_mac(&cn, &sn, &p.mac).is_ok() =>
                    {
                        let exp = Time(tok.expires_ms / 1000);
                        self.st.borrow_mut().authed = Some(tok);
                        self.push(m.id, Frame::Welcome(Welcome { expires: exp }));
                    }
                    _ => self.push(
                        m.id,
                        Frame::Reject(Problem::new(ErrorCode::Unauthorized, "prove")),
                    ),
                }
            }
            Frame::Subscribe(sub) => {
                let reject = {
                    let mut srv = self.server.state.borrow_mut();
                    let requests = srv.log.len();
                    srv.subscriptions.push((
                        self.server.clock.now.get(),
                        requests,
                        sub.spaces.clone(),
                    ));
                    srv.reject_subscriptions.pop_front()
                };
                if let Some(problem) = reject {
                    self.push(m.id, Frame::Reject(problem));
                    return Ok(());
                }
                for x in &sub.spaces {
                    self.st
                        .borrow_mut()
                        .subs
                        .insert(x.space_id, (x.seq, x.keyring_n));
                }
                self.push(m.id, Frame::Ack(Ack::default()));
            }
            Frame::Ping => self.push(m.id, Frame::Pong),
            _ => {}
        }
        Ok(())
    }

    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        loop {
            if self.st.borrow().closed {
                return Ok(None);
            }
            self.pushes();
            if let Some(f) = self.st.borrow_mut().out.pop_front() {
                return Ok(Some(f));
            }
            crate::testing::yield_now().await;
        }
    }

    async fn close(&self) {
        self.st.borrow_mut().closed = true;
    }
}

impl State {
    /// Number of spaces.
    pub(crate) fn spaces_len(&self) -> usize {
        self.spaces.len()
    }
}

impl FakeServer {
    /// Enables the realtime channel.
    pub(crate) fn enable_realtime(&self) {
        self.state.borrow_mut().realtime = true;
    }

    pub(crate) fn block_upgrades(&self, blocked: bool) {
        self.state.borrow_mut().upgrade_blocked = blocked;
    }

    /// Number of realtime connections opened.
    pub(crate) fn rt_connects(&self) -> u32 {
        self.state.borrow().rt_connects
    }
}

/// IMF-fixdate for the `Date` header.
pub(crate) fn imf(secs: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // civil_from_days (H. Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        DAYS[(days.rem_euclid(7)) as usize],
        d,
        MONTHS[(m - 1) as usize],
        y,
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn imf_roundtrip() {
        let s = super::imf(784_111_777);
        assert_eq!(s, "Sun, 06 Nov 1994 08:49:37 GMT");
        assert_eq!(crate::session::parse_http_date(&s), Some(784_111_777));
    }
}
