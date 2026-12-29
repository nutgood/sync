//! On-disk format vectors of the storage layer: `testvectors/server-store.json`.
//!
//! Pins the table catalogue (server.md S-3.1/S-4.4 ids and kinds), the key codec (S-4.1 as
//! amended by Implementation note server-store-1) and the CBOR encoding of row values
//! (S-4.3/S-4.5). Generated when absent; checked byte for byte on every run. Regenerate
//! deliberately with `FSYNC_REGEN_VECTORS=1`.

use std::path::PathBuf;

use fsync_server::store::tables::{self, *};
use fsync_server::store::{K, Table, TableKind};
use serde_json::{Value, json};

fn h(b: &[u8]) -> String {
    hex::encode(b)
}

fn row<V: serde::Serialize>(t: Table, v: &V) -> String {
    h(&encode_row(t, v).unwrap())
}

fn vectors() -> Value {
    let a = [0xA1u8; 32];
    let a2 = [0x02u8; 32];
    let s = [0x5Eu8; 16];
    let d = [0xD0u8; 16];
    let c = [0xC0u8; 32];
    let m = [0x3Au8; 32];

    let catalogue: Vec<Value> = Table::ALL
        .iter()
        .map(|t| {
            json!({
                "id": t.id(),
                "name": t.name(),
                "kind": match t.kind() { TableKind::Map => "map", TableKind::Counter => "counter" },
            })
        })
        .collect();

    let codec = json!([
        { "desc": "id16", "hex": h(&K::new().id(&s).into_vec()) },
        { "desc": "u16 0x0102", "hex": h(&K::new().u16(0x0102).into_vec()) },
        { "desc": "u32 7", "hex": h(&K::new().u32(7).into_vec()) },
        { "desc": "u64 2^40+1", "hex": h(&K::new().u64((1 << 40) + 1).into_vec()) },
        { "desc": "ms 1700000000000", "hex": h(&K::new().ms(1_700_000_000_000).into_vec()) },
        { "desc": "str \"\"", "hex": h(&K::new().str("").into_vec()) },
        { "desc": "str \"org.example\"", "hex": h(&K::new().str("org.example").into_vec()) },
        { "desc": "str \"a\\u0000b\"", "hex": h(&K::new().str("a\0b").into_vec()) },
        { "desc": "str \"é\"", "hex": h(&K::new().str("é").into_vec()) },
    ]);

    let keys = json!({
        "account(A)": h(&tables::account::key(&a)),
        "identity(iss, sub)": h(&tables::identity::key("https://issuer.example", "sub-1")),
        "chain(A, 3)": h(&tables::chain::key(&a, 3)),
        "session_by_device(A, D, token_hash)": h(&tables::session_by_device::key(&a, &d, &c)),
        "log(S, 9)": h(&tables::log::key(&s, 9)),
        "version(S, node_tag, 9, 2)": h(&tables::version::key(&s, &m, 9, 2)),
        "objection(S, 4, 9, A)": h(&tables::objection::key(&s, 4, 9, &a)),
        "invite_by_email(email, invite)": h(&tables::invite_by_email::key("bob@example.com", &d)),
        "owner_chunk_del(ms, O, C)": h(&tables::owner_chunk_del::key(1_700_000_000_000, &a, &c)),
        "medge(O, M, 5)": h(&tables::medge::key(&a, &m, 5)),
        "ns_used(O, ns)": h(&tables::ns_used::key(&a, "org.example.drive")),
        "reservation_expiry(ms, id)": h(&tables::reservation_expiry::key(1_700_000_086_400, "r_AAAAAAAAAAAAAAAAAAAAAA")),
        "object_reap(ms, object)": h(&tables::object_reap::key(10, &c)),
        "idem_expiry(ms, scope, key)": h(&tables::idem_expiry::key(5, "acct", "k")),
    });

    let rows = json!({
        "empty": row(Table::EmailIndex, &Empty {}),
        "account": row(Table::Account, &AccountRow {
            kind: AccountKind::Machine,
            owner: Some(a2),
            issuer: String::new(),
            subject: String::new(),
            email: "ops@example.com".into(),
            email_verified: false,
            unverified_email: None,
            plan: "standard".into(),
            created_ms: 1_700_000_000_000,
            status: AccountStatus::Active,
            reset_requested_ms: None,
            reset_effective_ms: None,
            prior_reset_ms: None,
            master_blob: vec![],
            master_blob_updated_ms: 0,
            quota_override: Some(1 << 30),
        }),
        "identity": row(Table::Identity, &IdentityRow { account_id: a }),
        "chain_state": row(Table::ChainState, &ChainStateRow { len: 2, head: c, state: vec![1, 2, 3] }),
        "session": row(Table::Session, &SessionRow {
            session_id: "s_AAAAAAAAAAAAAAAAAAAAAA".into(),
            account_id: a,
            device_id: d,
            session_key: m.into(),
            created_ms: 1,
            expires_ms: 3_600_001,
            email: Some("a@example.com".into()),
        }),
        "space": row(Table::Space, &SpaceRow {
            confidentiality: Default::default(),
            namespace: "org.example.drive".into(),
            owner: a,
            parent: None,
            region: "default".into(),
            status: "active".into(),
            created_ms: 7,
            deleted_ms: None,
            min_suite: 1,
        }),
        "space_head": row(Table::SpaceHead, &HeadRow {
            seq: 10, head: c, oldest_seq: 1, keyring_len: 3, keyring_hash: m, epoch: 2,
        }),
        "log": row(Table::Log, &LogRow {
            head: c, committed_ms: 9, account_id: a, device_id: d, batch: vec![0xA5, 0x01],
        }),
        "member": row(Table::Member, &MemberRow {
            kind: "link".into(),
            role: "reader".into(),
            checkpointer: false,
            key_id: None,
            inherited: true,
            expiry_ms: Some(86_400_000),
            writer_limit: None,
            added_n: 4,
        }),
        "version": row(Table::Version, &VersionRow {
            derivatives: vec![],
            author: None,
            kind: "tombstone".into(),
            version_id: m,
            parents: vec![c, a],
            manifest_id: None,
            committed_ms: 11,
            superseded: true,
        }),
        "invite": row(Table::Invite, &InviteRow {
            space_id: s,
            email: "Bob@Example.com".into(),
            email_lc: "bob@example.com".into(),
            role: "writer".into(),
            with_history: true,
            expires_ms: 100,
            self_delivered: false,
            status: "accepted".into(),
            inviter: a,
            keyring_n: 2,
            acceptance: Some(AcceptanceRec { raw: vec![0x80], account_id: a2, account_key_id: c, accepted_ms: 50 }),
            sent_count: 1,
            last_sent_ms: Some(10),
        }),
        "blob": row(Table::Blob, &BlobRow { placement:None, size: 4_326_434, owners: 1, object: None }),
        "blob_with_object": row(Table::Blob, &BlobRow { placement:None, size: 4_326_434, owners: 1, object: Some(c) }),
        "object_reap": row(Table::ObjectReap, &ObjectReapRow { placement:None, pending: true, attempts: 0 }),
        "owner_chunk": row(Table::OwnerChunk, &OwnerChunkRow {
            size: 65_552, space_id: s, namespace: "org.example.drive".into(), writer: a2,
            staged_ms: 12, del_ms: None,
        }),
        "mstate": row(Table::Mstate, &MStateRow {
            edges_hash: c, received: 5_000, complete: false, live: false, space_id: s, created_ms: 13,
        }),
        "reservation": row(Table::Reservation, &ReservationRow {
            space_id: s, owner: a, namespace: "org.example.drive".into(), writer: a2,
            bytes: 1 << 30, consumed: 0, expires_ms: 86_400_000,
        }),
        "ns_manifest": row(Table::NsManifest, &NsRow {
            fetched_ms: Some(1), attempt_ms: 1, manifest_json: Some("{}".into()),
            verified: true, grant_sig_ok: false,
        }),
        "idem": row(Table::Idem, &IdemRow {
            req_hash: c, status: 201, content_type: "application/json".into(),
            body: b"{}".to_vec(), at_ms: 14,
        }),
    });

    json!({
        "description": "fsync-server storage layer on-disk format (server.md S-3.1, S-4.1 + Implementation note server-store-1, S-4.3, S-4.5)",
        "tables": catalogue,
        "key_codec": codec,
        "keys": keys,
        "rows_cbor": rows,
    })
}

/// server.md S-4.1/S-4.3/S-4.4: the storage format is pinned by
/// `testvectors/server-store.json`.
#[test]
fn server_store_vectors() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testvectors/server-store.json");
    let got = vectors();
    let regen = std::env::var_os("FSYNC_REGEN_VECTORS").is_some();
    if regen || !path.exists() {
        let mut text = serde_json::to_string_pretty(&got).unwrap();
        text.push('\n');
        std::fs::write(&path, text).unwrap();
    }
    let on_disk: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        on_disk,
        got,
        "storage format changed; see {}",
        path.display()
    );

    // Spot checks that pin the vectors to the design text, independent of the file.
    assert_eq!(got["rows_cbor"]["empty"], "a0", "S-4.3: {{}} is 0xa0");
    assert_eq!(
        got["key_codec"][2]["hex"], "00000007",
        "S-4.1: u32 big-endian"
    );
    assert_eq!(
        got["key_codec"][7]["hex"], "6100ff620000",
        "S-4.1 + server-store-1: NUL escaped as 00 ff, terminator 00 00"
    );
    assert_eq!(got["tables"][64]["name"], "log_head");
    assert_eq!(got["tables"][64]["id"], 65);
    assert_eq!(
        got["tables"][71],
        json!({"id": 72, "kind": "map", "name": "reference"})
    );
}
