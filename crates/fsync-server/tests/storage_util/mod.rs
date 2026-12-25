//! Helpers of the storage integration tests: spaces and members seeded directly in the
//! metadata store (the storage calls need only the `space`/`member` rows and the account
//! chain, S-8), chunk uploads, edges, reads and usage over HTTP.
#![allow(dead_code)]

use fsync_crypto::chunk::chunk_id;
use fsync_proto::api::ChunkUpload;
use fsync_proto::codec::{Bytes as CBytes, Decoder, Encode};
use fsync_proto::ids::{ChunkId, Hash32};
use fsync_server::error::ApiError;
use fsync_server::store::tables::{self, Empty, HeadRow, MemberRow, SpaceRow};
use fsync_server::store::{ReadTx, WriteTx, run_read, run_write};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::common::{Acct, H, R, Sess};

pub const NS: &str = "org.example.drive";

/// Runs `f` in one write transaction of the test server's store.
pub async fn w<T: Send + 'static>(
    h: &H,
    f: impl FnMut(&mut dyn WriteTx) -> Result<T, ApiError> + Send + 'static,
) -> T {
    run_write(h.srv.server().state().meta.clone(), f)
        .await
        .unwrap()
}

/// Runs `f` in one read transaction.
pub async fn r<T: Send + 'static>(
    h: &H,
    f: impl FnMut(&mut dyn ReadTx) -> Result<T, ApiError> + Send + 'static,
) -> T {
    run_read(h.srv.server().state().meta.clone(), f)
        .await
        .unwrap()
}

/// A counter value.
pub async fn counter(h: &H, t: tables::CounterTable, key: Vec<u8>) -> i64 {
    r(h, move |tx| Ok(t.get(tx, &key)?)).await
}

/// An active space owned by `owner` in `ns` (rows of S-4.4 the storage calls read), with
/// the owner as a member holding its primary key.
pub async fn seed_space(h: &H, owner: &Acct, ns: &str) -> [u8; 16] {
    let s: [u8; 16] = fsync_crypto::rng::random32().unwrap()[..16]
        .try_into()
        .unwrap();
    let (o, ns, now, key) = (
        owner.id,
        ns.to_string(),
        h.now_ms(),
        owner.primary_key_id().0,
    );
    w(h, move |tx| {
        tables::space::T.put(
            tx,
            &tables::space::key(&s),
            &SpaceRow {
                confidentiality: Default::default(),
                namespace: ns.clone(),
                owner: o,
                parent: None,
                region: "default".into(),
                status: "active".into(),
                created_ms: now,
                deleted_ms: None,
                min_suite: 1,
            },
        )?;
        tables::space_head::T.put(
            tx,
            &tables::space_head::key(&s),
            &HeadRow {
                seq: 0,
                head: [0; 32],
                oldest_seq: 1,
                keyring_len: 2,
                keyring_hash: [0; 32],
                epoch: 0,
            },
        )?;
        tables::space_by_owner::T.put(tx, &tables::space_by_owner::key(&o, &s), &Empty {})?;
        tables::ns_spaces::T.add(tx, &tables::ns_spaces::key(&ns), 1)?;
        put_member(tx, &s, &o, "owner", key, None)?;
        Ok(())
    })
    .await;
    s
}

pub(super) fn put_member(
    tx: &mut dyn WriteTx,
    s: &[u8; 16],
    a: &[u8; 32],
    role: &str,
    key: [u8; 32],
    writer_limit: Option<u64>,
) -> Result<(), fsync_server::StoreError> {
    tables::member::T.put(
        tx,
        &tables::member::key(s, a),
        &MemberRow {
            kind: "person".into(),
            role: role.into(),
            checkpointer: false,
            key_id: Some(key),
            inherited: false,
            expiry_ms: None,
            writer_limit,
            added_n: 2,
        },
    )?;
    tables::account_space::T.put(tx, &tables::account_space::key(a, s), &Empty {})
}

/// Adds `who` to `space` with `role` and an optional writer limit.
pub async fn add_member(h: &H, space: [u8; 16], who: &Acct, role: &str, limit: Option<u64>) {
    let (a, key, role) = (who.id, who.primary_key_id().0, role.to_string());
    w(h, move |tx| {
        Ok(put_member(tx, &space, &a, &role, key, limit)?)
    })
    .await;
}

/// A chunk container of `len` bytes (content-free: the server never interprets it).
pub fn chunk(tag: u8, len: usize) -> (Vec<u8>, [u8; 32]) {
    let mut v: Vec<u8> = (0..len).map(|i| (i as u8) ^ tag).collect();
    if let Some(b) = v.first_mut() {
        *b = 1;
    }
    let id = chunk_id(&v);
    (v, id)
}

/// The `ChunkUpload` CBOR sequence of `cts`.
pub fn upload_body(cts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for ct in cts {
        out.extend(
            ChunkUpload {
                chunk_id: ChunkId(chunk_id(ct)),
                locality: Hash32([0x10; 32]),
                ciphertext: CBytes(ct.to_vec()),
            }
            .to_cbor(),
        );
    }
    out
}

pub fn sp(space: &[u8; 16]) -> String {
    hex::encode(space)
}

/// `POST …/reservations`.
pub async fn reserve_raw(h: &H, s: &Sess, space: &[u8; 16], bytes: u64) -> R {
    h.sjson(
        s,
        Method::POST,
        &format!("/v1/spaces/{}/reservations", sp(space)),
        &json!({ "bytes": bytes }),
    )
    .await
}

pub async fn reserve(h: &H, s: &Sess, space: &[u8; 16], bytes: u64) -> String {
    reserve_raw(h, s, space, bytes).await.ok()["reservation_id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// `PUT …/chunks?reservation=…` with a raw body.
pub async fn put_raw(h: &H, s: &Sess, space: &[u8; 16], rid: &str, body: Vec<u8>) -> R {
    h.sreq(
        s,
        Method::PUT,
        &format!("/v1/spaces/{}/chunks?reservation={rid}", sp(space)),
        body,
        Some("application/cbor-seq"),
    )
    .await
}

/// Reserves exactly the bytes of `cts` and uploads them; asserts success.
pub async fn upload(h: &H, s: &Sess, space: &[u8; 16], cts: &[&[u8]]) -> Value {
    let total: usize = cts.iter().map(|c| c.len()).sum();
    let rid = reserve(h, s, space, total.max(1) as u64).await;
    put_raw(h, s, space, &rid, upload_body(cts)).await.ok()
}

pub fn edges_hash(ids: &[[u8; 32]]) -> String {
    let v: Vec<ChunkId> = ids.iter().copied().map(ChunkId).collect();
    hex::encode(fsync_proto::ids::edges_hash(&v).0)
}

/// `POST …/manifests/{m}/edges`.
#[allow(clippy::too_many_arguments)]
pub async fn edges_raw(
    h: &H,
    s: &Sess,
    space: &[u8; 16],
    m: &[u8; 32],
    offset: u64,
    ids: &[[u8; 32]],
    fin: bool,
    hash: Option<String>,
) -> R {
    let mut v = json!({
        "offset": offset,
        "chunk_ids": ids.iter().map(hex::encode).collect::<Vec<_>>(),
        "final": fin,
    });
    if let Some(hh) = hash {
        v["edges_hash"] = Value::String(hh);
    }
    h.sjson(
        s,
        Method::POST,
        &format!(
            "/v1/spaces/{}/manifests/{}/edges",
            sp(space),
            hex::encode(m)
        ),
        &v,
    )
    .await
}

/// Registers the whole edge list of `m` in one final slice.
pub async fn register(h: &H, s: &Sess, space: &[u8; 16], m: &[u8; 32], ids: &[[u8; 32]]) {
    let v = edges_raw(h, s, space, m, 0, ids, true, Some(edges_hash(ids)))
        .await
        .ok();
    assert_eq!(v["state"], "ready");
}

/// `ref_manifest` as the commit path does it (S-9.4.4), for a space owned by `owner`.
pub async fn make_live(h: &H, owner: [u8; 32], space: [u8; 16], m: [u8; 32]) {
    w(h, move |tx| {
        fsync_server::domain::manifests::ref_manifest(tx, &owner, &space, &m)?;
        Ok(())
    })
    .await;
}

/// `POST …/chunks/read` with a JSON body.
pub async fn read_raw(h: &H, s: &Sess, space: &[u8; 16], body: &Value) -> R {
    h.sjson(
        s,
        Method::POST,
        &format!("/v1/spaces/{}/chunks/read", sp(space)),
        body,
    )
    .await
}

/// Decodes a `ChunkRead` CBOR sequence.
pub fn decode_reads(body: &[u8]) -> Vec<([u8; 32], Vec<u8>)> {
    let mut d = Decoder::new(body);
    let mut out = Vec::new();
    while !d.is_at_end() {
        let item: fsync_proto::api::ChunkRead = d.decode().unwrap();
        out.push((item.chunk_id.0, item.ciphertext.0));
    }
    out
}

/// `GET /v1/me/usage`.
pub async fn me_usage(h: &H, s: &Sess) -> Value {
    h.sget(s, "/v1/me/usage").await.ok()
}

/// `account.used` of `GET /v1/me/usage`.
pub async fn used(h: &H, s: &Sess) -> u64 {
    me_usage(h, s).await["account"]["used"].as_u64().unwrap()
}

/// The owner's `ns_used[O, ns]`.
pub async fn ns_used(h: &H, owner: &[u8; 32], ns: &str) -> i64 {
    counter(h, tables::ns_used::T, tables::ns_used::key(owner, ns)).await
}

/// Advances the shared clock by `days` and runs every worker once.
pub async fn advance_days(h: &H, days: u64) {
    h.advance_secs(days * 86_400);
    h.srv.run_maintenance_once().await;
}

/// A signed PUT written by hand over TCP: the head and the first `split`
/// body bytes are sent at once, the rest when `rest` is called. Returns the status.
pub struct SlowPut {
    sock: tokio::net::TcpStream,
    body: Vec<u8>,
    split: usize,
}

impl SlowPut {
    pub async fn start(h: &H, s: &Sess, target: &str, body: Vec<u8>, split: usize) -> SlowPut {
        Self::with_content_type(h, s, target, body, split, "application/cbor-seq").await
    }
    pub async fn with_content_type(
        h: &H,
        s: &Sess,
        target: &str,
        body: Vec<u8>,
        split: usize,
        content_type: &str,
    ) -> SlowPut {
        let ts = h.ts();
        let mac = s
            .key
            .request_mac("PUT", target, &fsync_crypto::session::body_hash(&body), ts);
        let base = h.url("");
        let hostport = base
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_string();
        let mut sock = tokio::net::TcpStream::connect(&hostport).await.unwrap();
        let head = format!(
            "PUT {target} HTTP/1.1\r\nHost: {hostport}\r\nAuthorization: FSync {}\r\n\
             FSync-Timestamp: {ts}\r\nFSync-Mac: {}\r\n\
             Content-Type: {content_type}\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n",
            s.token,
            fsync_proto::json::b64_encode(&mac),
            body.len()
        );
        sock.write_all(head.as_bytes()).await.unwrap();
        sock.write_all(&body[..split]).await.unwrap();
        sock.flush().await.unwrap();
        SlowPut { sock, body, split }
    }

    pub async fn rest(mut self) -> (u16, String) {
        self.sock.write_all(&self.body[self.split..]).await.unwrap();
        self.sock.flush().await.unwrap();
        self.response().await
    }

    /// Waits for the server to answer without sending the rest.
    pub async fn response(mut self) -> (u16, String) {
        let mut out = Vec::new();
        self.sock.read_to_end(&mut out).await.unwrap();
        let text = String::from_utf8_lossy(&out).to_string();
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        (status, text)
    }
}
