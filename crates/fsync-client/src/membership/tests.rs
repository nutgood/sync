//! Membership flows against the fake server (client.md C-14, C-18.4, C-18.9).

use pollster::block_on;

use fsync_proto::keyring::{KeyringBody, MemberBody, MemberRecord};

use crate::account::{AccountStatus, EnrollmentOutcome, KeyChoice};
use crate::error::Error;
use crate::invites::tests::{events, invitee, join, opts};
use crate::objects::tests::setup;
use crate::store::memory::MemoryStore;
use crate::testing::flows::open;
use crate::{
    Delivery, Event, Host, LinkRights, MemberId, NodeKind, PutOptions, PutSource, Role, Sync,
};

fn promote_path(a: &Sync, s: crate::SpaceId, path: &str) -> crate::SpaceId {
    let sp = block_on(a.space_by_id(s)).unwrap();
    let n = block_on(sp.node(path)).unwrap().unwrap();
    let c = block_on(crate::membership::promote::promote(&a.inner, s, n.id())).unwrap();
    block_on(a.flush()).unwrap();
    c
}

fn account_of(s: &Sync) -> crate::AccountId {
    match s.account_status() {
        AccountStatus::Ready { account_id, .. } => account_id,
        x => panic!("{x:?}"),
    }
}

fn limited_admin(
    server: &crate::testing::fake::FakeServer,
    owner: &Sync,
    space: &crate::Space,
) -> Sync {
    let admin = invitee(server, "admin@example.org", false);
    let mut options = opts("admin@example.org", false, Delivery::SelfDelivered);
    options.role = Role::Admin;
    let invite = block_on(space.share("/", options)).unwrap();
    block_on(admin.accept_invite(&invite.link, None)).unwrap();
    block_on(crate::invites::complete_pending(&owner.inner)).unwrap();
    block_on(owner.flush()).unwrap();
    block_on(admin.flush()).unwrap();
    admin
}

// Keep the suffix after the last read but retire the reader's pinned base.
fn retire_base(
    server: &crate::testing::fake::FakeServer,
    id: crate::SpaceId,
    pinned: &crate::store::SpaceRecord,
    omit_log_once: bool,
) {
    let base = pinned.tree_base.unwrap();
    assert!(base.seq < pinned.seq);
    server.truncate(&id, pinned.seq + 1);
    let omit_log_once = std::cell::Cell::new(omit_log_once);
    server.set_tamper(move |req, resp| {
        if req.url.contains("/log?after=") && omit_log_once.replace(false) {
            resp.body.clear();
        }
        if req.url.ends_with("/checkpoints") {
            let mut list: fsync_proto::api::Checkpoints =
                serde_json::from_slice(&resp.body).unwrap();
            list.checkpoints.retain(|c| c.manifest_id != base.cp_id);
            resp.body = serde_json::to_vec(&list).unwrap();
        }
    });
}

/// A link created by an admin who joined without history starts at the
/// history break, but its reader has no account to check for a new grant.
#[test]
fn a_link_viewer_replaces_a_released_base_without_an_account() {
    let (server, owner, space) = setup("owner@example.org");
    let write = |path: &str| {
        block_on(space.put(
            path,
            PutSource::Bytes(path.as_bytes().to_vec()),
            PutOptions::default(),
        ))
        .unwrap();
        block_on(owner.flush()).unwrap();
    };
    write("/first");
    let admin = limited_admin(&server, &owner, &space);
    let shared = block_on(admin.space_by_id(space.id())).unwrap();
    let root = block_on(shared.node("/")).unwrap().unwrap();
    let link = block_on(root.share_link(LinkRights::Read)).unwrap();
    let store = MemoryStore::new();
    let open = || {
        let host = Host::new(server.clone(), store.clone(), server.clock.clone());
        block_on(Sync::open_link(
            crate::testing::config("viewer"),
            host,
            &link.url,
        ))
        .unwrap()
    };
    let viewer = open();
    let cell = viewer.space.cell().unwrap();
    let base = cell.rec().tree_base.unwrap();
    assert!(base.epoch > 0);
    assert!(cell.view().unwrap().state.is_history_break(base.epoch));
    write("/next");
    block_on(viewer.sync()).unwrap();
    let pinned = cell.rec();
    write("/in-checkpoint");
    let replacement = block_on(space.checkpoint_now()).unwrap();
    assert!(pinned.seq < replacement.seq);
    write("/tail");
    retire_base(&server, space.id(), &pinned, false);
    block_on(viewer.sync()).unwrap();
    assert_eq!(cell.rec().tree_base.unwrap().seq, replacement.seq);
    assert_eq!(block_on(viewer.read_all("/tail")).unwrap(), b"/tail");
    drop(cell);
    drop(viewer);
    let reopened = open();
    assert_eq!(block_on(reopened.read_all("/next")).unwrap(), b"/next");
    assert_eq!(
        block_on(reopened.read_all("/in-checkpoint")).unwrap(),
        b"/in-checkpoint"
    );
}

/// An admin who joined without history can pass on the history they have.
/// A returning writer must still cross the gap between their two grants.
#[test]
fn a_returning_writer_catches_up_with_a_limited_admins_history() {
    rejoin_through_limited_admin(false);
}

#[test]
fn a_returning_writer_replaces_a_released_base_across_a_history_break() {
    rejoin_through_limited_admin(true);
}

fn rejoin_through_limited_admin(release_base: bool) {
    let (server, owner, space) = setup("owner@example.org");
    let write = |path: &str, bytes: &[u8]| {
        let node = block_on(space.put(
            path,
            PutSource::Bytes(bytes.to_vec()),
            PutOptions::default(),
        ))
        .unwrap();
        block_on(owner.flush()).unwrap();
        node
    };
    write("/before", b"original");
    if release_base {
        block_on(space.checkpoint_now()).unwrap();
    }
    let (writer, copy) = join(&server, &owner, &space, "writer@example.org");
    assert!(block_on(copy.node("/before")).unwrap().is_some());
    let cell = writer.inner.space_cell(&space.id()).unwrap();
    if release_base {
        write("/shared", b"both have this");
        block_on(writer.flush()).unwrap();
        assert!(cell.rec().tree_base.unwrap().seq < cell.rec().seq);
    }
    let member = held(&owner, &space, account_of(&writer)).unwrap();
    block_on(space.remove_member(account_of(&writer))).unwrap();
    let file = write("/report", b"private draft");
    let version = block_on(file.versions()).unwrap()[0].id;

    let admin = limited_admin(&server, &owner, &space);
    block_on(file.write(PutSource::Bytes(b"published".to_vec()), Default::default())).unwrap();
    block_on(owner.flush()).unwrap();
    block_on(admin.flush()).unwrap();
    block_on(super::add_member(
        &admin.inner,
        space.id(),
        member,
        true,
        None,
    ))
    .unwrap();
    block_on(admin.flush()).unwrap();
    if release_base {
        let pinned = cell.rec();
        let base = pinned.tree_base.unwrap();
        retire_base(&server, space.id(), &pinned, true);
        // The post-break checkpoint cannot stand in for the missing log.
        let pull = || block_on(crate::sync_loop::catch_up_covered(&writer.inner, &cell));
        assert!(matches!(pull(), Err(Error::Protocol(message))
            if message.contains("missing checkpoint log extension")));
        let unchanged = cell.rec();
        assert_eq!((unchanged.seq, unchanged.head), (pinned.seq, pinned.head));
        assert_eq!(unchanged.tree_base, Some(base));
        assert!(pull().unwrap());
        assert!(cell.rec().tree_base.unwrap().seq > pinned.seq);
        assert!(block_on(copy.node("/shared")).unwrap().is_some());
    }
    block_on(writer.flush()).unwrap();

    let current = block_on(copy.node("/report")).unwrap().unwrap();
    assert_eq!(block_on(current.read_all()).unwrap(), b"published");
    assert!(matches!(
        block_on(current.at(version)),
        Err(Error::KeyUnavailable | Error::NotFound)
    ));
    write("/after", b"after");
    block_on(writer.flush()).unwrap();
    assert!(block_on(copy.node("/after")).unwrap().is_some());
}

/// client.md C-14.3 / C-18.9: removal entry plus one epoch with a new SEK, DK and mount
/// key; the removed member loses the space (not listed, reads refused) but keeps what it
/// had; the remaining members write under the new epoch.
#[test]
fn remove_member_rotates_epoch() {
    let (srv, a, s) = setup("rm-a@example.org");
    let (b, bs) = join(&srv, &a, &s, "rm-b@example.org");
    let c = a.inner.space_cell(&s.id()).unwrap();
    let e0 = c.view().unwrap().state.current_epoch().unwrap();
    let mount0 = c.view().unwrap().state.mount_public_at(u32::MAX).1;
    block_on(s.remove_member(account_of(&b))).unwrap();
    let v = c.view().unwrap();
    assert_eq!(v.state.current_epoch(), Some(e0 + 1));
    assert_ne!(
        v.state.mount_public_at(u32::MAX).1,
        mount0,
        "new mount pair (C-22 SI-12)"
    );
    assert_eq!(block_on(s.members()).unwrap().len(), 1);
    let k0 = crate::keyring::keys::Deriver::new(&a.inner)
        .epoch_keys(&s.id(), e0)
        .unwrap();
    let k1 = crate::keyring::keys::Deriver::new(&a.inner)
        .epoch_keys(&s.id(), e0 + 1)
        .unwrap();
    assert!(!k0.dk.ct_eq(&k1.dk), "C-14.3: new DK");
    block_on(s.put(
        "/after",
        PutSource::Bytes(b"secret".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    // The removed member: no longer listed, cannot fetch, cannot write.
    block_on(b.flush()).unwrap();
    let bc = b.inner.space_cell(&bs.id()).unwrap();
    assert!(!bc.rec().followed);
    assert!(block_on(bs.node("/after")).unwrap().is_none());
    // Removing again, or the owner, fails.
    assert!(block_on(s.remove_member(account_of(&b))).is_err());
    assert!(matches!(
        block_on(s.remove_member(account_of(&a))),
        Err(Error::InvalidArgument(_))
    ));
}

/// Per-parent metadata stays on the mount and does not become visible at
/// the shared root. Ordinary metadata still follows the node.
#[test]
fn promotion_keeps_parent_metadata_on_the_mount() {
    use crate::MetaValue::{Bool, Text};
    use crate::testing::{TestIdTokens, config, flows};

    let srv = flows::server();
    let host = Host::new(srv.clone(), MemoryStore::new(), srv.clock.clone())
        .with_id_tokens(TestIdTokens::new("parent@example.org"));
    let mut cfg = config("laptop");
    cfg.policy.mount_meta_prefix = Some("personal.".into());
    let owner = block_on(Sync::open(cfg, host)).unwrap();
    flows::signed_up(&owner);
    let parent = block_on(owner.create_space("files")).unwrap();
    block_on(parent.put(
        "/photo",
        PutSource::Bytes(b"test".to_vec()),
        PutOptions {
            meta: vec![
                ("personal.star".into(), Bool(true)),
                ("color".into(), Text("red".into())),
            ],
            ..PutOptions::default()
        },
    ))
    .unwrap();
    block_on(owner.flush()).unwrap();
    let child = promote_path(&owner, parent.id(), "/photo");
    let listing = block_on(parent.list("/")).unwrap();
    assert_eq!(listing.len(), 1);
    let mount = block_on(parent.node_by_id(listing[0].node_id))
        .unwrap()
        .unwrap();
    let root = block_on(parent.node("/photo")).unwrap().unwrap();
    assert_eq!(root.space().id(), child);
    assert_eq!(
        block_on(mount.meta().get("personal.star")).unwrap(),
        Some(Bool(true))
    );
    assert_eq!(block_on(root.meta().get("personal.star")).unwrap(), None);
    assert_eq!(block_on(mount.meta().get("color")).unwrap(), None);
    assert_eq!(
        block_on(root.meta().get("color")).unwrap(),
        Some(Text("red".into()))
    );
}

/// C-14.2 / C-11.5: sharing a folder promotes it to a mounted child space (genesis copying
/// the parent's members as inherited, epoch 0 wrapped to the parent mount key, the seq-0
/// checkpoint, version batches in the child, mount/moved/delete in the parent, one request).
/// Paths through the mount reach the child; content stays readable; the invitee of the
/// child reads only the child.
#[test]
fn promotion_and_mount_routing() {
    let (srv, a, s) = setup("pr-a@example.org");
    block_on(s.put(
        "/photos/a.jpg",
        PutSource::Bytes(b"A".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(s.put(
        "/photos/sub/b.txt",
        PutSource::Bytes(b"B".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(s.put(
        "/other.txt",
        PutSource::Bytes(b"O".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    let photos = block_on(s.node("/photos")).unwrap().unwrap();
    block_on(
        photos
            .meta()
            .set("color", crate::MetaValue::Text("blue".into())),
    )
    .unwrap();
    block_on(a.flush()).unwrap();
    let inv = block_on(s.share(
        "/photos",
        opts("pr-b@example.org", true, Delivery::SelfDelivered),
    ))
    .unwrap();
    let child = inv.space_id;
    assert_ne!(child, s.id());
    // The parent lists a mount; paths cross it.
    let ls = block_on(s.list("/")).unwrap();
    let m = ls.iter().find(|e| e.name == "photos").unwrap();
    assert_eq!(m.kind, NodeKind::Mount);
    let n = block_on(s.node("/photos/sub/b.txt")).unwrap().unwrap();
    assert_eq!(n.space().id(), child);
    assert_eq!(block_on(n.read_all()).unwrap(), b"B");
    let root = block_on(s.node("/photos")).unwrap().unwrap();
    assert_eq!(root.id(), fsync_tree::ROOT);
    assert_eq!(
        block_on(root.meta().get("color")).unwrap(),
        Some(crate::MetaValue::Text("blue".into()))
    );
    let cs = block_on(a.space_by_id(child)).unwrap();
    assert_eq!(block_on(cs.info()).unwrap().name.as_deref(), Some("photos"));
    assert_eq!(block_on(cs.list("/")).unwrap().len(), 2);
    // Writes through the mount go to the child.
    let w = block_on(s.put(
        "/photos/new.txt",
        PutSource::Bytes(b"N".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    assert_eq!(w.space().id(), child);
    block_on(a.flush()).unwrap();
    // Every parent member is an inherited member of the child.
    let cm = block_on(cs.members()).unwrap();
    assert!(cm.iter().all(|m| m.inherited));
    // A second device of the owner reads through the mount.
    let a2 = crate::testing::flows::second_device(&srv, &a, "pr-a@example.org");
    let s2 = block_on(a2.space("files")).unwrap();
    let n2 = block_on(s2.node("/photos/a.jpg")).unwrap().unwrap();
    assert_eq!(block_on(n2.read_all()).unwrap(), b"A");
    // The invitee of the child: direct member of the child only.
    let b = invitee(&srv, "pr-b@example.org", false);
    block_on(b.accept_invite(&inv.link, None)).unwrap();
    block_on(crate::invites::complete_pending(&a.inner)).unwrap();
    block_on(b.flush()).unwrap();
    let bs = block_on(b.space_by_id(child)).unwrap();
    let nb = block_on(bs.node("/sub/b.txt")).unwrap().unwrap();
    assert_eq!(block_on(nb.read_all()).unwrap(), b"B");
    assert!(block_on(b.space_by_id(s.id())).is_err());
    // Sharing the root of a space needs no promotion; promoting ROOT is refused.
    assert!(
        block_on(crate::membership::promote::promote(
            &a.inner,
            s.id(),
            fsync_tree::ROOT
        ))
        .is_err()
    );
}

/// C-14.6 / C-18: a read-only share link adds a link member with history to that space
/// only; `open_link` (no account) verifies keyring and log with link auth, lists and
/// reads; removing the link (C-14.3) rotates the epoch and the link stops working.
#[test]
fn share_link_read_only() {
    let (srv, a, s) = setup("ln-a@example.org");
    block_on(s.put(
        "/pub/readme",
        PutSource::Bytes(b"hello".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    let root = block_on(s.node("/")).unwrap().unwrap();
    let link = block_on(root.share_link(LinkRights::Read)).unwrap();
    assert!(link.url.starts_with("https://sync.test/link/"));
    assert_eq!(link.space_id, s.id());
    let host = Host::new(srv.clone(), MemoryStore::new(), srv.clock.clone());
    let ls = block_on(Sync::open_link(
        crate::testing::config("viewer"),
        host,
        &link.url,
    ))
    .unwrap();
    assert_eq!(ls.space_id(), s.id());
    assert_eq!(block_on(ls.read_all("/pub/readme")).unwrap(), b"hello");
    assert_eq!(block_on(ls.list("/pub")).unwrap().len(), 1);
    // Later writes are visible after a sync.
    block_on(s.put(
        "/pub/two",
        PutSource::Bytes(b"2".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    block_on(ls.sync()).unwrap();
    assert_eq!(block_on(ls.read_all("/pub/two")).unwrap(), b"2");
    // Remove the link.
    let lm = block_on(s.members())
        .unwrap()
        .into_iter()
        .find(|m| m.kind == crate::MemberKind::Link)
        .unwrap();
    block_on(s.remove_link(lm.member)).unwrap();
    assert!(block_on(ls.sync()).is_err());
    // Bad links.
    let host = Host::new(srv.clone(), MemoryStore::new(), srv.clock.clone());
    assert!(matches!(
        block_on(Sync::open_link(
            crate::testing::config("v2"),
            host,
            "https://sync.test/link/zz"
        )),
        Err(Error::InvalidArgument(_))
    ));
}

#[test]
fn share_link_retries_the_same_log_page_after_a_short_rate_limit() {
    use std::cell::{Cell, OnceCell};
    use std::rc::Rc;

    let (srv, owner, space) = setup("limited-link@example.org");
    block_on(space.put(
        "/readme",
        PutSource::Bytes(b"hello".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(owner.flush()).unwrap();
    let root = block_on(space.node("/")).unwrap().unwrap();
    let link = block_on(root.share_link(LinkRights::Read)).unwrap();
    let calls = Rc::new(Cell::new(0));
    let count = calls.clone();
    let page = OnceCell::new();
    let bearer = OnceCell::new();
    srv.set_intercept(move |req| {
        if !req.url.contains("/log?") {
            return None;
        }
        let auth = req.header("authorization").unwrap();
        assert!(auth.starts_with("FSync-Link "));
        assert!(bearer.get_or_init(|| auth.to_owned()) == auth);
        assert_eq!(page.get_or_init(|| req.url.clone()), &req.url);
        count.set(count.get() + 1);
        (count.get() <= 2).then(|| crate::HttpResponse {
            status: 429,
            headers: vec![("retry-after".into(), count.get().to_string())],
            body: Vec::new(),
        })
    });

    let start = srv.clock.now.get();
    let host = Host::new(srv.clone(), MemoryStore::new(), srv.clock.clone());
    let viewer = block_on(Sync::open_link(
        crate::testing::config("viewer"),
        host,
        &link.url,
    ))
    .unwrap();
    assert_eq!(calls.get(), 3);
    assert_eq!(srv.clock.now.get() - start, 3_000);
    assert_eq!(block_on(viewer.read_all("/readme")).unwrap(), b"hello");
}

#[test]
fn share_link_bounds_waits_and_stops_when_access_changes() {
    use crate::ProtoErrorCode::{NotMember, RateLimited};
    use std::cell::Cell;
    use std::rc::Rc;

    let (srv, owner, space) = setup("busy-link@example.org");
    let root = block_on(space.node("/")).unwrap().unwrap();
    let link = block_on(root.share_link(LinkRights::Read)).unwrap();
    let host = Host::new(srv.clone(), MemoryStore::new(), srv.clock.clone());
    let viewer = block_on(Sync::open_link(
        crate::testing::config("viewer"),
        host,
        &link.url,
    ))
    .unwrap();

    let calls = Rc::new(Cell::new(0));
    let count = calls.clone();
    srv.set_intercept(move |_| {
        count.set(count.get() + 1);
        let (status, seconds) = match count.get() {
            1 => (429, 11),
            2..=4 => (429, 2),
            5 => (429, 1),
            6 => (403, 0),
            _ => (429, 1),
        };
        Some(crate::HttpResponse {
            status,
            headers: vec![("retry-after".into(), seconds.to_string())],
            body: Vec::new(),
        })
    });

    let start = srv.clock.now.get();
    let error = block_on(viewer.sync()).unwrap_err();
    assert_eq!(error.code(), Some(&RateLimited));
    assert_eq!(error.problem().unwrap().retry_after, Some(11));
    assert_eq!((calls.get(), srv.clock.now.get() - start), (1, 0));
    let error = block_on(viewer.sync()).unwrap_err();
    assert_eq!(error.code(), Some(&RateLimited));
    assert_eq!((calls.get(), srv.clock.now.get() - start), (4, 4_000));
    let error = block_on(viewer.sync()).unwrap_err();
    assert_eq!(error.code(), Some(&NotMember));
    assert_eq!((calls.get(), srv.clock.now.get() - start), (6, 5_000));
    // A direct session read still leaves retry scheduling to the caller.
    let result = block_on(owner.inner.api.space_get(&space.id(), None));
    assert_eq!(result.err().unwrap().code(), Some(&RateLimited));
    assert_eq!((calls.get(), srv.clock.now.get() - start), (7, 5_000));
}

/// C-14.1 with mounted descendants, without history: the inherited adds in the child are
/// followed by the child's own break epoch (new mount, bridge to the parent's previous
/// mount key, parent wrap to the parent's new one), and both spaces get post-break
/// checkpoints; inherited pre-break members keep reading the child's history.
#[test]
fn history_less_grant_with_descendant() {
    let (srv, a, s) = setup("hd-a@example.org");
    block_on(s.put(
        "/box/x",
        PutSource::Bytes(b"X".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    let child = promote_path(&a, s.id(), "/box");
    let inv = block_on(s.share(
        "/",
        opts("hd-b@example.org", false, Delivery::SelfDelivered),
    ))
    .unwrap();
    let b = invitee(&srv, "hd-b@example.org", false);
    block_on(b.accept_invite(&inv.link, None)).unwrap();
    block_on(crate::invites::complete_pending(&a.inner)).unwrap();
    block_on(a.flush()).unwrap();
    block_on(a.flush()).unwrap();
    let cc = a.inner.space_cell(&child).unwrap();
    let cv = cc.view().unwrap();
    let ce = cv.state.current_epoch().unwrap();
    assert_eq!(ce, 1);
    assert!(cv.state.is_history_break(1));
    assert!(
        cv.state
            .member_at(cv.state.len(), &MemberId::from(account_of(&b)))
            .is_some_and(|r| r.inherited)
    );
    // The owner (inherited in the child) still opens the child's epoch 0 via the bridge.
    assert!(
        crate::keyring::keys::Deriver::new(&a.inner)
            .epoch_keys(&child, 0)
            .is_some()
    );
    // The new member reads the child's current content (rewrapped, from its checkpoint)
    // and not its history.
    block_on(b.flush()).unwrap();
    let bs = block_on(b.space_by_id(s.id())).unwrap();
    let n = block_on(bs.node("/box/x")).unwrap().unwrap();
    assert_eq!(block_on(n.read_all()).unwrap(), b"X");
    assert!(
        crate::keyring::keys::Deriver::new(&b.inner)
            .epoch_keys(&child, 0)
            .is_none()
    );
}

/// C-14.3 for a removal with a descendant: the child gets the inherited removal and its own
/// epoch wrapped to the parent's new mount key.
#[test]
fn removal_with_descendant() {
    let (srv, a, s) = setup("rd-a@example.org");
    block_on(s.put(
        "/box/x",
        PutSource::Bytes(b"X".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    let child = promote_path(&a, s.id(), "/box");
    let (b, _bs) = join(&srv, &a, &s, "rd-b@example.org");
    let cc = a.inner.space_cell(&child).unwrap();
    let me = MemberId::from(account_of(&b));
    assert!(
        cc.view()
            .unwrap()
            .state
            .member_at(u32::MAX, &me)
            .is_some_and(|r| r.inherited)
    );
    block_on(s.remove_member(account_of(&b))).unwrap();
    let v = cc.view().unwrap();
    assert!(v.state.member_at(v.state.len(), &me).is_none());
    let pv = a.inner.space_cell(&s.id()).unwrap().view().unwrap();
    let pk = pv
        .state
        .mount_public_at(pv.state.len())
        .0
        .as_bytes()
        .to_vec();
    assert_eq!(
        v.state
            .parent_mount_at(v.state.len())
            .unwrap()
            .mount_public
            .0,
        pk,
        "C-8.5: the child wraps to the parent's new mount key"
    );
    // The owner still reads the child.
    let n = block_on(a.space_by_id(child))
        .and_then(|cs| block_on(cs.node("/x")))
        .unwrap()
        .unwrap();
    assert_eq!(block_on(n.read_all()).unwrap(), b"X");
}

/// spec 7.3 `member` change: an admin promotes a writer to admin (propagated to the
/// inherited copies); the new admin can invite.
#[test]
fn set_role_admin() {
    let (srv, a, s) = setup("sr-a@example.org");
    let (b, bs) = join(&srv, &a, &s, "sr-b@example.org");
    assert!(block_on(bs.share("/", opts("x@example.org", true, Delivery::Instance))).is_err());
    block_on(s.set_role(account_of(&b), Role::Admin)).unwrap();
    block_on(b.flush()).unwrap();
    block_on(bs.share("/", opts("x@example.org", true, Delivery::Instance))).unwrap();
    assert!(matches!(
        block_on(s.set_role(account_of(&b), Role::Owner)),
        Err(Error::InvalidArgument(_))
    ));
}

/// C-14.4 / C-18.9: revoking a device removes it from the chain, rotates every key it held
/// that this device holds (the primary first, with the `rewraps` of own keys), replaces the
/// master blob, appends `account-key` entries and, as admin, rotates the epoch; the revoked
/// device cannot open a session; the master key still recovers the new primary.
#[test]
fn device_revocation() {
    let (srv, a, s) = setup("dv-a@example.org");
    let master = {
        // `setup` confirmed the ceremony; re-issue to know the text.
        let c = block_on(a.recovery().replace_master_key()).unwrap();
        let groups: Vec<String> = crate::account::master_groups(&c.text)
            .iter()
            .map(|x| x.to_string())
            .collect();
        let ans: Vec<(u8, String)> = c
            .ask_groups
            .iter()
            .map(|i| (*i, groups[usize::from(*i) - 1].clone()))
            .collect();
        block_on(a.confirm_master_key(&ans)).unwrap();
        c.text.clone()
    };
    let phone = crate::testing::flows::second_device(&srv, &a, "dv-a@example.org");
    // A tablet with its own recoverable key (so the primary rotation needs rewraps).
    let tablet = open(&srv, &MemoryStore::new(), "dv-a@example.org", "tablet");
    let pe = block_on(tablet.request_enrollment(KeyChoice::Own)).unwrap();
    block_on(a.devices().approve(&pe.enrollment_id, KeyChoice::Own)).unwrap();
    assert!(matches!(
        block_on(tablet.await_enrollment()).unwrap(),
        EnrollmentOutcome::Approved { .. }
    ));
    let phone_id = match phone.account_status() {
        AccountStatus::Ready { device_id, .. } => device_id,
        _ => panic!(),
    };
    let c = a.inner.space_cell(&s.id()).unwrap();
    let e0 = c.view().unwrap().state.current_epoch().unwrap();
    let out = block_on(a.devices().revoke(phone_id)).unwrap();
    let chain = block_on(crate::account::onboard::own_chain(&a.inner)).unwrap();
    let app_key = chain
        .keys()
        .find(|k| !k.primary && k.recoverable)
        .unwrap()
        .key_id;
    // The lost phone held the primary and could read the tablet's copy.
    // The laptop lacks a direct grant, so the tablet must rotate this one.
    assert_eq!(out.unrotated, [app_key]);
    assert!(!chain.device_current(&phone_id));
    let pk = chain.primary_key_id();
    assert_eq!(chain.current_generation(&pk).unwrap().generation, 1);
    // account-key entry and an epoch rotation in the space.
    let v = c.view().unwrap();
    assert_eq!(v.state.current_epoch(), Some(e0 + 1));
    let me = MemberId::from(account_of(&a));
    assert_eq!(v.state.key_at(v.state.len(), &me), Some((pk, 1)));
    // The space still works for this device.
    block_on(s.put(
        "/after",
        PutSource::Bytes(b"z".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    // The revoked device can no longer open a session.
    phone.inner.api.sessions.invalidate();
    assert!(block_on(phone.me()).is_err());
    let mut events = phone.events();
    assert!(block_on(phone.devices().removed()).unwrap());
    assert_eq!(block_on(events.next()), Some(Event::DeviceRemoved));
    assert_eq!(phone.account_status(), AccountStatus::NoAccount);
    assert!(block_on(phone.devices().removed()).unwrap());
    assert!(!block_on(a.devices().removed()).unwrap());
    // Recovery with the master key reaches the rotated primary (new blob).
    let r = open(&srv, &MemoryStore::new(), "dv-a@example.org", "rescue");
    let rec = block_on(r.recover(&master)).unwrap();
    assert!(rec.other_devices.iter().any(|d| d.label == "tablet"));
    let _ = tablet;
    // Revoking oneself is refused.
    let mine = match a.account_status() {
        AccountStatus::Ready { device_id, .. } => device_id,
        _ => panic!(),
    };
    assert!(matches!(
        block_on(a.devices().revoke(mine)),
        Err(Error::InvalidArgument(_))
    ));
}

/// C-18.4 step 7: completing a recovery removes the chosen devices, rotates their keys and
/// issues a new master key (a new ceremony).
#[test]
fn recovery_complete() {
    let srv = crate::testing::flows::server();
    let a = open(&srv, &MemoryStore::new(), "rc-a@example.org", "laptop");
    let text = crate::testing::flows::signed_up(&a);
    let s = block_on(a.create_space("files")).unwrap();
    block_on(a.flush()).unwrap();
    let r = open(&srv, &MemoryStore::new(), "rc-a@example.org", "new");
    let rec = block_on(r.recover(&text)).unwrap();
    assert_eq!(rec.other_devices.len(), 1);
    let ceremony = block_on(rec.complete(&r, Vec::new())).unwrap();
    assert!(ceremony.text.starts_with("FSMK1-"));
    assert_ne!(ceremony.text, text);
    let chain = block_on(crate::account::onboard::own_chain(&r.inner)).unwrap();
    assert_eq!(
        chain
            .devices()
            .filter(|d| chain.device_current(&d.device_id))
            .count(),
        1
    );
    // The recovered device still reads the space (account-key entry, epoch rotation).
    let groups: Vec<String> = crate::account::master_groups(&ceremony.text)
        .iter()
        .map(|x| x.to_string())
        .collect();
    let ans: Vec<(u8, String)> = ceremony
        .ask_groups
        .iter()
        .map(|i| (*i, groups[usize::from(*i) - 1].clone()))
        .collect();
    block_on(r.confirm_master_key(&ans)).unwrap();
    block_on(r.flush()).unwrap();
    let rs = block_on(r.space_by_id(s.id())).unwrap();
    block_on(rs.put("/x", PutSource::Bytes(b"x".to_vec()), PutOptions::default())).unwrap();
    block_on(r.flush()).unwrap();
    assert_eq!(
        block_on(block_on(rs.node("/x")).unwrap().unwrap().read_all()).unwrap(),
        b"x"
    );
}

/// C-14.4 step 5: an admin that verifies another member's `account-key` entry rotates the
/// epoch within 60 s.
#[test]
fn admin_rotates_after_account_key() {
    let (srv, a, s) = setup("ak-a@example.org");
    let (b, _bs) = join(&srv, &a, &s, "ak-b@example.org");
    // Bob gets a second device and revokes it: his primary rotates, an account-key entry
    // lands in the space (Bob is not admin, so no epoch from him).
    let b2 = crate::testing::flows::second_device(&srv, &b, "ak-b@example.org");
    let d2 = match b2.account_status() {
        AccountStatus::Ready { device_id, .. } => device_id,
        _ => panic!(),
    };
    let c = a.inner.space_cell(&s.id()).unwrap();
    block_on(a.flush()).unwrap();
    let e0 = c.view().unwrap().state.current_epoch().unwrap();
    block_on(b.devices().revoke(d2)).unwrap();
    block_on(a.flush()).unwrap();
    assert!(!rotation_rows(&a).is_empty());
    srv.clock.advance(61_000);
    block_on(crate::membership::run_rotations(&a.inner)).unwrap();
    assert_eq!(c.view().unwrap().state.current_epoch(), Some(e0 + 1));
    // Bob still reads with his new key generation.
    block_on(s.put("/y", PutSource::Bytes(b"y".to_vec()), PutOptions::default())).unwrap();
    block_on(a.flush()).unwrap();
    block_on(b.flush()).unwrap();
    let bs = block_on(b.space_by_id(s.id())).unwrap();
    let n = block_on(bs.node("/y")).unwrap().unwrap();
    assert_eq!(block_on(n.read_all()).unwrap(), b"y");
    let _ = events;
    let _ = Event::MasterBlobFetched;
}

/// C-14.5 regression: an admin that does not yet know a mounted descendant sends a
/// membership change omitting it; the server rejects it with `invalid_request`; the client
/// refreshes the space list and the rebuilt request includes the descendant.
#[test]
fn omitted_descendant_is_added_on_retry() {
    let (srv, a, s) = setup("om-a@example.org");
    block_on(s.put(
        "/box/x",
        PutSource::Bytes(b"X".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    let (b, bs) = join(&srv, &a, &s, "om-b@example.org");
    let (c, _cs) = join(&srv, &a, &s, "om-c@example.org");
    block_on(s.set_role(account_of(&b), Role::Admin)).unwrap();
    block_on(b.flush()).unwrap();
    let child = promote_path(&a, s.id(), "/box");
    assert!(
        b.inner.space_cell(&child).is_none(),
        "the admin has not learned the descendant yet"
    );
    let cm = MemberId::from(account_of(&c));
    block_on(bs.set_role(account_of(&c), Role::Reader)).unwrap();
    let cc = b.inner.space_cell(&child).expect("learned by the retry");
    let v = cc.view().unwrap();
    let r = v.state.member_at(v.state.len(), &cm).unwrap();
    assert!(r.inherited);
    assert_eq!(r.role, Role::Reader);
}

/// C-14.5: a faulted descendant is not silently left out (the server would reject the
/// request); the change fails early naming it.
#[test]
fn faulted_descendant_fails_early() {
    let (srv, a, s) = setup("fd-a@example.org");
    block_on(s.put(
        "/box/x",
        PutSource::Bytes(b"X".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    let (b, _bs) = join(&srv, &a, &s, "fd-b@example.org");
    let child = promote_path(&a, s.id(), "/box");
    let cc = a.inner.space_cell(&child).unwrap();
    block_on(crate::log::fault_space(
        &a.inner,
        &cc,
        crate::error::TamperReport::space(child, crate::error::TamperCheck::ServerResponse, "test"),
    ))
    .unwrap();
    let r = block_on(s.remove_member(account_of(&b)));
    assert!(
        matches!(r, Err(Error::SpaceFaulted(x)) if x == child),
        "{r:?}"
    );
}

/// Spec 7.2: demoting an admin drops the checkpoint role (implied by admin, not chosen);
/// a reader never holds it, in the space and in its inherited copies.
#[test]
fn demoted_admin_loses_checkpointer() {
    let (srv, a, s) = setup("dm-a@example.org");
    block_on(s.put(
        "/box/x",
        PutSource::Bytes(b"X".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    let (b, _bs) = join(&srv, &a, &s, "dm-b@example.org");
    let child = promote_path(&a, s.id(), "/box");
    let bm = MemberId::from(account_of(&b));
    block_on(s.set_role(account_of(&b), Role::Admin)).unwrap();
    let pc = a.inner.space_cell(&s.id()).unwrap();
    let cc = a.inner.space_cell(&child).unwrap();
    let ck = |c: &std::rc::Rc<crate::inner::SpaceCell>| {
        let v = c.view().unwrap();
        v.state.is_checkpointer_at(v.state.len(), &bm)
    };
    assert!(ck(&pc) && ck(&cc));
    block_on(s.set_role(account_of(&b), Role::Writer)).unwrap();
    assert!(
        !ck(&pc) && !ck(&cc),
        "demoted admin keeps no implied checkpoint role"
    );
    block_on(s.set_role(account_of(&b), Role::Admin)).unwrap();
    block_on(s.set_role(account_of(&b), Role::Reader)).unwrap();
    assert!(!ck(&pc) && !ck(&cc), "a reader is never a checkpointer");
}

/// R, C and D nested, with the second account a direct writer of C and then a direct
/// reader of R. Returns the owner, that account, its member ID and the three spaces.
fn overlapping(
    name: &str,
) -> (
    crate::testing::fake::FakeServer,
    Sync,
    Sync,
    crate::AccountId,
    [crate::Space; 3],
) {
    let mail = |who: &str| format!("{name}-{who}@example.org");
    let (srv, a, r) = setup(&mail("a"));
    block_on(r.put(
        "/c/d/x",
        PutSource::Bytes(b"X".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    let c = block_on(a.space_by_id(promote_path(&a, r.id(), "/c"))).unwrap();
    let d = block_on(a.space_by_id(promote_path(&a, c.id(), "/d"))).unwrap();
    let (b, _) = join(&srv, &a, &c, &mail("b"));
    let who = account_of(&b);
    block_on(c.set_role(who, Role::Writer)).unwrap();
    let mut rec = held(&a, &c, who).unwrap();
    rec.role = Role::Reader;
    block_on(crate::membership::add_member(
        &a.inner,
        r.id(),
        rec,
        true,
        None,
    ))
    .unwrap();
    (srv, a, b, who, [r, c, d])
}

fn held(a: &Sync, s: &crate::Space, who: crate::AccountId) -> Option<MemberRecord> {
    let v = a.inner.space_cell(&s.id()).unwrap().view().unwrap();
    v.state
        .member_at(v.state.len(), &MemberId::from(who))
        .cloned()
}

fn rights(a: &Sync, s: &crate::Space, who: crate::AccountId) -> Option<(Role, bool)> {
    held(a, s, who).map(|r| (r.role, r.inherited))
}

/// Implementation note client-27: a space mounted beneath a direct grant follows that
/// grant, whatever happens to a second direct grant higher up.
#[test]
fn inherited_access_follows_the_nearest_direct_grant() {
    let (_srv, a, b, who, [r, c, d]) = overlapping("near");
    let direct = Some((Role::Writer, false));
    let copy = Some((Role::Writer, true));
    assert_eq!(rights(&a, &r, who), Some((Role::Reader, false)));
    assert_eq!((rights(&a, &c, who), rights(&a, &d, who)), (direct, copy));
    for role in [Role::Writer, Role::Reader] {
        block_on(r.set_role(who, role)).unwrap();
        assert_eq!(rights(&a, &r, who), Some((role, false)));
        assert_eq!((rights(&a, &c, who), rights(&a, &d, who)), (direct, copy));
    }
    block_on(b.flush()).unwrap();
    block_on(r.remove_member(who)).unwrap();
    assert_eq!(rights(&a, &r, who), None);
    assert_eq!((rights(&a, &c, who), rights(&a, &d, who)), (direct, copy));
    // Every key above and below was rotated. The remaining grant still opens both.
    block_on(b.flush()).unwrap();
    assert!(!b.inner.space_cell(&r.id()).unwrap().rec().followed);
    let copy = block_on(b.space_by_id(d.id())).unwrap();
    let x = block_on(copy.node("/x")).unwrap().unwrap();
    assert_eq!(block_on(x.read_all()).unwrap(), b"X");
    // The nearer grant still propagates, and removing it ends the inherited access.
    block_on(c.set_role(who, Role::Reader)).unwrap();
    assert_eq!(rights(&a, &d, who), Some((Role::Reader, true)));
    block_on(c.remove_member(who)).unwrap();
    assert_eq!((rights(&a, &c, who), rights(&a, &d, who)), (None, None));
}

/// A member removed from R keeps an old copy of its keyring. New mount keys and members of
/// R that the copy lacks are not tampering in the spaces they can still read.
#[test]
fn a_former_parent_member_trusts_later_child_entries() {
    let (_srv, a, b, who, [r, c, d]) = overlapping("former");
    block_on(b.flush()).unwrap();
    assert!(
        b.inner
            .space_cell(&r.id())
            .is_some_and(|c| c.view().is_some())
    );
    block_on(r.remove_member(who)).unwrap();
    for _ in 0..2 {
        block_on(crate::membership::rotate(
            &a.inner,
            r.id(),
            Vec::new(),
            true,
        ))
        .unwrap();
    }
    block_on(r.put(
        "/later/y",
        PutSource::Bytes(b"Y".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    let later = block_on(a.space_by_id(promote_path(&a, r.id(), "/later"))).unwrap();
    let record = held(&a, &c, who).unwrap();
    block_on(crate::membership::add_member(
        &a.inner,
        later.id(),
        record,
        true,
        None,
    ))
    .unwrap();
    block_on(b.flush()).unwrap();
    for (space, path, bytes) in [(&d, "/x", b"X"), (&later, "/y", b"Y")] {
        assert!(!b.inner.space_cell(&space.id()).unwrap().is_faulted());
        let copy = block_on(b.space_by_id(space.id())).unwrap();
        let node = block_on(copy.node(path)).unwrap().unwrap();
        assert_eq!(block_on(node.read_all()).unwrap(), bytes);
    }
    assert!(!b.inner.space_cell(&c.id()).unwrap().is_faulted());
}

/// Spec 7.5: a member of S' alone can rotate S'. An admin of C who was removed from R names
/// the newest parent key that C knows, not the one from their old copy of R's keyring.
#[test]
fn a_former_parent_member_can_still_administer_the_child() {
    let (srv, a, b, who, [r, c, d]) = overlapping("alone");
    block_on(c.set_role(who, Role::Admin)).unwrap();
    let mut invited = Vec::new();
    for name in ["kept", "dropped"] {
        let mail = format!("alone-{name}@example.org");
        invited.push(join(&srv, &a, &c, &mail).0);
    }
    let dropped = account_of(&invited[1]);
    let b2 = crate::testing::flows::second_device(&srv, &b, "alone-b@example.org");
    block_on(b.flush()).unwrap();
    // Twice, so the old copy cannot even contain the key C names now.
    block_on(r.remove_member(who)).unwrap();
    block_on(crate::membership::rotate(
        &a.inner,
        r.id(),
        Vec::new(),
        true,
    ))
    .unwrap();
    block_on(b.flush()).unwrap();

    let own = block_on(b.space_by_id(c.id())).unwrap();
    let cell = b.inner.space_cell(&c.id()).unwrap();
    let e0 = epoch_of(&cell).unwrap();
    block_on(crate::membership::rotate(
        &b.inner,
        c.id(),
        Vec::new(),
        true,
    ))
    .unwrap();
    block_on(own.remove_member(dropped)).unwrap();
    let link = block_on(crate::membership::share_link(&b.inner, c.id(), false)).unwrap();
    block_on(own.remove_link(link.member)).unwrap();
    assert_eq!(epoch_of(&cell), Some(e0 + 3));
    // Without history, so with a bridge to the previous parent key.
    let late = invitee(&srv, "alone-late@example.org", false);
    let invite = opts("alone-late@example.org", false, Delivery::SelfDelivered);
    let invite = block_on(own.share("/", invite)).unwrap();
    block_on(late.accept_invite(&invite.link, None)).unwrap();
    block_on(crate::invites::complete_pending(&b.inner)).unwrap();
    assert_eq!(epoch_of(&cell), Some(e0 + 4));
    let out = block_on(b.devices().revoke(device_of(&b2))).unwrap();
    assert!(out.incomplete_spaces.is_empty(), "{out:?}");
    assert_eq!(epoch_of(&cell), Some(e0 + 5));

    // Members of R read the new epochs of C and D through R's mount key.
    block_on(own.put(
        "/late",
        PutSource::Bytes(b"L".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(b.flush()).unwrap();
    block_on(a.flush()).unwrap();
    for s in [&r, &c, &d] {
        assert!(!a.inner.space_cell(&s.id()).unwrap().is_faulted());
    }
    let node = block_on(c.node("/late")).unwrap().unwrap();
    assert_eq!(block_on(node.read_all()).unwrap(), b"L");
    assert!(rights(&a, &c, dropped).is_none() && rights(&a, &d, dropped).is_none());
}

/// Implementation note client-28: an admin of R has to be one in every space beneath it.
/// Making someone an admin of R never raises their nearer grant and is refused instead.
#[test]
fn an_admin_needs_admin_rights_in_every_nested_space() {
    let refused = |r: Result<(), Error>, d: &crate::Space| match r {
        Err(Error::InvalidArgument(m)) => assert!(m.contains(&d.id().to_hex()), "{m}"),
        r => panic!("{r:?}"),
    };
    let (_srv, a, _b, who, [r, c, d]) = overlapping("reach");
    refused(block_on(r.set_role(who, Role::Admin)), &c);
    let mut rec = held(&a, &r, who).unwrap();
    block_on(r.remove_member(who)).unwrap();
    (rec.role, rec.checkpointer) = (Role::Admin, true);
    let add = |rec: MemberRecord| {
        block_on(crate::membership::add_member(
            &a.inner,
            r.id(),
            rec,
            true,
            None,
        ))
    };
    refused(add(rec.clone()), &c);
    assert_eq!(rights(&a, &r, who), None);
    assert_eq!(rights(&a, &c, who), Some((Role::Writer, false)));
    assert_eq!(rights(&a, &d, who), Some((Role::Writer, true)));
    // With the nearer grant raised first, both ways work.
    block_on(c.set_role(who, Role::Admin)).unwrap();
    add(rec).unwrap();
    block_on(r.set_role(who, Role::Reader)).unwrap();
    block_on(r.set_role(who, Role::Admin)).unwrap();
    for s in [&r, &c, &d] {
        assert_eq!(rights(&a, s, who).unwrap().0, Role::Admin);
    }
    // Someone who lost C is not an admin there either.
    block_on(r.set_role(who, Role::Reader)).unwrap();
    block_on(c.remove_member(who)).unwrap();
    refused(block_on(r.set_role(who, Role::Admin)), &c);
}

/// Older clients could leave an admin of R as a mere writer of C. Changes of R then name the
/// space in the way, and removing a device leaves the rotation to the other admins.
#[test]
fn an_admin_below_admin_rights_in_a_nested_space_leaves_rotations_to_others() {
    for lost in [false, true] {
        let name = if lost { "gone" } else { "low" };
        let (srv, a, b, who, [r, c, _d]) = overlapping(name);
        let mail = |who: &str| format!("{name}-{who}@example.org");
        let (carol, _) = join(&srv, &a, &r, &mail("carol"));
        let b2 = crate::testing::flows::second_device(&srv, &b, &mail("b"));
        block_on(c.set_role(who, Role::Admin)).unwrap();
        block_on(r.set_role(who, Role::Admin)).unwrap();
        block_on(b.flush()).unwrap();
        if lost {
            block_on(c.remove_member(who)).unwrap();
        } else {
            block_on(c.set_role(who, Role::Writer)).unwrap();
        }
        block_on(b.flush()).unwrap();
        block_on(a.flush()).unwrap();

        let own = block_on(b.space_by_id(r.id())).unwrap();
        let e0 = epoch_of(&a.inner.space_cell(&r.id()).unwrap());
        for denied in [
            block_on(own.remove_member(account_of(&carol))),
            block_on(own.set_role(account_of(&carol), Role::Reader)),
        ] {
            match denied {
                Err(Error::InvalidArgument(m)) => assert!(m.contains(&c.id().to_hex()), "{m}"),
                r => panic!("{r:?}"),
            }
        }
        let out = block_on(b.devices().revoke(device_of(&b2))).unwrap();
        assert!(out.incomplete_spaces.is_empty(), "{out:?}");
        assert!(revoke_duty(&b).is_none());
        block_on(a.flush()).unwrap();
        let cell = a.inner.space_cell(&r.id()).unwrap();
        let v = cell.view().unwrap();
        let key = v.state.key_at(v.state.len(), &MemberId::from(who));
        assert_eq!(key.map(|(_, generation)| generation), Some(1));
        assert_eq!(epoch_of(&cell), e0, "R never rotates without C");
        // C-14.4 step 5: another admin rotates R and everything beneath it.
        srv.clock.advance(61_000);
        block_on(a.flush()).unwrap();
        assert_eq!(epoch_of(&cell), e0.map(|e| e + 1));
        assert!(rotation_rows(&a).is_empty());
        block_on(b.flush()).unwrap();
        assert!(!b.inner.space_cell(&r.id()).unwrap().is_faulted());
    }
}

/// R with C mounted in it, and a member of both who has not seen R's and C's last `n`
/// rotations. Returns that member and the cells of R and C.
fn unseen_rotations(
    name: &str,
    n: u32,
) -> (
    crate::testing::fake::FakeServer,
    Sync,
    [std::rc::Rc<crate::inner::SpaceCell>; 2],
) {
    let mail = |who: &str| format!("{name}-{who}@example.org");
    let (srv, a, r) = setup(&mail("a"));
    block_on(r.put(
        "/c/x",
        PutSource::Bytes(b"X".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(a.flush()).unwrap();
    let c = promote_path(&a, r.id(), "/c");
    let (b, _) = join(&srv, &a, &r, &mail("b"));
    for _ in 0..n {
        block_on(crate::membership::rotate(
            &a.inner,
            r.id(),
            Vec::new(),
            true,
        ))
        .unwrap();
    }
    let cells = [r.id(), c].map(|s| b.inner.space_cell(&s).unwrap());
    (srv, b, cells)
}

fn epoch_of(c: &crate::inner::SpaceCell) -> Option<u32> {
    c.view().unwrap().state.current_epoch()
}

/// The child's new epoch can arrive before the parent's. Failing to read the parent at that
/// moment says nothing about the entry: it is verified again later.
#[test]
fn a_failed_parent_read_is_not_tampering() {
    use fsync_proto::ErrorCode::{Internal, RateLimited, Unavailable};
    let (srv, b, [r, c]) = unseen_rotations("flaky", 1);
    let e0 = epoch_of(&c).unwrap();
    let path = format!("/v1/spaces/{}/keyring", r.id.to_hex());
    for code in [Unavailable, RateLimited, Internal] {
        let (path, failed) = (path.clone(), code.clone());
        srv.set_intercept(move |req| {
            req.url
                .contains(&path)
                .then(|| crate::testing::flows::problem_resp(failed.clone()))
        });
        let e = block_on(crate::sync_loop::catch_up(&b.inner, &c)).unwrap_err();
        assert_eq!(e.code(), Some(&code));
        assert!(!c.is_faulted());
        assert_eq!(epoch_of(&c), Some(e0), "not accepted unchecked");
    }
    srv.set_intercept(|_| None);
    block_on(b.flush()).unwrap();
    assert!(!c.is_faulted() && !r.is_faulted());
    assert_eq!(epoch_of(&c), Some(e0 + 1));
}

/// A long parent keyring spans several responses (also inside a removal run).
#[test]
fn the_whole_parent_keyring_is_read_before_judging_a_child() {
    let (srv, b, [_, c]) = unseen_rotations("paged", 3);
    let e0 = epoch_of(&c).unwrap();
    srv.state.borrow_mut().page_max = 1;
    block_on(crate::sync_loop::catch_up(&b.inner, &c)).unwrap();
    assert!(!c.is_faulted());
    assert_eq!(epoch_of(&c), Some(e0 + 3));
}

/// A device that lost the parent's key cannot check the parent's mount keys, like someone
/// who was never a member there.
#[test]
fn a_parent_this_device_cannot_read_does_not_fault_the_child() {
    let (srv, b, [r, c]) = unseen_rotations("unheld", 1);
    let e0 = epoch_of(&c).unwrap();
    let path = format!("/v1/spaces/{}/keyring", r.id.to_hex());
    srv.set_intercept(move |req| {
        req.url
            .contains(&path)
            .then(|| crate::testing::flows::problem_resp(fsync_proto::ErrorCode::KeyNotHeld))
    });
    block_on(crate::sync_loop::catch_up(&b.inner, &c)).unwrap();
    assert!(!c.is_faulted());
    assert_eq!(epoch_of(&c), Some(e0 + 1));
}

/// The server claims that the keyring of `s` ends at entry `last`.
fn hide_keyring_after(srv: &crate::testing::fake::FakeServer, s: crate::SpaceId, last: u32) {
    use fsync_proto::codec::{from_seq, to_seq};
    use fsync_proto::keyring::KeyringEntry;
    let path = format!("/v1/spaces/{}/keyring", s.to_hex());
    srv.set_tamper(move |req, resp| {
        if req.url.contains(&path) {
            let all = from_seq::<KeyringEntry>(&resp.body);
            let kept: Vec<_> = all.map(|e| e.unwrap()).filter(|e| e.n <= last).collect();
            resp.body = to_seq(&kept);
        }
    });
}

/// Once the parent was read, a key it does not contain is still tampering.
#[test]
fn a_parent_key_missing_after_a_full_read_faults_the_child() {
    let (srv, b, [r, c]) = unseen_rotations("withheld", 1);
    hide_keyring_after(&srv, r.id, r.rec().keyring_n as u32);
    let e = block_on(crate::sync_loop::catch_up(&b.inner, &c)).unwrap_err();
    assert!(matches!(e, Error::Tamper(_)), "{e:?}");
    assert!(c.is_faulted());
}

/// Older clients copied the higher grant's role past the nearer grant. The next change to
/// either grant, here a removal, takes back what the nearer one does not allow.
#[test]
fn removal_takes_back_rights_an_older_client_copied_too_far() {
    let (_srv, a, _b, who, [r, c, d]) = overlapping("undo");
    let id = a.inner.ready_identity().unwrap();
    let raise = async |inner: &crate::inner::Inner, _: &[crate::SpaceId]| {
        let mut drafts = Vec::new();
        for s in [&r, &d] {
            let cell = inner.space_cell(&s.id()).unwrap();
            let mut draft = crate::keyring::change::Draft::of(&cell)?;
            let mut record = held(&a, s, who).unwrap();
            record.role = Role::Admin;
            record.checkpointer = true;
            draft.push(
                inner,
                KeyringBody::Member(MemberBody::Change { record }),
                &id,
            )?;
            drafts.push(draft);
        }
        Ok(crate::keyring::change::Built {
            drafts,
            batches: Vec::new(),
        })
    };
    block_on(crate::keyring::change::run(&a.inner, r.id(), true, raise)).unwrap();
    assert_eq!(rights(&a, &d, who), Some((Role::Admin, true)));
    block_on(r.remove_member(who)).unwrap();
    assert_eq!(rights(&a, &c, who), Some((Role::Writer, false)));
    let left = held(&a, &d, who).unwrap();
    assert_eq!((left.role, left.inherited), (Role::Writer, true));
    assert!(!left.checkpointer);
}

/// A server that has not been upgraded still accepts a removal. Changing the higher role
/// is refused there instead of raising the narrower access.
#[test]
fn overlapping_removal_works_on_an_older_server() {
    let (srv, a, _b, who, [r, c, d]) = overlapping("old");
    block_on(c.set_role(who, Role::Reader)).unwrap();
    srv.state.borrow_mut().old_propagation = true;
    assert!(block_on(r.set_role(who, Role::Writer)).is_err());
    assert_eq!(rights(&a, &r, who), Some((Role::Reader, false)));
    assert_eq!(rights(&a, &d, who), Some((Role::Reader, true)));
    block_on(r.remove_member(who)).unwrap();
    assert_eq!(rights(&a, &r, who), None);
    assert_eq!(rights(&a, &c, who), Some((Role::Reader, false)));
    assert_eq!(rights(&a, &d, who), None);
    // An upgraded server can restore the access by adding the higher grant again.
    srv.state.borrow_mut().old_propagation = false;
    let mut rec = held(&a, &c, who).unwrap();
    rec.role = Role::Writer;
    block_on(crate::membership::add_member(
        &a.inner,
        r.id(),
        rec,
        true,
        None,
    ))
    .unwrap();
    assert_eq!(rights(&a, &d, who), Some((Role::Reader, true)));
}

/// Pending C-14.4 step 5 rotations (durable `meta` rows, Implementation note client-21).
fn rotation_rows(s: &Sync) -> Vec<(Vec<u8>, Vec<u8>)> {
    block_on(s.inner.db.scan_prefix(
        crate::store::table::META,
        crate::store::meta_key::ROTATION_PREFIX,
    ))
    .unwrap()
}

fn revoke_duty(s: &Sync) -> Option<crate::store::RevokeDuty> {
    block_on(s.inner.db.get_rec(
        crate::store::table::META,
        crate::store::meta_key::REVOKE_DUTY,
    ))
    .unwrap()
}

fn device_of(s: &Sync) -> crate::DeviceId {
    match s.account_status() {
        AccountStatus::Ready { device_id, .. } => device_id,
        x => panic!("{x:?}"),
    }
}

fn unavailable() -> crate::host::HttpResponse {
    let p = fsync_proto::Problem::new(fsync_proto::ErrorCode::Unavailable, "x");
    crate::host::HttpResponse {
        status: p.status,
        headers: Vec::new(),
        body: serde_json::to_vec(&p).unwrap(),
    }
}

/// ROB-1 regression (C-14.4 steps 2–4, spec 4.2 "Removing a device MUST rotate every account
/// key it held", spec 13.3): a revocation whose keyring append fails after the chain
/// entries landed is durable and is finished by `periodic()`: the space ends up naming the
/// new key generation with a new epoch, and the duty is gone.
#[test]
fn revocation_resumes_after_failure() {
    let (srv, a, s) = setup("rr-a@example.org");
    let phone = crate::testing::flows::second_device(&srv, &a, "rr-a@example.org");
    let c = a.inner.space_cell(&s.id()).unwrap();
    let e0 = c.view().unwrap().state.current_epoch().unwrap();
    srv.set_intercept(|req| {
        (req.method == crate::host::Method::Post && req.url.ends_with("/v1/keyring"))
            .then(unavailable)
    });
    assert!(block_on(a.devices().revoke(device_of(&phone))).is_err());
    let chain = block_on(crate::account::onboard::own_chain(&a.inner)).unwrap();
    let pk = chain.primary_key_id();
    assert_eq!(chain.current_generation(&pk).unwrap().generation, 1);
    let me = MemberId::from(account_of(&a));
    let v = c.view().unwrap();
    assert_eq!(v.state.key_at(v.state.len(), &me), Some((pk, 0)));
    assert!(
        revoke_duty(&a).is_some(),
        "the unfinished revocation is durable"
    );
    // Still failing: the duty survives a periodic run.
    block_on(crate::sync_loop::periodic(&a.inner, false)).unwrap();
    assert!(revoke_duty(&a).is_some());
    srv.set_intercept(|_| None);
    block_on(crate::sync_loop::periodic(&a.inner, false)).unwrap();
    let v = c.view().unwrap();
    assert_eq!(v.state.key_at(v.state.len(), &me), Some((pk, 1)));
    assert_eq!(v.state.current_epoch(), Some(e0 + 1));
    assert!(revoke_duty(&a).is_none());
    // Calling revoke again is a no-op that succeeds.
    assert!(
        block_on(a.devices().revoke(device_of(&phone)))
            .unwrap()
            .unrotated
            .is_empty()
    );
    assert_eq!(c.view().unwrap().state.current_epoch(), Some(e0 + 1));
}

/// SEC-3 regression (C-14.4 step 4 "for every space whose membership names a rotated key",
/// spec 7.3): a space of the account in another application's namespace, not followed by
/// the revoking client, also gets the `account-key` entry and (as admin) the epoch rotation.
#[test]
fn revocation_reaches_unfollowed_spaces() {
    let (srv, a, s) = setup("ru-a@example.org");
    // A tablet of another application (namespace) creates a space there.
    let mut cfg = crate::testing::config("tablet");
    cfg.namespace = "org.example.other".into();
    let host = Host::new(srv.clone(), MemoryStore::new(), srv.clock.clone())
        .with_id_tokens(crate::testing::TestIdTokens::new("ru-a@example.org"));
    let tablet = block_on(Sync::open(cfg, host)).unwrap();
    let pe = block_on(tablet.request_enrollment(KeyChoice::Primary)).unwrap();
    block_on(a.devices().approve(&pe.enrollment_id, KeyChoice::Primary)).unwrap();
    assert!(matches!(
        block_on(tablet.await_enrollment()).unwrap(),
        EnrollmentOutcome::Approved { .. }
    ));
    let other = block_on(tablet.create_space("notes")).unwrap();
    block_on(other.put("/n", PutSource::Bytes(b"n".to_vec()), PutOptions::default())).unwrap();
    block_on(tablet.flush()).unwrap();
    let phone = crate::testing::flows::second_device(&srv, &a, "ru-a@example.org");
    block_on(a.flush()).unwrap();
    assert!(a.inner.space_cell(&other.id()).is_none(), "not followed");
    let to = tablet.inner.space_cell(&other.id()).unwrap();
    let e0 = to.view().unwrap().state.current_epoch().unwrap();
    block_on(a.devices().revoke(device_of(&phone))).unwrap();
    let chain = block_on(crate::account::onboard::own_chain(&a.inner)).unwrap();
    let pk = chain.primary_key_id();
    let me = MemberId::from(account_of(&a));
    for c in [
        a.inner.space_cell(&s.id()).unwrap(),
        a.inner.space_cell(&other.id()).unwrap(),
    ] {
        let v = c.view().unwrap();
        assert_eq!(v.state.key_at(v.state.len(), &me), Some((pk, 1)));
        assert_eq!(
            v.state.min_chain_len(&account_of(&a), v.state.len()),
            chain.len()
        );
    }
    assert!(!a.inner.space_cell(&other.id()).unwrap().rec().followed);
    block_on(tablet.flush()).unwrap();
    assert_eq!(to.view().unwrap().state.current_epoch(), Some(e0 + 1));
    let ts = block_on(tablet.space_by_id(other.id())).unwrap();
    block_on(ts.put("/m", PutSource::Bytes(b"m".to_vec()), PutOptions::default())).unwrap();
    block_on(tablet.flush()).unwrap();
}

/// SEC-5 regression (C-14.4 step 5, spec 7.3 "An admin SHOULD rotate the epoch promptly"):
/// the rotation owed after another member's `account-key` entry is a durable row written
/// with the entry's verification; a transient failure keeps it, and it is deleted once the
/// rotation lands.
#[test]
fn admin_rotation_survives_failure() {
    let (srv, a, s) = setup("af-a@example.org");
    let (b, _bs) = join(&srv, &a, &s, "af-b@example.org");
    let b2 = crate::testing::flows::second_device(&srv, &b, "af-b@example.org");
    let c = a.inner.space_cell(&s.id()).unwrap();
    block_on(a.flush()).unwrap();
    let e0 = c.view().unwrap().state.current_epoch().unwrap();
    block_on(b.devices().revoke(device_of(&b2))).unwrap();
    block_on(a.flush()).unwrap();
    assert_eq!(rotation_rows(&a).len(), 1);
    srv.clock.advance(61_000);
    srv.set_intercept(|req| {
        (req.method == crate::host::Method::Post && req.url.ends_with("/v1/keyring"))
            .then(unavailable)
    });
    block_on(crate::membership::run_rotations(&a.inner)).unwrap();
    assert_eq!(rotation_rows(&a).len(), 1, "kept after a transient failure");
    assert_eq!(c.view().unwrap().state.current_epoch(), Some(e0));
    srv.set_intercept(|_| None);
    block_on(crate::membership::run_rotations(&a.inner)).unwrap();
    assert_eq!(c.view().unwrap().state.current_epoch(), Some(e0 + 1));
    assert!(rotation_rows(&a).is_empty());
}

/// SPEC-1 regression (server.md S-10.5.4 "at most 10,000 (client repeats)", spec 7.3 "The
/// keyring is never truncated"; server-review-1 16 MiB early stop): with one entry per
/// served page, short responses the client cannot tell from the end, every keyring and
/// chain fetch spans many responses until an empty one; a page that ends inside a removal
/// run (its epoch on the next page) is not reported as tamper, and a fresh device verifies
/// the whole keyring.
#[test]
fn keyring_and_chain_served_in_pages() {
    let srv = crate::testing::flows::server();
    srv.state.borrow_mut().page_max = 1;
    let a = open(&srv, &MemoryStore::new(), "pg-a@example.org", "laptop");
    crate::testing::flows::signed_up(&a);
    let s = block_on(a.create_space("files")).unwrap();
    block_on(a.flush()).unwrap();
    let (b, _bs) = join(&srv, &a, &s, "pg-b@example.org");
    block_on(s.remove_member(account_of(&b))).unwrap();
    let c = a.inner.space_cell(&s.id()).unwrap();
    assert!(!c.is_faulted());
    let n = c.rec().keyring_n;
    assert!(n >= 4);
    // A fresh device of the same account reads the chain and keyring page by page.
    let a2 = crate::testing::flows::second_device(&srv, &a, "pg-a@example.org");
    let c2 = a2.inner.space_cell(&s.id()).unwrap();
    assert!(!c2.is_faulted(), "{:?}", c2.rec().fault_report());
    assert_eq!(c2.rec().keyring_n, n);
    let keyring_gets = srv
        .state
        .borrow()
        .log
        .iter()
        .filter(|(m, p)| *m == crate::host::Method::Get && p.ends_with("/keyring"))
        .count();
    assert!(keyring_gets as i64 > n, "one request per served entry");
}

/// SPEC-2 regression (API "Pagination": "`next` is present when more remain; pass it as
/// `after`"): an admin's invite list longer than the server's default page (100) is read
/// whole.
#[test]
fn invite_list_is_paged() {
    let (srv, _a, s) = setup("il-a@example.org");
    srv.state.borrow_mut().list_max = 40;
    for i in 0..105 {
        block_on(s.share(
            "/",
            crate::invites::tests::opts(
                &format!("il-{i}@example.org"),
                true,
                Delivery::SelfDelivered,
            ),
        ))
        .unwrap();
    }
    let before = srv.state.borrow().log.len();
    assert_eq!(block_on(s.invites()).unwrap().len(), 105);
    let lists = srv.state.borrow().log[before..]
        .iter()
        .filter(|(_, p)| p.ends_with("/invites"))
        .count();
    assert_eq!(lists, 3, "three pages of at most 40");
}

#[test]
fn share_promotes_pending_contents_and_recopies_only_active_local_links() {
    let (srv, sync, space) = setup("links@example.org");
    let folder = block_on(space.mkdir("/team")).unwrap();
    let file = block_on(folder.create_file(
        "item",
        PutSource::Bytes(b"new".to_vec()),
        PutOptions::default(),
    ))
    .unwrap();
    block_on(file.write(PutSource::Bytes(b"latest".to_vec()), PutOptions::default())).unwrap();
    let first = block_on(folder.create_saved_link(LinkRights::Read)).unwrap();
    assert!(!format!("{first:?}").contains('#'));
    let mount = block_on(space.directory()).unwrap();
    let m = block_on(mount.children(fsync_tree::ROOT, None, 2))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(m.mount, Some(first.space_id));
    let second = block_on(
        block_on(space.node_by_id(m.id))
            .unwrap()
            .unwrap()
            .share_link(LinkRights::Read),
    )
    .unwrap();
    assert_eq!(second.space_id, first.space_id);
    assert_ne!(second.member, first.member);
    let child = block_on(sync.space_by_id(first.space_id)).unwrap();
    assert_eq!(
        block_on(child.saved_link(first.member)).unwrap().as_ref(),
        Some(&first)
    );
    assert!(block_on(child.saved_link(second.member)).unwrap().is_none());
    let open = |url: &str| {
        block_on(Sync::open_link(
            crate::testing::config("viewer"),
            Host::new(srv.clone(), MemoryStore::new(), srv.clock.clone()),
            url,
        ))
    };
    let viewer = open(&first.url).unwrap();
    assert_eq!(block_on(viewer.read_all("/item")).unwrap(), b"latest");
    block_on(child.remove_link(first.member)).unwrap();
    assert!(block_on(child.saved_link(first.member)).unwrap().is_none());
    assert!(block_on(viewer.sync()).is_err());
    assert_eq!(
        block_on(open(&second.url).unwrap().read_all("/item")).unwrap(),
        b"latest"
    );
}

/// A permanent-looking denial may have happened after other updates committed.
/// It must be reported and must not erase the durable step-4 retry.
#[test]
fn denied_space_update_leaves_removal_pending() {
    let (srv, a, s) = setup("revoke-denied@example.org");
    let phone = crate::testing::flows::second_device(&srv, &a, "revoke-denied@example.org");
    let cell = a.inner.space_cell(&s.id()).unwrap();
    let epoch = cell.view().unwrap().state.current_epoch().unwrap();
    srv.set_intercept(|req| {
        (req.method == crate::host::Method::Post && req.url.ends_with("/v1/keyring")).then(|| {
            let p = crate::Problem::new(crate::ProtoErrorCode::NotAdmin, "access denied");
            crate::host::HttpResponse {
                status: p.status,
                headers: Vec::new(),
                body: serde_json::to_vec(&p).unwrap(),
            }
        })
    });
    let result = block_on(a.devices().revoke(device_of(&phone))).unwrap();
    assert_eq!(result.incomplete_spaces, vec![s.id()]);
    assert!(block_on(a.devices().revocation_pending()).unwrap());
    block_on(a.flush()).unwrap();
    assert!(block_on(a.devices().revocation_pending()).unwrap());
    srv.set_intercept(|_| None);
    block_on(a.flush()).unwrap();
    assert!(!block_on(a.devices().revocation_pending()).unwrap());
    assert_eq!(cell.view().unwrap().state.current_epoch(), Some(epoch + 1));
}

#[test]
fn unverified_removal_requests_a_lock_without_wiping_a_valid_device() {
    use crate::testing::{config, flows};

    struct Expired;
    impl crate::IdTokenSource for Expired {
        async fn id_token(&self, _: bool) -> Result<String, crate::HostError> {
            panic!("an inconclusive removal check should not trigger a deferrable login");
        }
        async fn session_id_token(&self) -> Result<Option<String>, crate::HostError> {
            Ok(None)
        }
    }

    let server = flows::server();
    let store = MemoryStore::new();
    let email = "reauth@example.org";
    let current = open(&server, &store, email, "tablet");
    flows::signed_up(&current);
    let id = current.account_status();
    drop(current);
    let host =
        Host::new(server.clone(), store.clone(), server.clock.clone()).with_id_tokens(Expired);
    let client = block_on(Sync::open(config("tablet"), host)).unwrap();
    let mut events = client.events();
    block_on(crate::account::onboard::check_removed(&client.inner)).unwrap();
    assert_eq!(
        block_on(events.next()),
        Some(Event::DeviceVerificationRequired)
    );
    assert_eq!(client.account_status(), id);
    drop(client);
    let reopened = open(&server, &store, email, "tablet");
    assert!(!block_on(reopened.devices().removed()).unwrap());
    assert_eq!(reopened.account_status(), id);
}

// Exercise the signed add-key API with a recovery copy made for a different
// app. A direct grant for this key is still valid on the original device.
fn add_app_with_wrong_copy(holder: &Sync) -> fsync_proto::ids::KeyId {
    use crate::account::build::{EntrySigner, add_own_key_body, append_entry};
    use fsync_crypto::kem::KemKeyPair;
    use fsync_proto::chain::ChainBody;
    let id = holder.inner.ready_identity().unwrap();
    let key = KemKeyPair::generate().unwrap();
    let other = KemKeyPair::generate().unwrap();
    let me = id.device_id();
    block_on(append_entry(
        &holder.inner,
        &id.account_id(),
        crate::api::Auth::Session,
        &EntrySigner::Device(me, &id.creds.keys.sig),
        |chain| {
            let make = |k| add_own_key_body(chain, k, "app", &me, id.creds.keys.kem.public_key());
            let ChainBody::AddKey(mut entry) = make(&key)? else {
                unreachable!()
            };
            let ChainBody::AddKey(copy) = make(&other)? else {
                unreachable!()
            };
            entry.wrapped_to_primary = copy.wrapped_to_primary;
            Ok(ChainBody::AddKey(entry))
        },
    ))
    .unwrap();
    fsync_proto::ids::key_id(key.public_key().as_bytes())
}

#[test]
fn app_copy_error_is_reported_without_blocking_revocation_or_recovery() {
    let email = "app-copy@example.org";
    let (srv, owner, space) = setup(email);
    let master = block_on(owner.recovery().replace_master_key()).unwrap();
    let groups = crate::account::master_groups(&master.text);
    let answers: Vec<_> = master
        .ask_groups
        .iter()
        .map(|i| (*i, groups[usize::from(*i) - 1].to_string()))
        .collect();
    block_on(owner.confirm_master_key(&answers)).unwrap();
    let phone = crate::testing::flows::second_device(&srv, &owner, email);
    let tablet = crate::testing::flows::second_device(&srv, &owner, email);
    let key = add_app_with_wrong_copy(&tablet);
    let list = block_on(owner.devices().list()).unwrap();
    let warned: Vec<_> = list
        .iter()
        .filter(|d| d.recovery_unavailable)
        .map(|d| d.device_id)
        .collect();
    assert_eq!(warned, [device_of(&tablet)]);
    let cell = owner.inner.space_cell(&space.id()).unwrap();
    let before = cell.view().unwrap().state.current_epoch().unwrap();
    let outcome = block_on(owner.devices().revoke(device_of(&phone))).unwrap();
    assert_eq!(outcome.unrecoverable, [key]);
    assert!(outcome.incomplete_spaces.is_empty());
    let chain = block_on(crate::account::onboard::own_chain(&owner.inner)).unwrap();
    assert!(!chain.device_current(&device_of(&phone)));
    assert_eq!(
        chain
            .current_generation(&chain.primary_key_id())
            .unwrap()
            .generation,
        1
    );
    assert_eq!(cell.view().unwrap().state.current_epoch(), Some(before + 1));
    let replacement = open(&srv, &MemoryStore::new(), email, "replacement");
    let recovered = block_on(replacement.recover(&master.text)).unwrap();
    assert_eq!(recovered.unrecoverable, [key]);
    assert!(
        recovered
            .other_devices
            .iter()
            .any(|d| d.device_id == device_of(&tablet) && d.recovery_unavailable)
    );
    assert!(
        replacement
            .inner
            .identity()
            .unwrap()
            .akey(&key, 0)
            .is_none()
    );
    // Keep the holder of the missing key, remove the old primary.
    block_on(recovered.complete(&replacement, vec![device_of(&owner)])).unwrap();
    let chain = block_on(crate::account::onboard::own_chain(&replacement.inner)).unwrap();
    assert!(chain.holds_key(&device_of(&tablet), &key));
}

#[test]
fn app_holder_rotates_and_updates_its_spaces_on_sync() {
    check_holder_rotation(true);
}

#[test]
fn app_holder_checks_for_removals_against_an_older_server() {
    check_holder_rotation(false);
}

#[test]
fn a_refused_removal_is_never_queued_by_an_app_device() {
    let email = "app-remove@example.org";
    let (srv, owner, _) = setup(email);
    let app = open(&srv, &MemoryStore::new(), email, "app");
    let pair = block_on(app.request_enrollment(KeyChoice::Own)).unwrap();
    block_on(owner.devices().approve(&pair.enrollment_id, KeyChoice::Own)).unwrap();
    block_on(app.await_enrollment()).unwrap();
    assert!(!app.devices().can_remove());
    assert!(owner.devices().can_remove());
    let result = block_on(app.devices().revoke(device_of(&owner)));
    assert!(matches!(result, Err(Error::InvalidArgument(_))));
    assert_eq!(revoke_duty(&app), None);
}

fn check_holder_rotation(hint: bool) {
    let email = "holder-rotation@example.org";
    let (srv, owner, _) = setup(email);
    let phone = crate::testing::flows::second_device(&srv, &owner, email);
    let app = open(&srv, &MemoryStore::new(), email, "app");
    let pair = block_on(app.request_enrollment(KeyChoice::Own)).unwrap();
    block_on(owner.devices().approve(&pair.enrollment_id, KeyChoice::Own)).unwrap();
    block_on(app.await_enrollment()).unwrap();
    let root = block_on(app.create_space("private")).unwrap();
    let cell = app.inner.space_cell(&root.id()).unwrap();
    let epoch = cell.view().unwrap().state.current_epoch().unwrap();
    let me = MemberId::from(account_of(&app));
    let key = {
        let view = cell.view().unwrap();
        view.state.key_at(view.state.len(), &me).unwrap().0
    };
    if hint {
        // Earlier builds could leave a denied removal in the outbox.
        // It must neither remove the primary nor stall this app's rotation.
        block_on(super::save_revoke_duty(
            &app.inner,
            Some(&crate::store::RevokeDuty {
                devices: vec![device_of(&owner)],
                put_blob: true,
                primary_gen: 0,
            }),
        ))
        .unwrap();
    }
    let result = block_on(owner.devices().revoke(device_of(&phone))).unwrap();
    assert_eq!(result.unrotated, [key]);
    assert!(result.without_holder.is_empty());
    if !hint {
        srv.set_tamper(|req, resp| {
            if req.url.contains("/v1/spaces?") {
                let mut page: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
                page.as_object_mut().unwrap().remove("account_chain_len");
                resp.body = serde_json::to_vec(&page).unwrap();
            }
        });
        srv.clock.advance(61_000);
    }
    // No explicit device listing or separate user action on the app.
    block_on(app.flush()).unwrap();
    assert_eq!(revoke_duty(&app), None);
    let view = cell.view().unwrap();
    assert_eq!(view.state.key_at(view.state.len(), &me), Some((key, 1)));
    assert_eq!(view.state.current_epoch(), Some(epoch + 1));
    block_on(app.flush()).unwrap();
    assert_eq!(cell.view().unwrap().state.len(), view.state.len());
    let again = block_on(owner.devices().revoke(device_of(&phone))).unwrap();
    assert!(again.unrotated.is_empty());
}

#[test]
fn later_removals_do_not_report_unrelated_orphaned_app_keys() {
    let email = "orphaned-app@example.org";
    let (srv, owner, _) = setup(email);
    let mut keys = Vec::new();
    for label in ["one", "two"] {
        let app = open(&srv, &MemoryStore::new(), email, label);
        let pair = block_on(app.request_enrollment(KeyChoice::Own)).unwrap();
        block_on(owner.devices().approve(&pair.enrollment_id, KeyChoice::Own)).unwrap();
        block_on(app.await_enrollment()).unwrap();
        let key = block_on(app.devices().list())
            .unwrap()
            .into_iter()
            .find(|d| d.this_device)
            .unwrap()
            .keys[0];
        keys.push((device_of(&app), key));
    }
    for (device, key) in keys {
        let result = block_on(owner.devices().revoke(device)).unwrap();
        assert_eq!(result.unrotated, [key]);
        assert_eq!(result.without_holder, [key]);
    }
}

#[test]
fn app_copy_is_repaired_when_a_direct_grant_is_available() {
    let email = "repair-copy@example.org";
    let (srv, owner, _) = setup(email);
    let phone = crate::testing::flows::second_device(&srv, &owner, email);
    let tablet = crate::testing::flows::second_device(&srv, &owner, email);
    let key = add_app_with_wrong_copy(&owner);
    block_on(tablet.devices().list()).unwrap();
    assert!(tablet.inner.identity().unwrap().akey(&key, 0).is_none());
    let out = block_on(owner.devices().revoke(device_of(&phone))).unwrap();
    assert!(out.unrecoverable.is_empty());
    let devices = block_on(tablet.devices().list()).unwrap();
    assert!(!devices.iter().any(|d| d.recovery_unavailable));
    // The lost phone could read app copies, so the direct holder also
    // rotated the app key. Its new generation is readable by this tablet.
    assert!(tablet.inner.identity().unwrap().akey(&key, 1).is_some());
    // Reading a copy does not confer permission to rotate as a direct holder.
    let revoked = block_on(tablet.devices().revoke(device_of(&owner))).unwrap();
    assert_eq!(revoked.unrotated, [key]);
    assert!(revoked.unrecoverable.is_empty());
}

#[test]
fn recovery_rotates_an_app_key_after_earlier_removal_of_its_only_holder() {
    check_recovered_rotation(true);
}

#[test]
fn recovery_rotates_app_keys_readable_by_the_removed_primary() {
    check_recovered_rotation(false);
}

fn check_recovered_rotation(remove_app_first: bool) {
    use crate::testing::flows::{server, signed_up};
    let email = "recover-rotate@example.org";
    let srv = server();
    let first = open(&srv, &MemoryStore::new(), email, "laptop");
    let master = signed_up(&first);
    let tablet = open(&srv, &MemoryStore::new(), email, "tablet");
    let pair = block_on(tablet.request_enrollment(KeyChoice::Own)).unwrap();
    block_on(first.devices().approve(&pair.enrollment_id, KeyChoice::Own)).unwrap();
    block_on(tablet.await_enrollment()).unwrap();
    let key = block_on(tablet.devices().list())
        .unwrap()
        .into_iter()
        .find(|d| d.this_device)
        .unwrap()
        .keys[0];
    if remove_app_first {
        let out = block_on(first.devices().revoke(device_of(&tablet))).unwrap();
        assert_eq!(out.unrotated, [key]);
    }
    let replacement = open(&srv, &MemoryStore::new(), email, "replacement");
    let recovered = block_on(replacement.recover(&master)).unwrap();
    let remove = if remove_app_first {
        // Neither requested target originally held the app key directly.
        vec![]
    } else {
        vec![device_of(&first)]
    };
    let ceremony = block_on(recovered.complete(&replacement, remove)).unwrap();
    let groups = crate::account::master_groups(&ceremony.text);
    let answers: Vec<_> = ceremony
        .ask_groups
        .iter()
        .map(|i| (*i, groups[usize::from(*i) - 1].to_string()))
        .collect();
    block_on(replacement.confirm_master_key(&answers)).unwrap();
    let chain = block_on(crate::account::onboard::own_chain(&replacement.inner)).unwrap();
    assert_eq!(chain.current_generation(&key).unwrap().generation, 1);
    assert!(chain.holds_key(&device_of(&replacement), &key));
    assert_eq!(
        chain.holds_key(&device_of(&tablet), &key),
        !remove_app_first
    );
    // The earlier removal cannot cause another rotation of the new generation.
    let again = block_on(replacement.devices().revoke(device_of(&first))).unwrap();
    assert!(again.unrotated.is_empty());
    let chain = block_on(crate::account::onboard::own_chain(&replacement.inner)).unwrap();
    assert_eq!(chain.current_generation(&key).unwrap().generation, 1);
}

/// This replica has never authored a keyring entry. Loading just the
/// authors' chains on restart would turn an app reader into an admin.
#[test]
fn indirect_app_member_stays_a_reader_after_offline_reopen() {
    let (srv, owner, space) = setup("owner@example.org");
    let db = MemoryStore::new();
    let email = "reader@example.org";
    let primary = open(&srv, &db, email, "laptop");
    crate::testing::flows::signed_up(&primary);
    let app = open(&srv, &MemoryStore::new(), email, "notes");
    let pair = block_on(app.request_enrollment(KeyChoice::Own)).unwrap();
    block_on(
        primary
            .devices()
            .approve(&pair.enrollment_id, KeyChoice::Own),
    )
    .unwrap();
    block_on(app.await_enrollment()).unwrap();
    let mut options = opts(email, true, Delivery::SelfDelivered);
    options.role = Role::Admin;
    let invite = block_on(space.share("/", options)).unwrap();
    block_on(app.accept_invite(&invite.link, None)).unwrap();
    block_on(space.complete_invite(invite.invite_id, true)).unwrap();
    block_on(owner.flush()).unwrap();
    block_on(app.flush()).unwrap();
    let direct = app.inner.space_cell(&space.id()).unwrap();
    assert!(crate::checkpoint::may_checkpoint(&app.inner, &direct));

    block_on(primary.flush()).unwrap();
    let check = |reader: &Sync| {
        let shared = block_on(reader.space_by_id(space.id())).unwrap();
        assert_eq!(shared.verified_info().unwrap().role, Role::Reader);
        let cell = reader.inner.space_cell(&space.id()).unwrap();
        assert!(!crate::checkpoint::may_checkpoint(&reader.inner, &cell));
        assert!(matches!(
            block_on(shared.mkdir("/no-grant")),
            Err(Error::InvalidArgument(_))
        ));
    };
    check(&primary);
    drop(primary);
    srv.set_intercept(|_| panic!("offline reopen must use cached grants"));
    check(&open(&srv, &db, email, "laptop"));
}
