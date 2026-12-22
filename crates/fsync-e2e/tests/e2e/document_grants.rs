//! Existing namespaces, including a promoted document root, grant access
//! without exposing deleted content, prior tags or the old Loro frontier.
use std::time::Duration;

use fsync_client::{
    Delivery, Error, KeyChoice, Role, Space, SpaceId,
    document::{Content, Document, Edit, Style},
};
use fsync_e2e::{DeviceOpts, TestDevice, TestEnv, eventually, run_local};

use crate::sharing::opts;

fn replace(old: &str, text: &str) -> Edit {
    Edit::Splice {
        at: 0,
        delete: old.chars().count(),
        insert: text.into(),
    }
}

async fn grant(space: &Space, path: &str, target: &TestDevice, history: bool) -> SpaceId {
    let invitation = space
        .share(
            path,
            opts(
                &target.person.email,
                Role::Writer,
                history,
                Delivery::SelfDelivered,
            ),
        )
        .await
        .unwrap();
    target
        .sync
        .accept_invite(&invitation.link, None)
        .await
        .unwrap()
}

async fn wait_doc(device: &TestDevice, space: SpaceId, path: &str, text: &str) -> Document {
    eventually(&[device], "read the shared document", || async {
        let space = device.sync.space_by_id(space).await.ok()?;
        let doc = space.node(path).await.ok()??.document().await.ok()?;
        (doc.read().await.ok()?.text() == text).then_some(doc)
    })
    .await
}

async fn draft(doc: &Document) -> (Content, Content) {
    doc.edit(&[
        replace("", "redacted draft"),
        Edit::Field {
            key: "private".into(),
            value: Some("hidden location".into()),
        },
        Edit::InsertItem {
            at: 0,
            value: "removed task".into(),
        },
    ])
    .await
    .unwrap();
    doc.tag("private label").await.unwrap();
    let private = doc.read().await.unwrap();
    doc.edit(&[
        replace("redacted draft", "shared 🌊"),
        Edit::Format {
            start: 0,
            end: 6,
            style: Style::Bold,
            enabled: true,
        },
        Edit::Field {
            key: "private".into(),
            value: None,
        },
        Edit::Field {
            key: "public".into(),
            value: Some("weather".into()),
        },
        Edit::DeleteItem { at: 0 },
        Edit::InsertItem {
            at: 0,
            value: "buy tickets".into(),
        },
    ])
    .await
    .unwrap();
    (private, doc.read().await.unwrap())
}

async fn assert_cut(doc: &Document, private: &Content, current: &Content) {
    let fresh = doc.read().await.unwrap();
    assert_eq!(fresh.runs, current.runs);
    assert_eq!(fresh.fields, current.fields);
    assert_eq!(fresh.items, current.items);
    assert_eq!(fresh.frontier.len(), 1);
    assert!(
        fresh
            .frontier
            .keys()
            .all(|k| !current.frontier.contains_key(k))
    );
    assert!(doc.tags().await.unwrap().is_empty());
    assert!(matches!(
        doc.at_tag("private label").await,
        Err(Error::NotFound)
    ));
    assert!(
        doc.node()
            .meta()
            .get("fsync.document.tag.private label")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        doc.edit_at(&private.frontier, &[replace("", "stale")])
            .await
            .is_err()
    );
    assert_eq!(doc.read().await.unwrap(), fresh);
}

#[test]
fn history_break_restarts_only_visible_content_and_preserves_private_local_tags() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(
                &env.person("doc-owner@example.org"),
                "Owner",
                DeviceOpts::default(),
            )
            .await;
        let guest = env
            .account(
                &env.person("doc-new@example.org"),
                "New member",
                DeviceOpts::default(),
            )
            .await;
        env.advance(Duration::from_secs(31 * 86400));
        let space = owner.sync.space("doc-grants").await.unwrap();
        let document = space.doc("/plan").await.unwrap();
        let (private, current) = draft(&document).await;
        let trashed = space.doc("/retired").await.unwrap();
        trashed
            .edit(&[replace("", "removed before sharing")])
            .await
            .unwrap();
        owner.flush().await;
        trashed.node().delete().await.unwrap();
        owner.flush().await;
        space.checkpoint_now().await.unwrap();
        let previous = env
            .second_device(
                &owner,
                "Old member",
                DeviceOpts::default(),
                KeyChoice::Primary,
            )
            .await;
        let old = wait_doc(&previous, space.id(), "/plan", "shared 🌊").await;
        assert_eq!(old.at_tag("private label").await.unwrap(), private);
        let id = grant(&space, "/", &guest, false).await;
        assert_eq!(id, space.id());
        let shared = wait_doc(&guest, id, "/plan", "shared 🌊").await;
        assert_cut(&shared, &private, &current).await;
        let fresh = shared.read().await.unwrap();
        previous.flush().await;
        owner.flush().await;
        assert_eq!(document.read().await.unwrap(), fresh);
        assert_eq!(old.read().await.unwrap(), fresh);
        assert_eq!(old.tags().await.unwrap(), ["private label"]);
        assert_eq!(old.at_tag("private label").await.unwrap(), private);
        assert_eq!(document.at_tag("private label").await.unwrap(), private);
        let remote = guest.sync.space_by_id(id).await.unwrap();
        assert!(remote.node("/retired").await.unwrap().is_none());
        trashed.node().undelete().await.unwrap();
        owner.flush().await;
        let empty = wait_doc(&guest, id, "/retired", "").await;
        assert!(empty.tags().await.unwrap().is_empty());
        let saved = trashed.tags().await.unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(
            trashed.at_tag(&saved[0]).await.unwrap().text(),
            "removed before sharing"
        );
        shared
            .edit(&[replace("shared 🌊", "corrected")])
            .await
            .unwrap();
        guest.flush().await;
        wait_doc(&owner, id, "/plan", "corrected").await;
        drop((document, space, trashed));
        let owner = owner.restart(&env).await;
        let reopened = wait_doc(&owner, id, "/plan", "corrected").await;
        owner.net.set_offline(true);
        assert_eq!(reopened.at_tag("private label").await.unwrap(), private);
        owner.net.set_offline(false);
        reopened.restore("private label").await.unwrap();
        owner.flush().await;
        let restored = wait_doc(&guest, id, "/plan", "redacted draft").await;
        assert!(restored.tags().await.unwrap().is_empty());
    });
}

#[test]
fn promoted_document_root_can_receive_a_later_no_history_grant() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(
                &env.person("root-owner@example.org"),
                "Owner",
                DeviceOpts::default(),
            )
            .await;
        let first = env
            .account(
                &env.person("root-old@example.org"),
                "Old member",
                DeviceOpts::default(),
            )
            .await;
        let guest = env
            .account(
                &env.person("root-new@example.org"),
                "New member",
                DeviceOpts::default(),
            )
            .await;
        env.advance(Duration::from_secs(31 * 86400));
        let home = owner.sync.space("root-grants").await.unwrap();
        let source = home.doc("/note").await.unwrap();
        source.edit(&[replace("", "first")]).await.unwrap();
        source.tag("home label").await.unwrap();
        owner.flush().await;
        let id = grant(&home, "/note", &first, true).await;
        assert_ne!(id, home.id());
        let old = wait_doc(&first, id, "/", "first").await;
        assert!(old.tags().await.unwrap().is_empty());
        let space = owner.sync.space_by_id(id).await.unwrap();
        let root = space.doc("/").await.unwrap();
        assert_eq!(root.tags().await.unwrap(), ["home label"]);
        assert_eq!(root.at_tag("home label").await.unwrap().text(), "first");
        root.edit(&[replace("first", "")]).await.unwrap();
        let (private, current) = draft(&root).await;
        owner.flush().await;
        first.flush().await;
        assert_eq!(old.at_tag("private label").await.unwrap(), private);
        assert_eq!(grant(&space, "/", &guest, false).await, id);
        let shared = wait_doc(&guest, id, "/", "shared 🌊").await;
        assert_cut(&shared, &private, &current).await;
        first.flush().await;
        owner.flush().await;
        assert_eq!(root.at_tag("home label").await.unwrap().text(), "first");
        assert!(matches!(
            old.at_tag("home label").await,
            Err(Error::NotFound)
        ));
        assert!(matches!(
            shared.at_tag("home label").await,
            Err(Error::NotFound)
        ));
        assert_eq!(old.at_tag("private label").await.unwrap(), private);
        assert_eq!(old.read().await.unwrap(), shared.read().await.unwrap());
    });
}

#[test]
fn repeated_grants_keep_duplicate_archive_names_scoped_to_the_correct_member() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(
                &env.person("archive-owner@example.org"),
                "Owner",
                DeviceOpts::default(),
            )
            .await;
        let first = env
            .account(
                &env.person("archive-first@example.org"),
                "First",
                DeviceOpts::default(),
            )
            .await;
        let last = env
            .account(
                &env.person("archive-last@example.org"),
                "Last",
                DeviceOpts::default(),
            )
            .await;
        env.advance(Duration::from_secs(31 * 86400));
        let space = owner.sync.space("archives").await.unwrap();
        let doc = space.doc("/plan").await.unwrap();
        doc.edit(&[replace("", "owner only")]).await.unwrap();
        doc.tag("Draft").await.unwrap();
        doc.edit(&[replace("owner only", "two members")])
            .await
            .unwrap();
        owner.flush().await;

        let id = grant(&space, "/", &first, false).await;
        let shared = wait_doc(&first, id, "/plan", "two members").await;
        assert!(shared.tags().await.unwrap().is_empty());
        shared.tag("Draft").await.unwrap();
        shared
            .edit(&[replace("two members", "three members")])
            .await
            .unwrap();
        first.flush().await;
        wait_doc(&owner, id, "/plan", "three members").await;
        assert_eq!(
            doc.tags().await.unwrap(),
            ["Draft", "Draft (before share 1)"]
        );
        assert_eq!(grant(&space, "/", &last, false).await, id);
        let latest = wait_doc(&last, id, "/plan", "three members").await;
        assert!(latest.tags().await.unwrap().is_empty());
        owner.flush().await;
        first.flush().await;
        assert_eq!(
            doc.tags().await.unwrap(),
            ["Draft", "Draft (before share 1)"]
        );
        assert_eq!(doc.at_tag("Draft").await.unwrap().text(), "two members");
        assert_eq!(
            doc.at_tag("Draft (before share 1)").await.unwrap().text(),
            "owner only"
        );
        assert_eq!(shared.tags().await.unwrap(), ["Draft"]);
        assert_eq!(shared.at_tag("Draft").await.unwrap().text(), "two members");
        assert!(matches!(
            shared.at_tag("Draft (before share 1)").await,
            Err(Error::NotFound)
        ));
        assert_eq!(latest.read().await.unwrap(), shared.read().await.unwrap());
    });
}

#[test]
fn promotion_archives_named_versions_for_parent_readers_only() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let quiet = DeviceOpts::default();
        let owner = env
            .account(
                &env.person("local-owner@example.org"),
                "Owner",
                quiet.clone(),
            )
            .await;
        let guest = env
            .account(
                &env.person("local-guest@example.org"),
                "Guest",
                quiet.clone(),
            )
            .await;
        env.advance(Duration::from_secs(31 * 86400));
        let home = owner.sync.space("parent").await.unwrap();
        let source = home.doc("/trip/plan").await.unwrap();
        let (old, current) = draft(&source).await;
        owner.flush().await;
        let sibling = env
            .second_device(&owner, "Laptop", quiet, KeyChoice::Primary)
            .await;
        sibling.flush().await;
        let before = sibling
            .sync
            .space_by_id(home.id())
            .await
            .unwrap()
            .doc("/trip/plan")
            .await
            .unwrap();
        assert_eq!(before.at_tag("private label").await.unwrap(), old);
        let id = grant(&home, "/trip", &guest, true).await;
        owner.flush().await;
        sibling.flush().await;
        guest.flush().await;
        let copy = wait_doc(&guest, id, "/plan", "shared 🌊").await;
        assert_cut(&copy, &old, &current).await;
        drop((source, home));
        let owner = owner.restart(&env).await;
        for device in [&owner, &sibling] {
            let saved = device
                .sync
                .space_by_id(id)
                .await
                .unwrap()
                .doc("/plan")
                .await
                .unwrap();
            device.net.set_offline(true);
            assert_eq!(saved.tags().await.unwrap(), ["private label"]);
            assert_eq!(saved.at_tag("private label").await.unwrap(), old);
            device.net.set_offline(false);
        }
        let saved = owner
            .sync
            .space_by_id(id)
            .await
            .unwrap()
            .doc("/plan")
            .await
            .unwrap();
        saved.restore("private label").await.unwrap();
        owner.flush().await;
        guest.flush().await;
        assert_eq!(copy.read().await.unwrap().text(), old.text());
        assert!(copy.tags().await.unwrap().is_empty());
    });
}
