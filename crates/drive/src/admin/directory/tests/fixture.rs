//! Rows as the protocol writes them, without running each signed operation.
use fsync_crypto::{kem::KemKeyPair, sig::SigKeyPair};
use fsync_proto::{
    chain::{
        ChainBody, ChainEntry, CreateBody, DeviceKeys, PrimaryKey, Signer, state::AccountState,
    },
    codec::{Bytes, Encode, Encoder},
    ids::{self, AccountId, DeviceId, Hash32},
};
use fsync_server::WriteTx;

use super::*;

pub type Space = [u8; 16];

pub fn id(kind: u8, n: usize) -> Id {
    *blake3::hash(&[&[kind][..], &n.to_be_bytes()].concat()).as_bytes()
}

pub fn short(kind: u8, n: usize) -> [u8; 16] {
    id(kind, n)[..16].try_into().unwrap()
}

/// A real one-device chain. Copies only differ in account and services, so
/// a large directory does not need a key generation per account.
pub struct Chain {
    row: t::ChainStateRow,
    account: Id,
    pub device: [u8; 16],
}

impl Chain {
    pub fn new() -> Self {
        let kem = KemKeyPair::generate().unwrap();
        let primary = KemKeyPair::generate().unwrap();
        let sig = SigKeyPair::generate().unwrap();
        let bytes = |b: &[u8]| Bytes(b.to_vec());
        let device = ids::device_id(sig.public_key().as_bytes(), kem.public_key().as_bytes());
        let mut entry = ChainEntry {
            n: 0,
            sig: Bytes::default(),
            signer: Signer::Device(DeviceId(device.0)),
            body: ChainBody::Create(CreateBody {
                device: DeviceKeys {
                    label: "Laptop".into(),
                    device_id: device,
                    dkem_public: bytes(kem.public_key().as_bytes()),
                    dsig_public: bytes(sig.public_key().as_bytes()),
                },
                primary: PrimaryKey {
                    key_id: ids::key_id(primary.public_key().as_bytes()),
                    public: bytes(primary.public_key().as_bytes()),
                },
                machine_owner: None,
                master_public: Some(bytes(sig.public_key().as_bytes())),
                master_kem_public: Some(bytes(kem.public_key().as_bytes())),
            }),
            prev: Hash32::default(),
            suite: 1,
            account_id: AccountId::default(),
        };
        entry.sign(&sig).unwrap();
        let state = AccountState::genesis(&entry.to_cbor()).unwrap().0;
        Self {
            row: t::ChainStateRow {
                len: state.len(),
                head: state.head_hash().0,
                state: state.to_snapshot(),
            },
            account: state.account_id().0,
            device: device.0,
        }
    }

    pub fn put(&self, tx: &mut dyn WriteTx, account: Id, machines: &[(Id, &str, bool)]) {
        let mut row = self.row.clone();
        let at = row
            .state
            .windows(32)
            .position(|w| w == self.account)
            .unwrap();
        row.state[at..at + 32].copy_from_slice(&account);
        // The snapshot ends with its machines, initially an empty array.
        assert_eq!(row.state.pop(), Some(0x80));
        let mut tail = Encoder::new();
        let sorted: BTreeMap<_, _> = machines.iter().map(|m| (m.0, m)).collect();
        tail.array(sorted.len());
        for (id, (_, label, revoked)) in sorted {
            tail.array(4);
            tail.bytes(&id);
            tail.text(label);
            tail.u64(1);
            if *revoked {
                tail.u64(2);
            } else {
                tail.null();
            }
        }
        row.state.extend(tail.into_vec());
        t::chain_state::T
            .put(tx, &t::chain_state::key(&account), &row)
            .unwrap();
    }
}

pub fn person(n: usize) -> t::AccountRow {
    t::AccountRow {
        kind: AccountKind::Person,
        owner: None,
        issuer: "https://login.example.org".into(),
        subject: format!("subject-{n}"),
        email: format!("User{n}@example.org"),
        email_verified: true,
        unverified_email: None,
        plan: "standard".into(),
        created_ms: NOW - 1_000_000 + (n as Ms * 7919) % 9973,
        status: AccountStatus::Active,
        reset_requested_ms: None,
        reset_effective_ms: None,
        prior_reset_ms: None,
        master_blob: vec![SECRET; 1300],
        master_blob_updated_ms: NOW,
        quota_override: None,
    }
}

pub fn machine(n: usize, owner: Id) -> t::AccountRow {
    t::AccountRow {
        kind: AccountKind::Machine,
        owner: Some(owner),
        issuer: String::new(),
        subject: String::new(),
        email: String::new(),
        email_verified: false,
        master_blob: vec![],
        ..person(n)
    }
}

pub fn account(tx: &mut dyn WriteTx, id: Id, row: &t::AccountRow) {
    t::account::T.put(tx, &t::account::key(&id), row).unwrap();
}

pub fn space(tx: &mut dyn WriteTx, id: Space, owner: Id, ns: &str, active: bool) {
    let row = t::SpaceRow {
        confidentiality: Default::default(),
        namespace: ns.into(),
        owner,
        parent: None,
        region: "default".into(),
        status: if active { "active" } else { "deleted" }.into(),
        created_ms: NOW,
        deleted_ms: (!active).then_some(NOW),
        min_suite: 1,
    };
    t::space::T.put(tx, &t::space::key(&id), &row).unwrap();
    t::space_by_owner::T
        .put(tx, &t::space_by_owner::key(&owner, &id), &t::Empty {})
        .unwrap();
    if active {
        t::ns_spaces::T.add(tx, &t::ns_spaces::key(ns), 1).unwrap();
    }
    member(tx, id, owner, "person", "owner", None);
}

pub fn member(
    tx: &mut dyn WriteTx,
    space: Space,
    subject: Id,
    kind: &str,
    role: &str,
    expiry_ms: Option<Ms>,
) {
    let row = t::MemberRow {
        kind: kind.into(),
        role: role.into(),
        checkpointer: role == "owner",
        key_id: None,
        inherited: false,
        expiry_ms,
        writer_limit: (role == "writer").then_some(1 << 20),
        added_n: 1,
    };
    t::member::T
        .put(tx, &t::member::key(&space, &subject), &row)
        .unwrap();
    if kind != "link" {
        t::account_space::T
            .put(tx, &t::account_space::key(&subject, &space), &t::Empty {})
            .unwrap();
    }
}

pub fn used(tx: &mut dyn WriteTx, owner: Id, ns: &str, used: i64, reserved: i64) {
    t::ns_used::T
        .add(tx, &t::ns_used::key(&owner, ns), used)
        .unwrap();
    t::ns_reserved::T
        .add(tx, &t::ns_reserved::key(&owner, ns), reserved)
        .unwrap();
}

pub fn session(tx: &mut dyn WriteTx, account: Id, device: [u8; 16], n: usize, expires_ms: Ms) {
    let hash = id(b'T', n);
    let row = t::SessionRow {
        session_id: format!("session-{n}"),
        account_id: account,
        device_id: device,
        session_key: [SECRET; 32].into(),
        created_ms: NOW - 5000 - (n % 1000) as Ms,
        expires_ms,
        email: None,
    };
    t::session::T
        .put(tx, &t::session::key(&hash), &row)
        .unwrap();
    t::session_by_device::T
        .put(
            tx,
            &t::session_by_device::key(&account, &device, &hash),
            &t::Empty {},
        )
        .unwrap();
}

pub fn signin(tx: &mut dyn WriteTx, account: Id, device: [u8; 16], at: Ms) {
    let row = t::DeviceSigninRow {
        last_id_token_ms: at,
    };
    t::device_signin::T
        .put(tx, &t::device_signin::key(&account, &device), &row)
        .unwrap();
}

/// A verified manifest with a quota. Optionally unmetered by a signed grant.
pub fn manifest(tx: &mut dyn WriteTx, ns: &str, grant: Option<&SigKeyPair>) {
    use fsync_proto::{
        api::{AppManifest, GrantSigned},
        json::b64_encode,
    };
    let mut doc = json!({"namespace":ns,"name":"App","quota":"3MiB"});
    if let Some(key) = grant {
        doc["metering"] = json!("none");
        doc["grant"] = json!({"key_id":"test","expires":"2999-12-31","trusted":true,"sig":""});
        let parsed: AppManifest = serde_json::from_value(doc.clone()).unwrap();
        let signed = GrantSigned::from_manifest(&parsed).unwrap();
        let sig = key
            .sign(GrantSigned::SIG_CTX, &[&signed.to_cbor()])
            .unwrap();
        doc["grant"]["sig"] = json!(b64_encode(sig.as_bytes()));
    }
    let row = t::NsRow {
        fetched_ms: Some(NOW - 1000),
        attempt_ms: NOW - 1000,
        manifest_json: Some(doc.to_string()),
        verified: true,
        grant_sig_ok: grant.is_some(),
    };
    t::ns_manifest::T
        .put(tx, &t::ns_manifest::key(ns), &row)
        .unwrap();
}
