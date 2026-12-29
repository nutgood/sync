//! Spec 4.2 and 7.9, using separate stores, real signatures, session proofs and routing.

use std::time::Duration;

use fsync_client::machine::{MachineGrant, MachineRegistration};
use fsync_client::{
    AccountId, Error, Follow, Host, KeyChoice, LinkRights, MemoryStore, ProtoErrorCode, PutSource,
    Role, Sync,
};
use fsync_client_native::FileStore;
use fsync_e2e::{
    Action, DeviceOpts, Matcher, TamperHandle, TamperTransport, TestDevice, TestEnv, calls,
    run_local,
};
use fsync_proto::api::AccountKind;

use crate::util::{capture, data, put, read};

fn quiet() -> DeviceOpts {
    DeviceOpts {
        run: false,
        ..DeviceOpts::default()
    }
}

async fn person(env: &TestEnv) -> TestDevice {
    env.account(&env.person("owner@drive.invalid"), "Owner", quiet())
        .await
}

fn host(env: &TestEnv, net: TamperHandle) -> Host {
    Host::new(TamperTransport::new(net), MemoryStore::new(), env.clock(0))
}

pub(crate) async fn service(env: &TestEnv, owner: &TestDevice) -> (Sync, AccountId) {
    let sync = Sync::open(
        env.config("Service", &quiet()),
        host(env, TamperHandle::default()),
    )
    .await
    .unwrap();
    let request = sync.prepare_machine(owner.account()).await.unwrap();
    let account = owner
        .sync
        .machines()
        .register(&request, "Service")
        .await
        .unwrap();
    (sync, account)
}

#[test]
fn separate_signed_registration_survives_restart_and_lost_reply() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let owner_id = owner.account();
        let dir = tempfile::tempdir().unwrap();
        let net = TamperHandle::default();
        let open = || {
            Sync::open(
                env.config("Indexer", &quiet()),
                Host::new(
                    TamperTransport::new(net.clone()),
                    FileStore::open(dir.path()).unwrap(),
                    env.clock(0),
                ),
            )
        };
        let machine = open().await.unwrap();
        let request = machine.prepare_machine(owner_id).await.unwrap();
        let account = request.account_id();
        assert_ne!(account, owner_id);
        assert_eq!(request.device_label(), "Indexer");
        assert!(machine.master_key_ceremony().is_none());
        assert!(owner.sync.prepare_machine(owner_id).await.is_err());
        assert!(machine.prepare_machine(AccountId([3; 32])).await.is_err());
        assert!(
            machine.me().await.is_err(),
            "no session before registration"
        );
        drop(machine);

        let agent = open().await.unwrap();
        assert_eq!(agent.prepare_machine(owner_id).await.unwrap(), request);
        let bytes = request.as_bytes();
        let public = MachineRegistration::from_bytes(bytes).unwrap();
        assert_eq!(public, request);
        let origin = "https://drive.example.org";
        let namespace = "org.example.files";
        let envelope = request.request_json(origin, namespace).unwrap();
        let parse = |json: &str, server: &str, ns: &str, who| {
            MachineRegistration::from_request_json(json, server, ns, who)
        };
        assert_eq!(
            parse(&envelope, origin, namespace, owner_id).unwrap(),
            request
        );
        assert!(parse(&envelope, origin, namespace, AccountId([77; 32])).is_err());
        assert!(parse(&envelope, "https://other.example.org", namespace, owner_id).is_err());
        assert!(parse(&envelope, origin, "org.example.other", owner_id).is_err());
        assert!(parse(&" ".repeat(65537), origin, namespace, owner_id).is_err());
        assert!(
            parse(
                &envelope.replace("fsync-service-v1", "v2"),
                origin,
                namespace,
                owner_id
            )
            .is_err()
        );
        assert!(
            parse(
                &envelope.replacen('{', "{\"other\":0,", 1),
                origin,
                namespace,
                owner_id
            )
            .is_err()
        );
        let mut damaged = bytes.to_vec();
        damaged[100] ^= 1;
        assert!(MachineRegistration::from_bytes(&damaged).is_err());
        assert!(MachineRegistration::from_bytes(&bytes[..4]).is_err());
        assert!(MachineRegistration::from_bytes(&[0; 65536]).is_err());
        let someone = env
            .account(&env.person("other@drive.invalid"), "Other", quiet())
            .await;
        assert!(
            someone
                .sync
                .machines()
                .register(&public, "Indexer")
                .await
                .is_err()
        );
        let limited = env
            .second_device(&owner, "App", quiet(), KeyChoice::Own)
            .await;
        assert!(
            limited
                .sync
                .machines()
                .register(&public, "Indexer")
                .await
                .is_err()
        );

        // The server accepts the entry. The owner's client loses the response.
        let registry = owner.sync.machines();
        let drop_reply = owner
            .net
            .on_http(Matcher::call(calls::ACCOUNT_CREATE), |_, _| Action::Drop);
        assert!(registry.register(&public, "Indexer").await.is_err());
        owner.net.remove(drop_reply);
        assert_eq!(
            registry.register(&public, "Indexer").await.unwrap(),
            account
        );
        assert_eq!(registry.list().await.unwrap().len(), 1);
        assert!(registry.register(&public, "Other label").await.is_err());
        assert_eq!(owner.sync.devices().list().await.unwrap().len(), 2);
        assert!(
            owner
                .sync
                .devices()
                .list()
                .await
                .unwrap()
                .iter()
                .all(|d| d.device_id != request.device_id())
        );

        let sessions = capture(&net, Matcher::call(calls::SESSION_CREATE));
        let me = agent.me().await.unwrap();
        assert_eq!(me.account_id, account);
        assert_eq!(me.owner, Some(owner_id));
        assert_eq!(me.kind, AccountKind::Machine);
        let sent: serde_json::Value = serde_json::from_slice(&sessions.borrow()[0].body).unwrap();
        assert!(sent.get("id_token").is_none_or(|v| v.is_null()));
        assert!(
            agent.spaces().await.unwrap().is_empty(),
            "registration grants no data"
        );
        assert!(agent.create_space("No personal space").await.is_err());
        assert!(limited.sync.machines().revoke(account).await.is_err());
        assert!(agent.me().await.is_ok());
        registry.revoke(account).await.unwrap();
        assert!(agent.me().await.is_err());
        assert!(registry.list().await.unwrap()[0].revoked);
        assert!(
            registry.register(&request, "Indexer").await.is_err(),
            "no accidental reactivation"
        );
        registry.revoke(account).await.unwrap();
    });
}

#[test]
fn service_writes_are_scoped_attributed_and_revocable() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let s = owner.sync.space("Drive").await.unwrap();
        let folder = s.mkdir("/Team").await.unwrap();
        put(&s, "/Team/agenda.txt", b"Meeting").await;
        put(&s, "/private.txt", b"excluded").await;
        owner.flush().await;
        let (agent, account) = service(&env, &owner).await;
        let now = env.clock(0).now_ms();
        for bad in [
            MachineGrant {
                role: Role::Admin,
                ..MachineGrant::writer(now + 60_000)
            },
            MachineGrant {
                checkpointer: true,
                ..MachineGrant::reader(now + 60_000)
            },
            MachineGrant {
                byte_limit: Some(5),
                ..MachineGrant::reader(now + 60_000)
            },
            MachineGrant::reader(now - 1),
        ] {
            let result = folder.delegate_machine(account, bad).await;
            assert!(
                matches!(&result, Err(Error::InvalidArgument(_))),
                "{bad:?} returned {result:?}"
            );
        }
        assert_eq!(
            owner.sync.spaces().await.unwrap().len(),
            1,
            "failed validation never promotes a folder"
        );

        let grant = MachineGrant {
            with_history: true,
            byte_limit: Some(1 << 20),
            checkpointer: true,
            ..MachineGrant::writer(now + 600_000)
        };
        let child = folder.delegate_machine(account, grant).await.unwrap();
        owner.flush().await;
        agent.flush().await.unwrap();
        assert_eq!(agent.followed_spaces().unwrap().len(), 1);
        assert!(matches!(
            agent.space_by_id(s.id()).await,
            Err(Error::NotFound)
        ));
        let target = agent.space_by_id(child).await.unwrap();
        assert_eq!(read(&target, "/agenda.txt").await.unwrap(), b"Meeting");
        assert_eq!(read(&target, "/private.txt").await, None);
        let direct = target.machine_members().unwrap()[0];
        assert_eq!(direct.account_id, account);
        assert_eq!(direct.role, Role::Writer);
        assert!(direct.checkpointer && !direct.inherited);
        assert_eq!(direct.byte_limit, grant.byte_limit);

        put(&target, "/summary.txt", b"Agent report").await;
        target.flush().await.unwrap();
        let cp = target.checkpoint_now().await.unwrap();
        assert!(cp.seq > 0);
        owner.flush().await;
        let owner_copy = owner.sync.space_by_id(child).await.unwrap();
        let saved = owner_copy.node("/summary.txt").await.unwrap().unwrap();
        assert_eq!(saved.read_all().await.unwrap(), b"Agent report");
        assert_eq!(saved.versions().await.unwrap()[0].author, account);
        let registry = owner.sync.machines();
        assert_eq!(
            registry.attribution(account).await.unwrap().as_deref(),
            Some("Service")
        );
        assert_eq!(registry.attribution(owner.account()).await.unwrap(), None);
        assert!(owner_copy.set_role(account, Role::Admin).await.is_err());
        assert!(target.remove_member(owner.account()).await.is_err());

        let before = owner_copy.info().await.unwrap().keyring_n;
        let done = owner.sync.machines().revoke(account).await.unwrap();
        assert_eq!(done.removed, vec![(child, account)]);
        assert!(owner_copy.machine_members().unwrap().is_empty());
        assert!(
            owner_copy.info().await.unwrap().keyring_n >= before + 2,
            "member removal and rotation"
        );
        assert!(target.checkpoints().await.is_err());
        assert!(agent.me().await.is_err());
        assert!(owner_copy.delegate_machine(account, grant).await.is_err());
        assert_eq!(
            registry.attribution(account).await.unwrap().as_deref(),
            Some("Service"),
            "revocation preserves historical attribution"
        );
    });
}

#[test]
fn expiring_reader_fails_closed_and_admin_rotates_keys() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let s = owner.sync.space("Drive").await.unwrap();
        let file = put(&s, "/note", b"old").await;
        owner.flush().await;
        file.write(PutSource::Bytes(b"latest".to_vec()), Default::default())
            .await
            .unwrap();
        owner.flush().await;
        let (agent, account) = service(&env, &owner).await;
        let grant = MachineGrant::reader(env.clock(0).now_ms() + 60_000);
        s.delegate_machine(account, grant).await.unwrap();
        owner.flush().await;
        agent.flush().await.unwrap();
        let reader = agent.space_by_id(s.id()).await.unwrap();
        let copy = reader.node("/note").await.unwrap().unwrap();
        assert_eq!(copy.read_all().await.unwrap(), b"latest");
        assert_eq!(
            copy.versions().await.unwrap().len(),
            1,
            "no retained history"
        );
        assert!(reader.checkpoints().await.is_ok());
        assert!(reader.checkpoint_now().await.is_err());
        assert!(
            reader
                .put(
                    "/unauthorized",
                    PutSource::Bytes(vec![1]),
                    Default::default()
                )
                .await
                .is_err()
        );
        env.advance(Duration::from_secs(65));
        let err = reader.checkpoints().await.unwrap_err();
        assert_eq!(err.code(), Some(&ProtoErrorCode::NotMember));
        assert!(agent.spaces().await.unwrap().is_empty());
        assert!(agent.me().await.is_ok(), "only this grant expired");
        let before = s.info().await.unwrap().keyring_n;
        owner.flush().await;
        assert!(s.machine_members().unwrap().is_empty());
        assert!(s.info().await.unwrap().keyring_n >= before + 2);
    });
}

#[test]
fn standing_grants_follow_only_owned_namespace_roots_and_respect_removal() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let opts = DeviceOpts {
            follow: Follow::All,
            ..quiet()
        };
        let owner = env
            .account(&env.person("owner@drive.invalid"), "Owner", opts)
            .await;
        let other = env
            .second_device(
                &owner,
                "Other app",
                DeviceOpts {
                    namespace: "org.fsync.other".into(),
                    ..quiet()
                },
                KeyChoice::Primary,
            )
            .await;
        other.sync.create_space("Private").await.unwrap();
        other.flush().await;
        // The primary can read this root in its own namespace, but cannot
        // grant a machine access to a key held by another app.
        let app = env
            .second_device(&owner, "App", quiet(), KeyChoice::Own)
            .await;
        let app_root = app.sync.create_space("App root").await.unwrap();
        app.flush().await;
        owner.flush().await;
        assert!(owner.sync.space_by_id(app_root.id()).await.is_ok());

        let (agent, account) = service(&env, &owner).await;
        let root = owner.sync.space("First").await.unwrap();
        owner.flush().await;
        let grant = MachineGrant {
            with_history: true,
            ..MachineGrant::reader(env.clock(0).now_ms() + 600_000)
        };
        let created = owner
            .sync
            .machines()
            .delegate_namespace(account, grant)
            .await
            .unwrap();
        assert_eq!(created.granted, vec![(root.id(), account)]);
        agent.flush().await.unwrap();
        assert_eq!(agent.spaces().await.unwrap().len(), 1);
        root.remove_member(account).await.unwrap();
        drop(root);
        let owner = owner.restart(&env).await;
        assert_eq!(
            owner.sync.machines().namespace_grants().await.unwrap(),
            vec![(account, grant)]
        );
        let second = owner.sync.create_space("Second").await.unwrap();
        owner.flush().await;
        agent.flush().await.unwrap();
        let listed = agent.spaces().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].space_id,
            second.id(),
            "no regrant after explicit removal"
        );
        owner.sync.machines().stop_namespace(account).await.unwrap();
        owner.sync.create_space("Third").await.unwrap();
        owner.flush().await;
        assert_eq!(agent.spaces().await.unwrap().len(), 1);
        let done = owner.sync.machines().revoke(account).await.unwrap();
        assert_eq!(done.removed, vec![(second.id(), account)]);
    });
}

#[test]
fn inherited_service_limits_and_expiry_apply_to_the_mounted_subtree() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let root = owner.sync.space("Drive").await.unwrap();
        let archive = root.mkdir("/Archive").await.unwrap();
        put(&root, "/Archive/notes", b"Archive").await;
        owner.flush().await;
        let child = archive.share_link(LinkRights::Read).await.unwrap().space_id;
        let (agent, account) = service(&env, &owner).await;
        let grant = MachineGrant {
            with_history: true,
            byte_limit: Some(1 << 20),
            checkpointer: true,
            ..MachineGrant::writer(env.clock(0).now_ms() + 600_000)
        };
        root.delegate_machine(account, grant).await.unwrap();
        owner.flush().await;
        agent.flush().await.unwrap();
        let target = agent.space_by_id(child).await.unwrap();
        let inherited = target.machine_members().unwrap()[0];
        assert!(inherited.inherited && inherited.checkpointer);
        assert_eq!(inherited.byte_limit, grant.byte_limit);
        assert_eq!(read(&target, "/notes").await.unwrap(), b"Archive");
        let admin = owner.sync.space_by_id(child).await.unwrap();
        assert!(admin.remove_member(account).await.is_err());

        put(&target, "/oversize", &data("service", 2 << 20)).await;
        assert!(target.flush().await.is_err());
        let pending = target.pending().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].blocked, Some(ProtoErrorCode::QuotaExceeded));
        target.cancel_pending(pending[0].intent).await.unwrap();
        put(&target, "/result", b"Done").await;
        target.flush().await.unwrap();
        owner.flush().await;
        assert_eq!(read(&admin, "/result").await.unwrap(), b"Done");
        assert!(
            admin
                .usage()
                .await
                .unwrap()
                .writers
                .iter()
                .any(|w| w.account_id == account && w.limit == grant.byte_limit && w.bytes > 0)
        );

        let before = admin.info().await.unwrap().keyring_n;
        env.advance(Duration::from_secs(620));
        assert!(target.checkpoints().await.is_err());
        owner.flush().await;
        assert!(root.machine_members().unwrap().is_empty());
        assert!(admin.machine_members().unwrap().is_empty());
        assert!(admin.info().await.unwrap().keyring_n >= before + 2);
    });
}

fn prepend(value: &str) -> fsync_client::document::Edit {
    fsync_client::document::Edit::Splice {
        at: 0,
        delete: 0,
        insert: value.into(),
    }
}

#[test]
fn an_empty_promoted_document_remains_writable_after_a_current_only_grant() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let s = owner.sync.space("Drive").await.unwrap();
        s.doc("/Folder/plan").await.unwrap();
        owner.flush().await;
        let (service, account) = service(&env, &owner).await;
        let grant = MachineGrant::writer(env.clock(0).now_ms() + 600_000);
        let space = s
            .node("/Folder")
            .await
            .unwrap()
            .unwrap()
            .delegate_machine(account, grant)
            .await
            .unwrap();
        owner.flush().await;
        service.flush().await.unwrap();
        let cs = owner.sync.space_by_id(space).await.unwrap();
        let doc = cs.doc("/plan").await.unwrap();
        doc.edit(&[prepend("hello")]).await.unwrap();
        owner.flush().await;
        assert!(cs.pending().await.unwrap().is_empty());
        service.flush().await.unwrap();
        let ms = service.space_by_id(space).await.unwrap();
        let other = ms.doc("/plan").await.unwrap();
        assert_eq!(other.read().await.unwrap().text(), "hello");
        other.edit(&[prepend("service: ")]).await.unwrap();
        service.flush().await.unwrap();
        assert!(ms.pending().await.unwrap().is_empty());
        owner.flush().await;
        assert_eq!(doc.read().await.unwrap().text(), "service: hello");
    })
}

#[test]
fn immediate_post_grant_edits_start_on_the_new_history_before_the_marker_lands() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let s = owner.sync.space("Drive").await.unwrap();
        let d = s.doc("/plan").await.unwrap();
        d.edit(&[prepend("base")]).await.unwrap();
        d.tag("private").await.unwrap();
        owner.flush().await;
        let before = d.read().await.unwrap();
        let (service, account) = service(&env, &owner).await;
        s.delegate_machine(
            account,
            MachineGrant::writer(env.clock(0).now_ms() + 600_000),
        )
        .await
        .unwrap();
        owner.net.set_offline(true);
        let edited = d
            .edit_at(&before.frontier, &[prepend("more ")])
            .await
            .unwrap();
        d.edit_at(&edited, &[prepend("again ")]).await.unwrap();
        let local = d.read().await.unwrap();
        assert_eq!(local.text(), "again more base");
        assert!(
            before
                .frontier
                .keys()
                .all(|peer| !local.frontier.contains_key(peer))
        );
        d.tag("after").await.unwrap();
        owner.net.set_offline(false);
        owner.flush().await;
        assert!(s.pending().await.unwrap().is_empty());
        assert_eq!(d.read().await.unwrap(), local);
        assert_eq!(d.at_tag("private").await.unwrap(), before);
        service.flush().await.unwrap();
        let child = service.space_by_id(s.id()).await.unwrap();
        let remote = child.doc("/plan").await.unwrap();
        assert_eq!(remote.read().await.unwrap(), local);
        assert_eq!(remote.tags().await.unwrap(), ["after"]);
        assert_eq!(remote.at_tag("after").await.unwrap(), local);
    })
}

#[test]
fn expired_namespace_policy_can_be_renewed_explicitly() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let s = owner.sync.space("Drive").await.unwrap();
        put(&s, "/hello", b"Hello").await;
        owner.flush().await;
        let (service, account) = service(&env, &owner).await;
        let g = || MachineGrant {
            with_history: true,
            ..MachineGrant::reader(env.clock(0).now_ms() + 60_000)
        };
        let registry = owner.sync.machines();
        assert_eq!(
            registry
                .delegate_namespace(account, g())
                .await
                .unwrap()
                .granted,
            [(s.id(), account)]
        );
        service.flush().await.unwrap();
        env.advance(Duration::from_secs(70));
        owner.flush().await;
        assert!(s.machine_members().unwrap().is_empty());
        let sid = s.id();
        drop((s, registry));
        let owner = owner.restart(&env).await;
        let registry = owner.sync.machines();
        let s = owner.sync.space_by_id(sid).await.unwrap();
        let renewed = g();
        assert_eq!(
            registry
                .delegate_namespace(account, renewed)
                .await
                .unwrap()
                .granted,
            [(s.id(), account)]
        );
        assert_eq!(
            s.machine_members().unwrap()[0].expires_at_ms,
            renewed.expires_at_ms / 1000 * 1000
        );
        service.flush().await.unwrap();
        assert_eq!(
            read(&service.space_by_id(s.id()).await.unwrap(), "/hello")
                .await
                .unwrap(),
            b"Hello"
        );
        // A prior expiry receipt cannot excuse a newer deliberate removal.
        s.remove_member(account).await.unwrap();
        env.advance(Duration::from_secs(70));
        owner.flush().await;
        assert!(
            registry
                .delegate_namespace(account, g())
                .await
                .unwrap()
                .granted
                .is_empty()
        );
        assert!(s.machine_members().unwrap().is_empty());
    })
}

/// An early renewal extends the current grant, once, and only as far as the owner asked.
#[test]
fn active_namespace_policy_can_be_renewed_early() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let s = owner.sync.space("Drive").await.unwrap();
        let folder = s.mkdir("/Folder").await.unwrap();
        put(&s, "/Folder/hello", b"Hello").await;
        owner.flush().await;
        let (service, account) = service(&env, &owner).await;
        let after = |secs: u64| env.clock(0).now_ms() + secs * 1000;
        let reader = |secs| MachineGrant {
            with_history: true,
            ..MachineGrant::reader(after(secs))
        };
        let registry = owner.sync.machines();
        registry
            .delegate_namespace(account, reader(60))
            .await
            .unwrap();
        // The copy in a mounted folder has to be extended too.
        let child = folder
            .share(crate::sharing::opts(
                "friend@drive.invalid",
                Role::Reader,
                true,
                fsync_client::Delivery::SelfDelivered,
            ))
            .await
            .unwrap()
            .space_id;
        let inner = owner.sync.space_by_id(child).await.unwrap();
        env.advance(Duration::from_secs(30));

        let renewed = reader(600);
        let done = registry.delegate_namespace(account, renewed).await.unwrap();
        assert_eq!(done.renewed, [(s.id(), account)]);
        assert!(done.granted.is_empty() && done.removed.is_empty());
        let until = renewed.expires_at_ms / 1000 * 1000;
        for space in [&s, &inner] {
            assert_eq!(space.machine_members().unwrap()[0].expires_at_ms, until);
        }
        let n = s.info().await.unwrap().keyring_n;
        assert_eq!(registry.maintain().await.unwrap(), Default::default());
        assert_eq!(s.info().await.unwrap().keyring_n, n, "one entry is enough");

        env.advance(Duration::from_secs(60));
        owner.flush().await;
        service.flush().await.unwrap();
        let copy = service.space_by_id(child).await.unwrap();
        assert_eq!(read(&copy, "/hello").await.unwrap(), b"Hello");
        assert!(copy.checkpoints().await.is_ok());

        // The renewed grant still ends, and its removal is still honored.
        env.advance(Duration::from_secs(600));
        assert!(copy.checkpoints().await.is_err());
        owner.flush().await;
        assert!(s.machine_members().unwrap().is_empty());
        assert!(inner.machine_members().unwrap().is_empty());
    })
}

/// A renewal never lengthens rights the new policy does not include, and never overrides
/// a grant the owner changed after it.
#[test]
fn early_renewal_grants_only_the_requested_rights() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let s = owner.sync.space("Drive").await.unwrap();
        put(&s, "/hello", b"Hello").await;
        owner.flush().await;
        let (_service, account) = service(&env, &owner).await;
        let now = || env.clock(0).now_ms();
        let with_history = |grant| MachineGrant {
            with_history: true,
            ..grant
        };
        let registry = owner.sync.machines();
        let writer = with_history(MachineGrant::writer(now() + 60_000));
        s.delegate_machine(account, writer).await.unwrap();

        // Writer now, reader for longer: write access ends when it was going to.
        let reader = with_history(MachineGrant::reader(now() + 600_000));
        let done = registry.delegate_namespace(account, reader).await.unwrap();
        assert_eq!(done, Default::default());
        let held = s.machine_members().unwrap()[0];
        assert_eq!(held.role, Role::Writer);
        assert_eq!(held.expires_at_ms, writer.expires_at_ms / 1000 * 1000);
        env.advance(Duration::from_secs(70));
        let done = registry.maintain().await.unwrap();
        assert_eq!(done.removed, [(s.id(), account)]);
        assert_eq!(done.granted, [(s.id(), account)]);
        let held = s.machine_members().unwrap()[0];
        assert_eq!(held.role, Role::Reader);
        assert_eq!(held.expires_at_ms, reader.expires_at_ms / 1000 * 1000);

        // A narrower grant is extended with its own rights.
        let wider = with_history(MachineGrant::writer(now() + 900_000));
        let done = registry.delegate_namespace(account, wider).await.unwrap();
        assert_eq!(done.renewed, [(s.id(), account)]);
        assert_eq!(s.machine_members().unwrap()[0].role, Role::Reader);

        // The owner then replaces it with a shorter grant. The policy leaves it alone,
        // both while it lasts and after it expires.
        s.remove_member(account).await.unwrap();
        let short = with_history(MachineGrant::reader(now() + 60_000));
        s.delegate_machine(account, short).await.unwrap();
        assert_eq!(registry.maintain().await.unwrap(), Default::default());
        let held = s.machine_members().unwrap()[0];
        assert_eq!(held.expires_at_ms, short.expires_at_ms / 1000 * 1000);
        env.advance(Duration::from_secs(70));
        let done = registry.maintain().await.unwrap();
        assert_eq!(done.removed, [(s.id(), account)]);
        assert!(done.granted.is_empty() && done.renewed.is_empty());
    })
}

/// A renewal survives an interruption between recording the policy and signing it.
#[test]
fn an_interrupted_early_renewal_resumes() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let s = owner.sync.space("Drive").await.unwrap();
        put(&s, "/hello", b"Hello").await;
        owner.flush().await;
        let (_service, account) = service(&env, &owner).await;
        let grant = |secs: u64| MachineGrant {
            with_history: true,
            ..MachineGrant::reader(env.clock(0).now_ms() + secs * 1000)
        };
        let registry = owner.sync.machines();
        registry
            .delegate_namespace(account, grant(60))
            .await
            .unwrap();
        env.advance(Duration::from_secs(20));
        owner
            .net
            .on_request(Matcher::call(calls::KEYRING_APPEND), |_| {
                Some(fsync_e2e::Pre::Fail(fsync_client::TransportError::Broken(
                    "connection lost".into(),
                )))
            });
        let renewed = grant(600);
        assert!(registry.delegate_namespace(account, renewed).await.is_err());
        owner.net.clear_rules();
        let sid = s.id();
        drop((s, registry));
        let owner = owner.restart(&env).await;
        owner.flush().await;
        let s = owner.sync.space_by_id(sid).await.unwrap();
        assert_eq!(
            s.machine_members().unwrap()[0].expires_at_ms,
            renewed.expires_at_ms / 1000 * 1000
        );
    })
}

/// The server stops an expired service by itself. Its record must not stop the owner from
/// sharing another folder before the next cleanup.
#[test]
fn an_expired_service_does_not_block_sharing_a_folder() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let s = owner.sync.space("Drive").await.unwrap();
        put(&s, "/two/x.txt", b"2").await;
        owner.flush().await;
        let (service, account) = service(&env, &owner).await;
        let grant = MachineGrant::reader(env.clock(0).now_ms() + 60_000);
        s.delegate_machine(account, grant).await.unwrap();
        owner.flush().await;
        env.advance(Duration::from_secs(70));
        let child = s
            .share(
                "/two",
                crate::sharing::opts(
                    "friend@drive.invalid",
                    Role::Reader,
                    true,
                    fsync_client::Delivery::SelfDelivered,
                ),
            )
            .await
            .unwrap()
            .space_id;
        assert!(service.spaces().await.unwrap().is_empty());
        assert!(service.space_by_id(child).await.is_err());
        owner.flush().await;
        let inner = owner.sync.space_by_id(child).await.unwrap();
        assert!(inner.machine_members().unwrap().is_empty());
    })
}

#[test]
fn one_unreachable_root_does_not_block_standing_grants_or_expirations_elsewhere() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let a = owner.sync.space("A").await.unwrap();
        let b = owner.sync.space("B").await.unwrap();
        let (lost, healthy) = if a.id() < b.id() { (a, b) } else { (b, a) };
        owner.flush().await;
        let (_service, account) = service(&env, &owner).await;
        let g = MachineGrant {
            with_history: true,
            ..MachineGrant::reader(env.clock(0).now_ms() + 60_000)
        };
        let fail = || {
            let id = lost.id().to_hex();
            owner
                .net
                .on_request(Matcher::call(calls::SPACE_GET), move |req| {
                    req.url.contains(&id).then(|| {
                        fsync_e2e::Pre::Fail(fsync_client::TransportError::Broken(
                            "one unavailable root".into(),
                        ))
                    })
                });
        };
        // One-shot transport rules. Fail the initial discovery and the
        // per-root recheck immediately before signing a member change.
        fail();
        fail();
        let registry = owner.sync.machines();
        assert!(registry.delegate_namespace(account, g).await.is_err());
        assert_eq!(healthy.machine_members().unwrap().len(), 1);
        assert!(lost.machine_members().unwrap().is_empty());
        owner.net.clear_rules();
        assert_eq!(
            registry.maintain().await.unwrap().granted,
            [(lost.id(), account)]
        );
        env.advance(Duration::from_secs(70));
        fail();
        fail();
        assert!(registry.maintain().await.is_err());
        assert!(healthy.machine_members().unwrap().is_empty());
        owner.net.clear_rules();
        registry.maintain().await.unwrap();
        assert!(lost.machine_members().unwrap().is_empty());
    })
}

#[test]
fn blocked_local_drafts_do_not_hold_a_current_only_checkpoint_hostage() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let s = owner.sync.space("Drive").await.unwrap();
        let doc = s.doc("/local").await.unwrap();
        let shared = s.doc("/visible").await.unwrap();
        shared.edit(&[prepend("visible")]).await.unwrap();
        owner.flush().await;
        doc.edit(&[prepend("one")]).await.unwrap();
        doc.edit(&[prepend("private draft ")]).await.unwrap();
        let old = s.pending().await.unwrap();
        s.cancel_pending(old[0].intent).await.unwrap();
        owner.sync.flush().await.unwrap();
        let pending = old[1].intent;
        assert_eq!(
            s.pending().await.unwrap()[0].blocked,
            Some(ProtoErrorCode::Other("document_conflict".into()))
        );
        let (service, account) = service(&env, &owner).await;
        s.delegate_machine(
            account,
            MachineGrant::reader(env.clock(0).now_ms() + 600_000),
        )
        .await
        .unwrap();
        owner.flush().await;
        service.flush().await.unwrap();
        let remote = service.space_by_id(s.id()).await.unwrap();
        assert_eq!(
            remote
                .doc("/visible")
                .await
                .unwrap()
                .read()
                .await
                .unwrap()
                .text(),
            "visible"
        );
        assert!(
            remote
                .doc("/local")
                .await
                .unwrap()
                .read()
                .await
                .unwrap()
                .text()
                .is_empty()
        );
        assert_eq!(
            owner
                .sync
                .pending_document(s.id(), pending)
                .await
                .unwrap()
                .text(),
            "private draft one"
        );
        assert_eq!(s.pending().await.unwrap().len(), 1);
        s.cancel_pending(pending).await.unwrap();
        assert!(s.pending().await.unwrap().is_empty());
    })
}

#[test]
fn a_named_empty_snapshot_can_be_the_first_action_after_a_grant() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let s = owner.sync.space("Drive").await.unwrap();
        let empty = s.doc("/Plan").await.unwrap();
        owner.flush().await;
        let (service, account) = service(&env, &owner).await;
        s.delegate_machine(
            account,
            MachineGrant::reader(env.clock(0).now_ms() + 600_000),
        )
        .await
        .unwrap();
        owner.net.set_offline(true);
        empty.tag("Start").await.unwrap();
        empty.edit(&[prepend("First edit")]).await.unwrap();
        owner.net.set_offline(false);
        owner.flush().await;
        assert!(s.pending().await.unwrap().is_empty());
        service.flush().await.unwrap();
        let child = service
            .space_by_id(s.id())
            .await
            .unwrap()
            .doc("/Plan")
            .await
            .unwrap();
        assert_eq!(child.tags().await.unwrap(), ["Start"]);
        assert_eq!(child.at_tag("Start").await.unwrap().text(), "");
        assert_eq!(child.read().await.unwrap().text(), "First edit");
    })
}

#[test]
fn another_author_can_commit_the_first_update_after_the_cut() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let s = owner.sync.space("Drive").await.unwrap();
        let d = s.doc("/Plan").await.unwrap();
        d.edit(&[prepend("base")]).await.unwrap();
        owner.flush().await;
        let editor = env
            .second_device(&owner, "Laptop", quiet(), KeyChoice::Primary)
            .await;
        editor.flush().await;
        let other = editor.sync.space_by_id(s.id()).await.unwrap();
        let local = other.doc("/Plan").await.unwrap();
        let displayed = local.read().await.unwrap();
        s.mkdir("/later").await.unwrap();
        owner.flush().await;
        let (service, account) = service(&env, &owner).await;
        s.delegate_machine(
            account,
            MachineGrant::reader(env.clock(0).now_ms() + 600_000),
        )
        .await
        .unwrap();
        // A new keyring can arrive before its log anchor. A failed pull
        // cannot make a partial old image a valid new editing base.
        editor.net.on_request(Matcher::call(calls::LOG_GET), |_| {
            Some(fsync_e2e::Pre::Fail(fsync_client::TransportError::Broken(
                "anchor unavailable".into(),
            )))
        });
        assert!(editor.sync.flush().await.is_err());
        assert!(local.edit(&[prepend("Premature ")]).await.is_err());
        assert!(local.tag("Premature").await.is_err());
        assert!(other.pending().await.unwrap().is_empty());
        editor.net.clear_rules();
        // Finish the pull without running the grantor's checkpoint duty.
        editor.flush().await;
        local
            .edit_at(&displayed.frontier, &[prepend("Laptop ")])
            .await
            .unwrap();
        other.flush().await.unwrap();
        assert!(other.pending().await.unwrap().is_empty());
        owner.flush().await;
        service.flush().await.unwrap();
        let guest = service
            .space_by_id(s.id())
            .await
            .unwrap()
            .doc("/Plan")
            .await
            .unwrap();
        assert_eq!(guest.read().await.unwrap().text(), "Laptop base");
        assert_eq!(d.read().await.unwrap(), guest.read().await.unwrap());
    })
}
