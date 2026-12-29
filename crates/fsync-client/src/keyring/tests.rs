//! Keyring verification tests (client.md C-8.1, C-8.2, C-8.4, C-5.3 item 1; spec 7.3).

use std::rc::Rc;
use std::sync::Arc;

use fsync_crypto::kem::KemKeyPair;
use fsync_crypto::secret::{KeySeed, SpaceEpochKey};
use fsync_crypto::wrap::{KemWrapAd, kem_wrap};
use fsync_proto::codec::{Bytes, Encode};
use fsync_proto::ids::{EntryHash, HEAD_0, Head, MemberId};
use fsync_proto::keyring::{
    KeyWrap, KeyringBody, KeyringEntry, MemberAdd, MemberBody, MemberKind, MemberRecord, Role,
    WrapType,
};
use pollster::block_on;

use super::*;
use crate::api::testing::ScriptedTransport;
use crate::error::TamperCheck;
use crate::host::Method;
use crate::inner::{Inner, SpaceCell};
use crate::keyring::build::{EpochSecrets, epoch_body, sign_entry};
use crate::store::{SpaceRecord, epoch_key, table};
use crate::testing::fixtures::{AccountFixture, EpochSpec, SpaceFixture, install, test_inner};

#[test]
fn only_the_owner_enables_tree_v2_once_and_preserves_unrelated_engine_minima() {
    use crate::keyring::change::{Built, Draft, run};
    use fsync_proto::op::TREE_ENGINE;
    let (server, owner, space) = crate::objects::tests::setup("owner@example.org");
    let (writer, copy) = crate::invites::tests::join(&server, &owner, &space, "writer@example.org");
    block_on(async {
        let cell = space.cell().unwrap();
        let policy = || cell.view().unwrap().state.current_policy().min_engine;
        space.mkdir("/ordinary").await.unwrap();
        space.flush().await.unwrap();
        assert!(!policy().contains_key(TREE_ENGINE));
        assert!(matches!(
            copy.enable_tree_v2().await,
            Err(crate::Error::InvalidArgument(_))
        ));
        run(&space.inner, space.id(), false, async |inner, _| {
            let mut draft = Draft::of(&cell)?;
            let mut change = draft.state.current_policy();
            change.min_engine.insert("other-editor".into(), 18);
            draft.push(
                inner,
                KeyringBody::Policy(change),
                inner.ready_identity()?.as_ref(),
            )?;
            Ok(Built {
                drafts: vec![draft],
                batches: vec![],
            })
        })
        .await
        .unwrap();
        let before = cell.view().unwrap().state.len();
        space.enable_tree_v2().await.unwrap();
        space.enable_tree_v2().await.unwrap();
        assert_eq!(cell.view().unwrap().state.len(), before + 1);
        assert_eq!(policy()["other-editor"], 18);
        assert_eq!(policy()[TREE_ENGINE], 2);
        space.mkdir("/enabled").await.unwrap();
        space.flush().await.unwrap();
        writer.flush().await.unwrap();
        copy.enable_tree_v2().await.unwrap();
        assert!(copy.node("/enabled").await.unwrap().is_some());
    });
}

async fn require_future_engine(space: &crate::Space) {
    use crate::keyring::change::{Built, Draft, run};
    let cell = space.cell().unwrap();
    run(&space.inner, space.id(), false, async |inner, _| {
        let mut draft = Draft::of(&cell)?;
        let mut change = draft.state.current_policy();
        change.min_engine.insert(
            fsync_proto::op::TREE_ENGINE.into(),
            fsync_tree::ENGINE_VERSION + 1,
        );
        draft.push(
            inner,
            KeyringBody::Policy(change),
            inner.ready_identity()?.as_ref(),
        )?;
        Ok(Built {
            drafts: vec![draft],
            batches: vec![],
        })
    })
    .await
    .unwrap();
}

#[test]
fn a_future_engine_pauses_cached_directories_but_other_spaces_still_sync() {
    let (server, client, space) = crate::objects::tests::setup("owner@example.org");
    block_on(async {
        space.mkdir("/draft").await.unwrap();
        space.flush().await.unwrap();
        let _cached = space.directory().await.unwrap();
        require_future_engine(&space).await;
        assert_eq!(client.status().pending_batches, 0);
        assert_eq!(client.status().update_required, [space.id()].into());
        assert_eq!(space.status(), crate::SpaceStatus::UnsupportedEngine);
        assert!(matches!(
            space.directory().await,
            Err(crate::Error::UnsupportedEngine)
        ));
        assert!(matches!(
            space.mkdir("/unsafe").await,
            Err(crate::Error::UnsupportedEngine)
        ));
        // If we cannot prove the name is unused, do not silently create
        // another root. Explicit creation and known spaces remain available.
        assert!(matches!(
            client.space("unknown").await,
            Err(crate::Error::UnsupportedEngine)
        ));
        let other = client.create_space("other").await.unwrap();
        other.mkdir("/ok").await.unwrap();
        other.flush().await.unwrap();
        assert!(other.pending().await.unwrap().is_empty());
    });
    let cold = crate::testing::flows::second_device(&server, &client, "owner@example.org");
    block_on(async {
        let other = cold.space("other").await.unwrap();
        assert!(other.node("/ok").await.unwrap().is_some());
        assert!(matches!(
            cold.space("files").await,
            Err(crate::Error::UnsupportedEngine)
        ));
        assert_eq!(cold.status().update_required, [space.id()].into());
    });
}

#[test]
fn manual_retry_preserves_the_pins_and_wakes_the_sync_loop() {
    let (_server, client, space) = crate::objects::tests::setup("owner@example.org");
    block_on(async {
        let id = space.id();
        let cell = space.cell().unwrap();
        let pinned = cell.rec();
        let mut rx = client.inner.wake_rx.borrow_mut().take().unwrap();
        while rx.try_recv().is_ok() {}
        // This finding could be saved by a previous release after losing
        // contact with the parent. Only the host can request a retry.
        let report = crate::TamperReport::space(
            id,
            TamperCheck::KeyringRule,
            "parent wrap names no mount key of the parent",
        );
        crate::log::fault_space(&client.inner, &cell, report)
            .await
            .unwrap();
        assert!(rx.try_recv().is_err());
        assert_eq!(client.status().faulted, [id]);
        client.clear_fault(id).await.unwrap();
        assert_eq!(cell.rec(), pinned);
        assert_eq!(rx.try_recv().unwrap(), crate::inner::Wake::Refresh);
        // A repeated button press cannot queue another full refresh.
        client.clear_fault(id).await.unwrap();
        assert!(rx.try_recv().is_err());
    });
}

#[test]
fn a_verification_fault_takes_precedence_over_a_required_update() {
    let (_server, client, space) = crate::objects::tests::setup("owner@example.org");
    block_on(async {
        require_future_engine(&space).await;
        let id = space.id();
        let report = crate::TamperReport::space(id, TamperCheck::NotExtending, "unexpected head");
        crate::log::fault_space(&client.inner, &space.cell().unwrap(), report)
            .await
            .unwrap();
        assert_eq!(client.status().faulted, [id]);
        assert!(client.status().update_required.is_empty());
        assert!(matches!(space.status(), crate::SpaceStatus::Faulted(_)));
        client.clear_fault(id).await.unwrap();
        assert!(client.status().faulted.is_empty());
        assert_eq!(client.status().update_required, [id].into());
        assert_eq!(space.status(), crate::SpaceStatus::UnsupportedEngine);
    });
}

#[test]
fn update_status_follows_verified_policy_and_preserves_offline_writes_on_reopen() {
    use crate::store::memory::MemoryStore;
    use crate::testing::flows::{open, second_device, server, signed_up};
    use crate::{Event, PutOptions, PutSource};

    let email = "updates@example.org";
    let server = server();
    let store = MemoryStore::new();
    let client = open(&server, &store, email, "original");
    signed_up(&client);
    let space = block_on(client.create_space("files")).unwrap();
    block_on(client.flush()).unwrap();
    let peer = second_device(&server, &client, email);
    let other = block_on(peer.space("files")).unwrap();
    let id = space.id();
    let bytes = b"created while offline".to_vec();
    block_on(space.put(
        "/draft.txt",
        PutSource::Bytes(bytes.clone()),
        PutOptions::default(),
    ))
    .unwrap();
    let intent = block_on(space.pending()).unwrap()[0].intent;
    let mut events = client.events();
    block_on(require_future_engine(&other));
    assert!(client.status().update_required.is_empty());
    // A policy change need not advance the log. Notify observers even if
    // the outbox and the connection stay exactly the same.
    block_on(crate::sync_loop::catch_up(
        &client.inner,
        &space.cell().unwrap(),
    ))
    .unwrap();
    let status = client.status();
    assert_eq!(status.update_required, [id].into());
    assert_eq!(status.pending_batches, 1);
    assert!(status.faulted.is_empty() && status.blocked.is_empty());
    let notified = std::iter::from_fn(|| events.try_next())
        .any(|e| matches!(e, Event::StatusChanged(s) if s.update_required.contains(&id)));
    assert!(notified);
    drop(space);
    drop(client);

    let restored = open(&server, &store, email, "original");
    assert_eq!(restored.status().update_required, [id].into());
    assert_eq!(restored.status().pending_batches, 1);
    assert_eq!(
        block_on(restored.export_pending_files(id, intent)).unwrap()[0].1,
        bytes
    );
    // Only followed spaces count. Listing a cached space again must recover
    // the warning even when there are no new keyring entries to fetch.
    server.set_intercept(|req| {
        (req.method == Method::Get && req.url.contains("/v1/spaces?")).then(|| {
            crate::host::HttpResponse {
                status: 200,
                headers: vec![("content-type".into(), "application/json".into())],
                body: br#"{"items":[],"next":null}"#.to_vec(),
            }
        })
    });
    block_on(restored.spaces()).unwrap();
    assert!(restored.status().update_required.is_empty());
    assert_eq!(restored.status().pending_batches, 1);
    server.set_intercept(|_| None);
    block_on(restored.spaces()).unwrap();
    assert_eq!(restored.status().update_required, [id].into());
}

struct Env {
    acct: AccountFixture,
    sp: SpaceFixture,
    inner: Rc<Inner>,
    t: ScriptedTransport,
}

impl Env {
    fn new() -> Env {
        let acct = AccountFixture::new("dev");
        let sp = SpaceFixture::new(&acct);
        let t = ScriptedTransport::new();
        let inner = test_inner(t.clone());
        install(&inner, &acct);
        inner.api.sessions.install_for_test("tok", [5; 32]);
        inner
            .chains
            .borrow_mut()
            .insert(acct.account_id, Arc::new(acct.chain()));
        let rec = SpaceRecord::new("org.example.app".into(), acct.account_id, None);
        inner
            .spaces
            .borrow_mut()
            .insert(sp.space_id, SpaceCell::new(sp.space_id, rec));
        Env { acct, sp, inner, t }
    }

    fn cell(&self) -> Rc<SpaceCell> {
        self.inner.space_cell(&self.sp.space_id).unwrap()
    }

    fn commit(&self, raw: &[Vec<u8>]) -> Result<bool, Error> {
        let cell = self.cell();
        block_on(async {
            let _g = cell.state.lock().await;
            let r = verify_and_commit(&self.inner, &cell, raw).await;
            crate::log::guard(&self.inner, &cell, r).await
        })
    }

    fn check(&self, r: Result<bool, Error>) -> TamperCheck {
        match r {
            Err(Error::Tamper(rep)) => rep.check,
            other => panic!("expected tamper, got {other:?}"),
        }
    }

    fn add_stranger(&self, stranger: &AccountFixture) {
        self.inner
            .chains
            .borrow_mut()
            .insert(stranger.account_id, Arc::new(stranger.chain()));
    }
}

fn reencode_unsigned(mut e: KeyringEntry, f: impl FnOnce(&mut KeyringEntry)) -> Vec<u8> {
    f(&mut e);
    e.to_cbor()
}

/// A with-history `member` add of `who` as a writer (wraps the current SEK to its primary).
fn member_add(sp: &SpaceFixture, signer: &AccountFixture, who: &AccountFixture) -> KeyringEntry {
    let record = MemberRecord {
        kind: MemberKind::Person,
        link: None,
        role: Role::Writer,
        key_id: fsync_proto::ids::key_id(who.primary.public_key().as_bytes()),
        member: MemberId::from(who.account_id),
        expires: None,
        key_gen: 0,
        chain_len: who.chain().len(),
        inherited: false,
        byte_limit: None,
        first_epoch: 0,
        checkpointer: false,
    };
    let e = (sp.seks.len() - 1) as u32;
    let ad = KemWrapAd::EpochKeyToMember {
        space_id: sp.space_id.0,
        epoch: e,
        member: record.member.0,
        key_id: record.key_id.0,
        key_gen: 0,
    };
    let wrapped = kem_wrap(
        who.primary.public_key(),
        sp.seks[e as usize].expose_secret(),
        &ad,
    )
    .unwrap();
    sign_entry(
        sp.position(0, HEAD_0),
        KeyringBody::Member(MemberBody::Add(MemberAdd {
            wraps: vec![KeyWrap {
                r#type: WrapType::Sek,
                epoch: e,
                wrapped: Bytes(wrapped),
            }],
            record,
            invite_id: None,
        })),
        &signer.keyring_signer(),
    )
    .unwrap()
}

/// spec 7.3 / C-8.2 / C-5.3 item 1: genesis and epoch 0 verify; the pin, keyring rows
/// and the obtainable epoch key are committed together.
#[test]
fn verifies_new_space() {
    let env = Env::new();
    assert!(env.commit(&env.sp.raw()).unwrap());
    let rec = env.cell().rec();
    assert_eq!(rec.keyring_n, 1);
    assert_eq!(rec.keyring_hash, env.sp.entries[1].hash());
    assert_eq!(rec.owner, env.acct.account_id);
    let s = env.sp.space_id;
    block_on(async {
        assert_eq!(
            env.inner
                .db
                .scan_prefix(table::KEYRING, &s.0)
                .await
                .unwrap()
                .len(),
            2
        );
        let k = env
            .inner
            .db
            .get(table::EPOCH_KEY, &epoch_key(&s, 0))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(k.as_slice(), env.sp.sek0.expose_secret());
    });
    // Reload from table 6 (C-8.3).
    let v = block_on(load_view(&env.inner, &s)).unwrap().unwrap();
    assert_eq!(v.state.len(), 2);
}

/// C-8.2: a modified entry fails its signature (`KeyringSignature`).
#[test]
fn tampered_signature() {
    let env = Env::new();
    let bad = reencode_unsigned(env.sp.entries[1].clone(), |e| e.sig.0[20] ^= 1);
    let raw = vec![env.sp.raw()[0].clone(), bad];
    assert_eq!(env.check(env.commit(&raw)), TamperCheck::KeyringSignature);
    assert!(env.cell().is_faulted());
}

/// C-8.2: a broken `prev` chain (`KeyringChain`), out-of-order and replayed entries.
#[test]
fn chain_order_and_replay() {
    let env = Env::new();
    let raw = env.sp.raw();
    // Epoch 0 before genesis.
    assert!(matches!(
        env.commit(&[raw[1].clone(), raw[0].clone()]),
        Err(Error::Tamper(_))
    ));
    let env = Env::new();
    let raw = env.sp.raw();
    // Genesis twice.
    let r = env.commit(&[raw[0].clone(), raw[0].clone()]);
    assert_eq!(env.check(r), TamperCheck::KeyringChain);
}

/// C-8.2: entries of another space (genesis mismatch) are `WrongSpace`.
#[test]
fn wrong_space() {
    let env = Env::new();
    let other = SpaceFixture::new(&env.acct);
    assert_eq!(env.check(env.commit(&other.raw())), TamperCheck::WrongSpace);
}

/// C-8.2: truncated entries are `NonCanonical`.
#[test]
fn truncated_entry() {
    let env = Env::new();
    let mut raw = env.sp.raw();
    let l = raw[1].len();
    raw[1].truncate(l - 5);
    assert_eq!(env.check(env.commit(&raw)), TamperCheck::NonCanonical);
}

/// spec 7.3 / C-8.2: an entry signed by a non-admin is `KeyringAuthority`.
#[test]
fn authority() {
    let env = Env::new();
    assert!(env.commit(&env.sp.raw()).unwrap());
    let stranger = AccountFixture::new("x");
    env.add_stranger(&stranger);
    let secrets = EpochSecrets {
        sek: SpaceEpochKey::generate().unwrap(),
        stk: env.sp.stk.clone(),
        dk: env.sp.dk.clone(),
        mount_seed: KeySeed::generate().unwrap(),
    };
    let body = epoch_body(
        &env.sp.space_id,
        1,
        &secrets,
        &[env.acct.primary_recipient()],
        Some(&env.sp.sek0),
        None,
    )
    .unwrap();
    let e = sign_entry(
        env.sp.position(0, HEAD_0),
        KeyringBody::Epoch(body),
        &stranger.keyring_signer(),
    )
    .unwrap();
    assert_eq!(
        env.check(env.commit(&[e.to_cbor()])),
        TamperCheck::KeyringAuthority
    );
}

/// C-8.2 (L2, client): a member record naming a key generation absent from the subject's
/// chain is `KeyringRule`.
#[test]
fn account_key_reference() {
    let env = Env::new();
    let chain = env.acct.chain();
    let mut r = env.acct.primary_recipient();
    r.key_gen = 3;
    let ns = crate::keyring::build::new_space(
        fsync_proto::Confidentiality::E2ee,
        "org.example.app",
        &env.acct.keyring_signer(),
        &r,
        chain.len(),
    )
    .unwrap();
    let cell = SpaceCell::new(
        ns.space_id,
        SpaceRecord::new("org.example.app".into(), env.acct.account_id, None),
    );
    env.inner
        .spaces
        .borrow_mut()
        .insert(ns.space_id, cell.clone());
    let raw = vec![ns.genesis.to_cbor(), ns.epoch0.to_cbor()];
    // The signer's device is not seen holding generation 3: the chain is refetched once.
    let chain_body: Vec<u8> = env.acct.entries.iter().flatten().copied().collect();
    env.t.expect(Method::Get, "/chain", 200, chain_body);
    env.t.expect(Method::Get, "/chain", 200, Vec::new());
    let r = block_on(verify_and_commit(&env.inner, &cell, &raw));
    // The signer's own record names a generation its device never held: rejected by the
    // proto key-holding check (`DeviceNotValid`) before the reference check (`KeyringRule`).
    assert!(
        matches!(&r, Err(Error::Tamper(t))
            if matches!(t.check, TamperCheck::KeyringRule | TamperCheck::DeviceNotValid)),
        "{r:?}"
    );
}

/// C-8.2: a removal run is not pinned until its epoch entry arrives; then the whole run
/// settles together.
#[test]
fn removal_run_waits_for_epoch() {
    let mut env = Env::new();
    assert!(env.commit(&env.sp.raw()).unwrap());
    let stranger = AccountFixture::new("x");
    env.add_stranger(&stranger);
    let add = member_add(&env.sp, &env.acct, &stranger);
    env.sp.entries.push(add.clone());
    assert!(env.commit(&[add.to_cbor()]).unwrap());
    assert_eq!(env.cell().rec().keyring_n, 2);
    // Removal alone: verified but not pinned.
    let rm = sign_entry(
        env.sp.position(0, HEAD_0),
        KeyringBody::Member(MemberBody::Remove {
            member: MemberId::from(stranger.account_id),
        }),
        &env.acct.keyring_signer(),
    )
    .unwrap();
    env.sp.entries.push(rm.clone());
    assert!(!env.commit(&[rm.to_cbor()]).unwrap());
    assert_eq!(env.cell().rec().keyring_n, 2);
    // With its epoch (new mount key, wraps only to the remaining member).
    let mount = KemKeyPair::generate().unwrap();
    let secrets = EpochSecrets {
        sek: SpaceEpochKey::generate().unwrap(),
        stk: env.sp.stk.clone(),
        dk: env.sp.dk.clone(),
        mount_seed: mount.seed().clone(),
    };
    let body = epoch_body(
        &env.sp.space_id,
        1,
        &secrets,
        &[env.acct.primary_recipient()],
        Some(&env.sp.sek0),
        Some(mount.public_key().as_bytes()),
    )
    .unwrap();
    let ep = sign_entry(
        env.sp.position(0, HEAD_0),
        KeyringBody::Epoch(body),
        &env.acct.keyring_signer(),
    )
    .unwrap();
    assert!(env.commit(&[rm.to_cbor(), ep.to_cbor()]).unwrap());
    assert_eq!(env.cell().rec().keyring_n, 4);
    // The new epoch's key is obtainable and persisted.
    let k = block_on(
        env.inner
            .db
            .get(table::EPOCH_KEY, &epoch_key(&env.sp.space_id, 1)),
    )
    .unwrap()
    .unwrap();
    assert_eq!(k.as_slice(), secrets.sek.expose_secret());
}

/// C-8.2 anchor check (C-22 SI-24): entries anchored beyond the verified log leave an
/// `anchor_check` row; one anchored inside it must name the verified head.
#[test]
fn anchor_rows() {
    let mut env = Env::new();
    assert!(env.commit(&env.sp.raw()).unwrap());
    // A checkpoint-free entry anchored at seq 4 (beyond the empty verified log).
    let stranger = AccountFixture::new("x");
    env.add_stranger(&stranger);
    let mut add = member_add(&env.sp, &env.acct, &stranger);
    add.log_seq = 4;
    add.log_head = Head([4; 32]);
    add.sign(&env.acct.device.sig).unwrap();
    env.sp.entries.push(add.clone());
    assert!(env.commit(&[add.to_cbor()]).unwrap());
    let rows = block_on(
        env.inner
            .db
            .scan_prefix(table::ANCHOR_CHECK, &env.sp.space_id.0),
    )
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, vec![4; 32]);

    // Inside the verified log with another head: KeyringFork.
    let env = Env::new();
    assert!(env.commit(&env.sp.raw()).unwrap());
    let cell = env.cell();
    let mut rec = cell.rec();
    rec.seq = 2;
    rec.head = Head([2; 32]);
    *cell.rec.borrow_mut() = rec;
    let mut b = crate::host::WriteBatch::default();
    b.put(
        table::LOG_HEAD,
        crate::store::seq_key(&env.sp.space_id, 1),
        vec![1; 32],
    );
    block_on(env.inner.db.commit(b)).unwrap();
    let mut add = member_add(&env.sp, &env.acct, &stranger);
    add.log_seq = 1;
    add.log_head = Head([9; 32]);
    add.sign(&env.acct.device.sig).unwrap();
    env.add_stranger(&stranger);
    assert_eq!(
        env.check(env.commit(&[add.to_cbor()])),
        TamperCheck::KeyringFork
    );
}

/// C-8.1 steps 2–3: a resumed fetch must start with the pinned entry (fork otherwise); an
/// empty answer is a rollback; summaries below or beside the pin likewise.
#[test]
fn fetch_pin_checks() {
    let env = Env::new();
    assert!(env.commit(&env.sp.raw()).unwrap());
    // Empty response.
    env.t
        .expect(Method::Get, "/keyring?after=0", 200, Vec::new());
    let cell = env.cell();
    let r = block_on(async {
        let _g = cell.state.lock().await;
        fetch_keyring(&env.inner, &cell).await
    });
    assert!(matches!(r, Err(Error::Tamper(t)) if t.check == TamperCheck::KeyringRollback));
    // Another entry at the pinned index.
    let other = SpaceFixture::new(&env.acct);
    env.t
        .expect(Method::Get, "/keyring?after=0", 200, other.raw()[1].clone());
    let r = block_on(async {
        let _g = cell.state.lock().await;
        fetch_keyring(&env.inner, &cell).await
    });
    assert!(matches!(r, Err(Error::Tamper(t)) if t.check == TamperCheck::KeyringFork));
    // Pinned entry only: nothing new.
    env.t.expect(
        Method::Get,
        "/keyring?after=0",
        200,
        env.sp.raw()[1].clone(),
    );
    env.t
        .expect(Method::Get, "/keyring?after=1", 200, Vec::new());
    let r = block_on(async {
        let _g = cell.state.lock().await;
        fetch_keyring(&env.inner, &cell).await
    });
    assert!(!r.unwrap());
    // Summaries (C-8.1 step 3).
    let rec = cell.rec();
    let s = env.sp.space_id;
    assert!(check_summary_keyring(&s, &rec, 1, &rec.keyring_hash).is_ok());
    assert!(check_summary_keyring(&s, &rec, 5, &EntryHash([1; 32])).is_ok());
    assert!(matches!(
        check_summary_keyring(&s, &rec, 0, &rec.keyring_hash),
        Err(Error::Tamper(t)) if t.check == TamperCheck::KeyringRollback
    ));
    assert!(matches!(
        check_summary_keyring(&s, &rec, 1, &EntryHash([1; 32])),
        Err(Error::Tamper(t)) if t.check == TamperCheck::KeyringFork
    ));
}

/// Realtime pushes at or below the pin must equal the verified entries.
#[test]
fn pushed_entries() {
    let env = Env::new();
    assert!(env.commit(&env.sp.raw()).unwrap());
    let cell = env.cell();
    // Same entries again: nothing to do.
    let r = block_on(apply_pushed(&env.inner, &cell, env.sp.raw()));
    assert!(!r.unwrap());
    // A different entry at a pinned index: fork.
    let other = SpaceFixture::new(&env.acct);
    let r = block_on(apply_pushed(
        &env.inner,
        &cell,
        vec![other.raw()[1].clone()],
    ));
    assert!(matches!(r, Err(Error::Tamper(t)) if t.check == TamperCheck::KeyringFork));
}

/// C-8.4 step 2: a member added with history unwraps the SEK from its member entry.
#[test]
fn member_entry_wrap() {
    let mut owner = Env::new();
    assert!(owner.commit(&owner.sp.raw()).unwrap());
    let member = AccountFixture::new("m");
    owner.add_stranger(&member);
    let add = member_add(&owner.sp, &owner.acct, &member);
    owner.sp.entries.push(add.clone());
    // The member's view.
    let t = ScriptedTransport::new();
    let inner = test_inner(t);
    install(&inner, &member);
    inner
        .chains
        .borrow_mut()
        .insert(owner.acct.account_id, Arc::new(owner.acct.chain()));
    inner
        .chains
        .borrow_mut()
        .insert(member.account_id, Arc::new(member.chain()));
    let cell = SpaceCell::new(
        owner.sp.space_id,
        SpaceRecord::new("org.example.app".into(), owner.acct.account_id, None),
    );
    inner
        .spaces
        .borrow_mut()
        .insert(owner.sp.space_id, cell.clone());
    assert!(block_on(verify_and_commit(&inner, &cell, &owner.sp.raw())).unwrap());
    let k = keys::Deriver::new(&inner)
        .epoch_keys(&owner.sp.space_id, 0)
        .unwrap();
    assert!(k.sek.ct_eq(&owner.sp.sek0));
}

/// Builds `[member add of a stranger, its removal, the epoch ending the removal run]` on
/// top of the space's two entries.
fn removal_with_epoch(env: &mut Env) -> (KeyringEntry, KeyringEntry, KeyringEntry) {
    let stranger = AccountFixture::new("x");
    env.add_stranger(&stranger);
    let add = member_add(&env.sp, &env.acct, &stranger);
    env.sp.entries.push(add.clone());
    let rm = sign_entry(
        env.sp.position(0, HEAD_0),
        KeyringBody::Member(MemberBody::Remove {
            member: MemberId::from(stranger.account_id),
        }),
        &env.acct.keyring_signer(),
    )
    .unwrap();
    env.sp.entries.push(rm.clone());
    let mount = KemKeyPair::generate().unwrap();
    let secrets = EpochSecrets {
        sek: SpaceEpochKey::generate().unwrap(),
        stk: env.sp.stk.clone(),
        dk: env.sp.dk.clone(),
        mount_seed: mount.seed().clone(),
    };
    let body = epoch_body(
        &env.sp.space_id,
        1,
        &secrets,
        &[env.acct.primary_recipient()],
        Some(&env.sp.sek0),
        Some(mount.public_key().as_bytes()),
    )
    .unwrap();
    let ep = sign_entry(
        env.sp.position(0, HEAD_0),
        KeyringBody::Epoch(body),
        &env.acct.keyring_signer(),
    )
    .unwrap();
    env.sp.entries.push(ep.clone());
    (add, rm, ep)
}

/// C-8.2 (removal run immediately followed by one epoch; server.md S-9.3 step 8): the
/// server's whole keyring tail ending in a removal run withholds the epoch, which is
/// `KeyringRule`; nothing past the pin is committed.
#[test]
fn served_tail_ending_in_removal_run_is_tamper() {
    let mut env = Env::new();
    assert!(env.commit(&env.sp.raw()).unwrap());
    let (add, rm, _ep) = removal_with_epoch(&mut env);
    assert!(env.commit(&[add.to_cbor()]).unwrap());
    let mut body = add.to_cbor();
    body.extend_from_slice(&rm.to_cbor());
    env.t.expect(Method::Get, "/keyring?after=1", 200, body);
    env.t
        .expect(Method::Get, "/keyring?after=", 200, Vec::new());
    let cell = env.cell();
    let r = block_on(async {
        let _g = cell.state.lock().await;
        let r = fetch_keyring(&env.inner, &cell).await;
        crate::log::guard(&env.inner, &cell, r).await
    });
    assert_eq!(env.check(r), TamperCheck::KeyringRule);
    assert_eq!(cell.rec().keyring_n, 2);
    assert!(cell.is_faulted());
}

/// C-8.2 / server.md S-11.4: a realtime push may end inside a removal run (backlog split
/// at 1,000 entries); the client then reads the whole tail over HTTP and commits the run
/// with its epoch, without a tamper report.
#[test]
fn pushed_partial_run_reads_tail() {
    let mut env = Env::new();
    assert!(env.commit(&env.sp.raw()).unwrap());
    let (add, rm, ep) = removal_with_epoch(&mut env);
    assert!(env.commit(&[add.to_cbor()]).unwrap());
    let mut body = add.to_cbor();
    body.extend_from_slice(&rm.to_cbor());
    body.extend_from_slice(&ep.to_cbor());
    env.t.expect(Method::Get, "/keyring?after=1", 200, body);
    env.t
        .expect(Method::Get, "/keyring?after=", 200, Vec::new());
    let cell = env.cell();
    let r = block_on(apply_pushed(&env.inner, &cell, vec![rm.to_cbor()]));
    assert!(r.unwrap());
    assert_eq!(cell.rec().keyring_n, 4);
    assert!(!cell.is_faulted());
    assert_eq!(env.t.pending(), 0);
}

// ---------------------------------------------------------------- mounted spaces (C-8.2)

/// An env whose `inner` holds `parent` verified (identity `acct`) and an empty cell for
/// `child`.
fn mounted_env(acct: &AccountFixture, parent: &SpaceFixture, child: &SpaceFixture) -> Rc<Inner> {
    mounted_env_t(acct, parent, child, ScriptedTransport::new())
}

/// A server that answers one reread of `parent` with nothing new.
fn unchanged(parent: &SpaceFixture) -> ScriptedTransport {
    let t = ScriptedTransport::new();
    let raw = parent.raw();
    let last = raw.len() - 1;
    let from = |n: usize| format!("/keyring?after={n}");
    t.expect(Method::Get, &from(last - 1), 200, raw[last].clone());
    t.expect(Method::Get, &from(last), 200, Vec::new());
    t
}

fn mounted_env_t(
    acct: &AccountFixture,
    parent: &SpaceFixture,
    child: &SpaceFixture,
    t: ScriptedTransport,
) -> Rc<Inner> {
    let (inner, _) = parent.inner_with_view_t(acct, t);
    inner.api.sessions.install_for_test("tok", [5; 32]);
    let rec = SpaceRecord::new(
        "org.example.app".into(),
        acct.account_id,
        Some(parent.space_id),
    );
    inner
        .spaces
        .borrow_mut()
        .insert(child.space_id, SpaceCell::new(child.space_id, rec));
    inner
}

fn commit_child(inner: &Inner, child: &SpaceFixture, raw: &[Vec<u8>]) -> Result<bool, Error> {
    let cell = inner.space_cell(&child.space_id).unwrap();
    block_on(async {
        let _g = cell.state.lock().await;
        verify_and_commit(inner, &cell, raw).await
    })
}

/// The tamper check of `r`, asserting its detail mentions `why`.
fn rule_of(r: Result<bool, Error>, why: &str) -> TamperCheck {
    match r {
        Err(Error::Tamper(t)) => {
            assert!(
                t.detail.contains(why),
                "detail {:?} lacks {why:?}",
                t.detail
            );
            t.check
        }
        other => panic!("expected tamper, got {other:?}"),
    }
}

/// C-8.2 (C-22 SI-36, SI-32): a mounted genesis copying the parent's members and epochs
/// whose `ParentWrap`/bridge `parent_wrap` name the parent's current mount key verify;
/// `SEK_0` is obtained through the mount (C-8.4 step 4) and persisted in the same commit.
#[test]
fn mounted_space_verifies() {
    let acct = AccountFixture::new("dev");
    let p = SpaceFixture::new(&acct);
    let mut c = SpaceFixture::child(&acct, &p);
    let pk = p.mount_public();
    c.push_epoch(
        &acct,
        EpochSpec {
            new_mount: true,
            bridge: Some(Vec::new()),
            parent_mount: Some(pk.clone()),
            bridge_parent_mount: Some(pk),
            ..EpochSpec::default()
        },
    );
    let inner = mounted_env(&acct, &p, &c);
    assert!(commit_child(&inner, &c, &c.raw()).unwrap());
    let cell = inner.space_cell(&c.space_id).unwrap();
    assert_eq!(cell.rec().keyring_n, 2);
    assert_eq!(cell.rec().parent, Some(p.space_id));
    for (e, sek) in c.seks.iter().enumerate() {
        let k = block_on(
            inner
                .db
                .get(table::EPOCH_KEY, &epoch_key(&c.space_id, e as u32)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(k.as_slice(), sek.expose_secret());
    }
}

/// C-8.2 / C-22 SI-36: a mounted genesis whose members are not the parent's person and
/// machine members (at any prefix of the parent's verified keyring) is `KeyringRule`.
#[test]
fn mounted_genesis_membership_mismatch() {
    let acct = AccountFixture::new("dev");
    let p = SpaceFixture::new(&acct);
    let stranger = AccountFixture::new("x");
    let KeyringBody::Genesis(pg) = &p.entries[0].body else {
        panic!()
    };
    let mut members: Vec<MemberRecord> = pg
        .members
        .iter()
        .map(|r| MemberRecord {
            inherited: true,
            first_epoch: 0,
            ..r.clone()
        })
        .collect();
    members.push(MemberRecord {
        kind: MemberKind::Person,
        link: None,
        role: Role::Writer,
        key_id: fsync_proto::ids::key_id(stranger.primary.public_key().as_bytes()),
        member: MemberId::from(stranger.account_id),
        expires: None,
        key_gen: 0,
        chain_len: stranger.chain().len(),
        inherited: true,
        byte_limit: None,
        first_epoch: 0,
        checkpointer: false,
    });
    members.sort_by_key(|m| m.member);
    let c = SpaceFixture::child_with_members(&acct, &p, members);
    let inner = mounted_env_t(&acct, &p, &c, unchanged(&p));
    inner
        .chains
        .borrow_mut()
        .insert(stranger.account_id, Arc::new(stranger.chain()));
    assert_eq!(
        rule_of(commit_child(&inner, &c, &c.raw()), "mounted genesis"),
        TamperCheck::KeyringRule
    );
}

/// C-8.2 / C-22 SI-32: a `ParentWrap` naming a key that is no mount key of the parent is
/// `KeyringRule` (after one refetch of the parent's keyring).
#[test]
fn parent_wrap_unknown_key() {
    let acct = AccountFixture::new("dev");
    let p = SpaceFixture::new(&acct);
    let mut c = SpaceFixture::child(&acct, &p);
    let fake = KemKeyPair::generate().unwrap();
    c.push_epoch(
        &acct,
        EpochSpec {
            parent_mount: Some(fake.public_key().as_bytes().to_vec()),
            ..EpochSpec::default()
        },
    );
    let inner = mounted_env_t(&acct, &p, &c, unchanged(&p));
    let raw = c.raw();
    assert!(commit_child(&inner, &c, &raw[..2]).unwrap());
    assert_eq!(
        rule_of(
            commit_child(&inner, &c, &raw[2..]),
            "names no mount key of the parent"
        ),
        TamperCheck::KeyringRule
    );
}

/// C-8.2 / C-22 SI-32: a `ParentWrap` naming an older parent mount key than the space's
/// previous `ParentWrap` (regression) is `KeyringRule`.
#[test]
fn parent_wrap_regresses() {
    let acct = AccountFixture::new("dev");
    let mut p = SpaceFixture::new(&acct);
    let mut c = SpaceFixture::child(&acct, &p);
    let old = p.mount_public();
    p.push_epoch(
        &acct,
        EpochSpec {
            recipients: vec![acct.primary_recipient()],
            new_mount: true,
            ..EpochSpec::default()
        },
    );
    let new = p.mount_public();
    assert_ne!(old, new);
    c.push_epoch(
        &acct,
        EpochSpec {
            parent_mount: Some(new),
            ..EpochSpec::default()
        },
    );
    c.push_epoch(
        &acct,
        EpochSpec {
            parent_mount: Some(old),
            ..EpochSpec::default()
        },
    );
    let inner = mounted_env(&acct, &p, &c);
    let raw = c.raw();
    assert!(commit_child(&inner, &c, &raw[..3]).unwrap());
    assert_eq!(
        rule_of(
            commit_child(&inner, &c, &raw[3..]),
            "older parent mount key"
        ),
        TamperCheck::KeyringRule
    );
}

/// C-8.2 / E-6.4: a bridge `parent_wrap` naming a key other than epoch `e-1`'s parent key
/// is `KeyringRule`.
#[test]
fn bridge_parent_wrap_wrong_key() {
    let acct = AccountFixture::new("dev");
    let mut p = SpaceFixture::new(&acct);
    let mut c = SpaceFixture::child(&acct, &p);
    let old = p.mount_public();
    p.push_epoch(
        &acct,
        EpochSpec {
            recipients: vec![acct.primary_recipient()],
            new_mount: true,
            ..EpochSpec::default()
        },
    );
    // Epoch 0's ParentWrap named `old`; a bridge naming the parent's newer (genuine) key
    // is wrong.
    let new = p.mount_public();
    assert_ne!(old, new);
    c.push_epoch(
        &acct,
        EpochSpec {
            new_mount: true,
            bridge: Some(Vec::new()),
            parent_mount: Some(new.clone()),
            bridge_parent_mount: Some(new),
            ..EpochSpec::default()
        },
    );
    let inner = mounted_env(&acct, &p, &c);
    let raw = c.raw();
    assert!(commit_child(&inner, &c, &raw[..2]).unwrap());
    assert_eq!(
        rule_of(
            commit_child(&inner, &c, &raw[2..]),
            "epoch e-1's parent mount key"
        ),
        TamperCheck::KeyringRule
    );
}

/// A history-break epoch signed by this device and a checkpoint entry after it.
fn break_and_checkpoint(env: &mut Env) -> (KeyringEntry, KeyringEntry) {
    env.sp.push_epoch(
        &env.acct,
        EpochSpec {
            recipients: vec![env.acct.primary_recipient()],
            new_mount: true,
            bridge: Some(vec![env.acct.primary_recipient()]),
            ..EpochSpec::default()
        },
    );
    let ep = env.sp.entries.last().unwrap().clone();
    let ck = sign_entry(
        env.sp.position(0, HEAD_0),
        KeyringBody::Checkpoint(fsync_proto::keyring::CheckpointBody {
            seq: 0,
            head: HEAD_0,
            edges_hash: Default::default(),
            state_hash: Default::default(),
            manifest_id: Default::default(),
        }),
        &env.acct.keyring_signer(),
    )
    .unwrap();
    env.sp.entries.push(ck.clone());
    (ep, ck)
}

fn duties(env: &Env) -> usize {
    block_on(
        env.inner
            .db
            .scan_prefix(table::BREAK_DUTY, &env.sp.space_id.0),
    )
    .unwrap()
    .len()
}

/// C-5.3 item 5: a history break signed by this device records a `break_duty` row in the
/// commit that verifies it; a checkpoint at or after the break epoch settles it, also
/// when both arrive in the same commit.
#[test]
fn break_duty_settled_by_checkpoint() {
    // Separate commits.
    let mut env = Env::new();
    assert!(env.commit(&env.sp.raw()).unwrap());
    let (ep, ck) = break_and_checkpoint(&mut env);
    assert!(env.commit(&[ep.to_cbor()]).unwrap());
    assert_eq!(duties(&env), 1);
    assert!(env.commit(&[ck.to_cbor()]).unwrap());
    assert_eq!(duties(&env), 0);
    // One commit.
    let mut env = Env::new();
    let raw0 = env.sp.raw();
    let (ep, ck) = break_and_checkpoint(&mut env);
    let mut raw = raw0;
    raw.push(ep.to_cbor());
    raw.push(ck.to_cbor());
    assert!(env.commit(&raw).unwrap());
    assert_eq!(env.cell().rec().keyring_n, 3);
    assert_eq!(duties(&env), 0);
}
