//! Spec 4.2 and 7.9, using separate stores, real signatures, session proofs and routing.

use std::time::Duration;

use fsync_client::machine::{MachineGrant, MachineRegistration, NamespaceAccess};
use fsync_client::{
    AccountId, Error, Follow, Host, KeyChoice, LinkRights, MemoryStore, ProtoErrorCode, PutSource,
    Role, Space, Sync,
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
    service_on(env, owner, TamperHandle::default()).await
}

async fn service_on(env: &TestEnv, owner: &TestDevice, net: TamperHandle) -> (Sync, AccountId) {
    let sync = Sync::open(env.config("Service", &quiet()), host(env, net))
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
        assert_eq!(inherited.with_history, None);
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

/// Renewing a grant can extend its duration without widening the history
/// boundary. The namespace rule and the actual grants are both observable.
#[test]
fn renewed_rule_reports_which_roots_got_history() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let old = owner.sync.space("Old").await.unwrap();
        put(&old, "/log", b"First").await;
        owner.flush().await;
        let (_service, account) = service(&env, &owner).await;
        let registry = owner.sync.machines();
        let now = env.clock(0).now_ms();
        let first = MachineGrant::reader(now + 60_000);
        registry.delegate_namespace(account, first).await.unwrap();
        owner.flush().await;
        assert_eq!(old.machine_members().unwrap()[0].with_history, Some(false));
        let more = MachineGrant {
            with_history: true,
            ..MachineGrant::reader(now + 600_000)
        };
        let done = registry.delegate_namespace(account, more).await.unwrap();
        assert_eq!(done.renewed, [(old.id(), account)]);
        let renewed = old.machine_members().unwrap()[0];
        assert_eq!(renewed.expires_at_ms, more.expires_at_ms / 1000 * 1000);
        assert_eq!(renewed.with_history, Some(false));
        let new = owner.sync.space("New").await.unwrap();
        owner.flush().await;
        registry.maintain().await.unwrap();
        assert_eq!(new.machine_members().unwrap()[0].with_history, Some(true));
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

/// R holds C, and C holds D. Returns the three as the owner sees them.
async fn nested(owner: &TestDevice) -> [Space; 3] {
    let r = owner.sync.space("Drive").await.unwrap();
    put(&r, "/c/d/deep", b"deep").await;
    put(&r, "/c/file", b"file").await;
    owner.flush().await;
    let promote = async |s: &Space, path: &str| {
        let node = s.node(path).await.unwrap().unwrap();
        let id = node.share_link(LinkRights::Read).await.unwrap().space_id;
        owner.flush().await;
        owner.sync.space_by_id(id).await.unwrap()
    };
    let c = promote(&r, "/c").await;
    let d = promote(&c, "/d").await;
    [r, c, d]
}

/// Role, inheritance and expiry in seconds.
fn access(s: &Space) -> Option<(Role, bool, u64)> {
    let m = s.machine_members().unwrap().into_iter().next()?;
    Some((m.role, m.inherited, m.expires_at_ms / 1000))
}

/// A replica which used to have the folder still has its former history.
/// It must skip the unreadable gap through a verified current-only checkpoint.
#[test]
fn returning_service_catches_up_below_a_no_history_grant() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let [root, child, nested] = nested(&owner).await;
        let (service, account) = service(&env, &owner).await;
        root.delegate_machine(
            account,
            MachineGrant {
                with_history: true,
                ..MachineGrant::reader(env.clock(0).now_ms() + 60_000)
            },
        )
        .await
        .unwrap();
        owner.flush().await;
        service.flush().await.unwrap();
        let seen = service.space_by_id(child.id()).await.unwrap();
        let deep = service.space_by_id(nested.id()).await.unwrap();
        assert_eq!(read(&seen, "/file").await.unwrap(), b"file");
        assert_eq!(read(&deep, "/deep").await.unwrap(), b"deep");

        env.advance(Duration::from_secs(70));
        owner.sync.machines().maintain().await.unwrap();
        owner.flush().await;
        assert!(access(&child).is_none());
        let file = child.node("/file").await.unwrap().unwrap();
        let private = file
            .write(
                PutSource::Bytes(b"between grants".to_vec()),
                Default::default(),
            )
            .await
            .unwrap();
        put(&nested, "/added", b"now visible").await;
        owner.flush().await;
        file.write(PutSource::Bytes(b"current".to_vec()), Default::default())
            .await
            .unwrap();
        owner.flush().await;
        root.delegate_machine(
            account,
            MachineGrant::reader(env.clock(0).now_ms() + 600_000),
        )
        .await
        .unwrap();
        owner.flush().await;
        service.flush().await.unwrap();
        let updated = seen.node("/file").await.unwrap().unwrap();
        assert_eq!(updated.read_all().await.unwrap(), b"current");
        assert!(matches!(
            updated.at(private).await,
            Err(Error::KeyUnavailable | Error::NotFound)
        ));
        assert_eq!(read(&deep, "/added").await.unwrap(), b"now visible");
        put(&child, "/after", b"still syncing").await;
        owner.flush().await;
        service.flush().await.unwrap();
        assert_eq!(read(&seen, "/after").await.unwrap(), b"still syncing");
    })
}

/// The end of a folder's own grant leaves the access that a wider grant gives. Ending or
/// renewing the wider grant still reaches the folder.
#[test]
fn an_expired_folder_grant_falls_back_to_the_wider_one() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let [r, c, d] = nested(&owner).await;
        let (service, account) = service(&env, &owner).await;
        let after = |secs: u64| env.clock(0).now_ms() + secs * 1000;
        let registry = owner.sync.machines();
        let short = MachineGrant {
            with_history: true,
            ..MachineGrant::reader(after(60))
        };
        c.delegate_machine(account, short).await.unwrap();
        assert_eq!(c.machine_access_above(account).unwrap(), None);
        let wide = MachineGrant {
            with_history: true,
            byte_limit: Some(1 << 20),
            checkpointer: true,
            ..MachineGrant::writer(after(600))
        };
        registry.delegate_namespace(account, wide).await.unwrap();
        let until = wide.expires_at_ms / 1000;
        for (space, inherited) in [(&c, false), (&d, true)] {
            let short = short.expires_at_ms / 1000;
            assert_eq!(access(space), Some((Role::Reader, inherited, short)));
        }
        let above = c.machine_access_above(account).unwrap().unwrap();
        assert_eq!(above.role, Role::Writer);
        assert_eq!(above.expires_at_ms / 1000, until);
        assert_eq!(d.machine_access_above(account).unwrap(), None);

        env.advance(Duration::from_secs(70));
        // The expired record stays until the one request that replaces it commits.
        owner
            .net
            .on_request(Matcher::call(calls::KEYRING_APPEND), |_| {
                Some(fsync_e2e::Pre::Fail(fsync_client::TransportError::Broken(
                    "connection lost".into(),
                )))
            });
        assert!(registry.maintain().await.is_err());
        owner.net.clear_rules();
        assert!(!access(&c).unwrap().1);
        assert!(c.machine_access_above(account).unwrap().is_some());
        let epochs = [&c, &d].map(|s| s.id());
        let mut before = Vec::new();
        for id in epochs {
            let s = owner.sync.space_by_id(id).await.unwrap();
            before.push(s.info().await.unwrap().keyring_n);
        }
        let done = registry.maintain().await.unwrap();
        assert_eq!(done.inherited, [(c.id(), account)]);
        assert!(done.removed.is_empty() && done.granted.is_empty());
        for (space, before) in [&c, &d].into_iter().zip(before) {
            let m = space.machine_members().unwrap()[0];
            assert_eq!(access(space), Some((Role::Writer, true, until)));
            assert!(m.checkpointer && m.byte_limit == wide.byte_limit);
            let n = space.info().await.unwrap().keyring_n;
            assert_eq!(n, before + 3, "removal, rotation and inherited access");
        }
        assert_eq!(registry.maintain().await.unwrap(), Default::default());

        put(&d, "/new", b"new").await;
        owner.flush().await;
        service.flush().await.unwrap();
        for (id, path, bytes) in [
            (c.id(), "/file", &b"file"[..]),
            (d.id(), "/deep", b"deep"),
            (d.id(), "/new", b"new"),
        ] {
            let copy = service.space_by_id(id).await.unwrap();
            assert_eq!(read(&copy, path).await.unwrap(), bytes);
        }
        let copy = service.space_by_id(d.id()).await.unwrap();
        put(&copy, "/report", b"done").await;
        copy.flush().await.unwrap();
        owner.flush().await;
        assert_eq!(read(&d, "/report").await.unwrap(), b"done");

        let renewed = MachineGrant {
            expires_at_ms: after(1200),
            ..wide
        };
        let done = registry.delegate_namespace(account, renewed).await.unwrap();
        assert_eq!(done.renewed, [(r.id(), account)]);
        for space in [&r, &c, &d] {
            assert_eq!(access(space).unwrap().2, renewed.expires_at_ms / 1000);
        }
        r.remove_member(account).await.unwrap();
        registry.maintain().await.unwrap();
        for space in [&r, &c, &d] {
            assert_eq!(access(space), None);
        }
        assert!(copy.checkpoints().await.is_err());
    })
}

/// Expiry never brings back access that the owner removed, nor access that ended above.
#[test]
fn an_expired_folder_grant_does_not_restore_removed_access() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let [r, c, d] = nested(&owner).await;
        let (_service, account) = service(&env, &owner).await;
        let registry = owner.sync.machines();
        let grant = async |s: &Space, secs: u64| {
            let expires = env.clock(0).now_ms() + secs * 1000;
            let grant = MachineGrant {
                with_history: true,
                ..MachineGrant::reader(expires)
            };
            s.delegate_machine(account, grant).await.unwrap();
        };
        // Two grants end together. The lower one follows the one above it.
        grant(&d, 60).await;
        grant(&c, 60).await;
        grant(&r, 600).await;
        env.advance(Duration::from_secs(70));
        let done = registry.maintain().await.unwrap();
        assert_eq!(done.inherited, [(c.id(), account), (d.id(), account)]);
        let until = access(&r).unwrap().2;
        assert_eq!(access(&d), Some((Role::Reader, true, until)));
        r.remove_member(account).await.unwrap();

        // C was removed on purpose, which closes D once its own grant ends.
        grant(&d, 60).await;
        grant(&c, 300).await;
        grant(&r, 600).await;
        c.remove_member(account).await.unwrap();
        assert_eq!(d.machine_access_above(account).unwrap(), None);
        env.advance(Duration::from_secs(70));
        let done = registry.maintain().await.unwrap();
        assert_eq!(done.removed, [(d.id(), account)]);
        assert!(done.inherited.is_empty());
        assert_eq!((access(&c), access(&d)), (None, None));
        r.remove_member(account).await.unwrap();

        // The wider grant was removed, or ended as well.
        grant(&c, 60).await;
        grant(&r, 600).await;
        r.remove_member(account).await.unwrap();
        env.advance(Duration::from_secs(70));
        assert_eq!(
            registry.maintain().await.unwrap().removed,
            [(c.id(), account)]
        );
        grant(&c, 60).await;
        grant(&r, 65).await;
        env.advance(Duration::from_secs(70));
        let mut done = registry.maintain().await.unwrap();
        done.removed.sort();
        let mut both = [(c.id(), account), (r.id(), account)];
        both.sort();
        assert_eq!(done.removed, both);
        assert!(done.inherited.is_empty());

        // Revocation ends every grant.
        grant(&c, 60).await;
        grant(&r, 600).await;
        env.advance(Duration::from_secs(70));
        let done = registry.revoke(account).await.unwrap();
        assert!(done.inherited.is_empty() && done.removed.len() == 2);
        assert_eq!((access(&c), access(&d)), (None, None));
    })
}

/// Only the account that registered a service can sign its records. Another admin leaves
/// an expired one in place while a wider grant still covers the folder.
#[test]
fn another_admin_does_not_end_access_that_a_wider_grant_gives() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(
                &env.person("owner@drive.invalid"),
                "Owner",
                DeviceOpts::default(),
            )
            .await;
        let bob = env
            .account(&env.person("bob@example.org"), "Bob", DeviceOpts::default())
            .await;
        env.advance(31 * Duration::from_secs(86_400));
        let [r, c, _d] = nested(&owner).await;
        put(&r, "/top", b"top").await;
        owner.flush().await;
        crate::sharing::invite_and_join(&owner, &c, "/", &bob, Role::Admin, "/file").await;
        crate::sharing::invite_and_join(&owner, &r, "/", &bob, Role::Reader, "/top").await;
        let (_service, account) = service(&env, &owner).await;
        for (space, secs) in [(&c, 60), (&r, 600)] {
            let grant = MachineGrant {
                with_history: true,
                ..MachineGrant::reader(env.clock(0).now_ms() + secs * 1000)
            };
            space.delegate_machine(account, grant).await.unwrap();
        }
        bob.flush().await;
        owner.net.set_offline(true);
        env.advance(Duration::from_secs(70));
        let done = bob.sync.machines().maintain().await.unwrap();
        assert_eq!(done, Default::default());
        let copy = bob.sync.space_by_id(c.id()).await.unwrap();
        assert!(!access(&copy).unwrap().1);
        owner.net.set_offline(false);
        owner.sync.machines().maintain().await.unwrap();
        assert_eq!(access(&c), access(&r).map(|(role, _, t)| (role, true, t)));
    })
}

/// A retained promotion checkpoint starts a complete replay even when a newer
/// checkpoint also exists before this service ever opens the space.
#[test]
fn new_reader_gets_the_full_history_of_a_promoted_folder() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let [_, c, _] = nested(&owner).await;
        let file = c.node("/file").await.unwrap().unwrap();
        let first = file.versions().await.unwrap()[0].id;
        file.write(PutSource::Bytes(b"second".to_vec()), Default::default())
            .await
            .unwrap();
        owner.flush().await;
        c.checkpoint_now().await.unwrap();
        let (service, account) = service(&env, &owner).await;
        c.delegate_machine(
            account,
            MachineGrant {
                with_history: true,
                ..MachineGrant::reader(env.clock(0).now_ms() + 600_000)
            },
        )
        .await
        .unwrap();
        owner.flush().await;
        service.flush().await.unwrap();
        let copy = service.space_by_id(c.id()).await.unwrap();
        let file = copy.node("/file").await.unwrap().unwrap();
        assert_eq!(file.versions().await.unwrap().len(), 2);
        assert_eq!(file.read_all().await.unwrap(), b"second");
        assert_eq!(
            file.at(first).await.unwrap().read_all().await.unwrap(),
            b"file"
        );
    })
}

/// Versions a service finds in C after its current-only grant there gave way to a grant of
/// R. The replica has the service's keys but reads for the first time.
async fn versions_after_fallback(with_history: bool) -> usize {
    let env = TestEnv::default_env().await;
    let owner = person(&env).await;
    let [r, c, _d] = nested(&owner).await;
    let file = c.node("/file").await.unwrap().unwrap();
    let first = file.versions().await.unwrap()[0].id;
    file.write(PutSource::Bytes(b"second".to_vec()), Default::default())
        .await
        .unwrap();
    owner.flush().await;
    let net = TamperHandle::default();
    let (service, account) = service_on(&env, &owner, net.clone()).await;
    let after = |secs: u64| env.clock(0).now_ms() + secs * 1000;
    c.delegate_machine(account, MachineGrant::reader(after(60)))
        .await
        .unwrap();
    owner.flush().await;
    let wide = MachineGrant {
        with_history,
        ..MachineGrant::reader(after(600))
    };
    r.delegate_machine(account, wide).await.unwrap();
    owner.flush().await;
    env.advance(Duration::from_secs(70));
    let done = owner.sync.machines().maintain().await.unwrap();
    assert_eq!(done.inherited, [(c.id(), account)]);
    owner.flush().await;
    assert!(c.pending().await.unwrap().is_empty());

    // Hold back the parent's keyring on the first pass. The old direct grant
    // can still open an intermediate checkpoint. Installing it would throw
    // away the earlier versions before we learn what the parent permits.
    let root = r.id().to_hex();
    let checks = capture(&net, Matcher::call(calls::CHECKPOINTS));
    net.on_request(Matcher::call(calls::KEYRING_GET), move |req| {
        req.url.contains(&root).then(|| {
            fsync_e2e::Pre::Respond(fsync_client::HttpResponse {
                status: 503,
                headers: vec![],
                body: vec![],
            })
        })
    });
    assert!(matches!(
        service.flush().await,
        Err(Error::Server {
            code: ProtoErrorCode::Unavailable,
            ..
        })
    ));
    assert!(
        !checks
            .borrow()
            .iter()
            .any(|req| req.url.contains(&c.id().to_hex()))
    );
    net.clear_rules();
    service.flush().await.unwrap();
    let copy = service.space_by_id(c.id()).await.unwrap();
    let file = copy.node("/file").await.unwrap().unwrap();
    assert_eq!(file.read_all().await.unwrap(), b"second");
    if with_history {
        assert_eq!(
            file.at(first).await.unwrap().read_all().await.unwrap(),
            b"file"
        );
    } else {
        // The checkpoint head has no log record naming its parent.
        assert!(matches!(file.at(first).await, Err(Error::NotFound)));
    }
    file.versions().await.unwrap().len()
}

/// The service only gets versions from before its own grant if the wider one has history.
#[test]
fn falling_back_does_not_open_older_history() {
    run_local(async {
        assert_eq!(versions_after_fallback(false).await, 1);
    })
}

#[test]
fn falling_back_keeps_the_history_of_the_wider_grant() {
    run_local(async {
        assert_eq!(versions_after_fallback(true).await, 2);
    })
}

/// What a renewal reached stays visible, also when it was interrupted.
#[test]
fn namespace_coverage_reports_partial_renewals() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = person(&env).await;
        let a = owner.sync.space("A").await.unwrap();
        let b = owner.sync.space("B").await.unwrap();
        owner.flush().await;
        let (_service, account) = service(&env, &owner).await;
        let after = |secs: u64| env.clock(0).now_ms() + secs * 1000;
        let reader = |secs| MachineGrant {
            with_history: true,
            ..MachineGrant::reader(after(secs))
        };
        let registry = owner.sync.machines();
        let of = async |s: &Space| {
            let all = registry.namespace_coverage(account).await.unwrap();
            all.into_iter()
                .find(|r| r.space_id == s.id())
                .map(|r| r.access)
        };
        assert_eq!(of(&a).await, None, "no policy yet");
        let writer = MachineGrant {
            with_history: true,
            ..MachineGrant::writer(after(120))
        };
        a.delegate_machine(account, writer).await.unwrap();
        registry
            .delegate_namespace(account, reader(60))
            .await
            .unwrap();
        assert_eq!(of(&a).await, Some(NamespaceAccess::Current));
        assert_eq!(of(&b).await, Some(NamespaceAccess::Current));

        // The writer grant keeps its expiry. The other extension does not get through.
        owner
            .net
            .on_request(Matcher::call(calls::KEYRING_APPEND), |_| {
                Some(fsync_e2e::Pre::Fail(fsync_client::TransportError::Broken(
                    "connection lost".into(),
                )))
            });
        assert!(
            registry
                .delegate_namespace(account, reader(600))
                .await
                .is_err()
        );
        owner.net.clear_rules();
        let kept = NamespaceAccess::Kept {
            expires_at_ms: writer.expires_at_ms / 1000 * 1000,
        };
        assert_eq!(of(&a).await, Some(kept));
        assert_eq!(of(&b).await, Some(NamespaceAccess::Pending));
        registry.maintain().await.unwrap();
        assert_eq!(of(&a).await, Some(kept));
        assert_eq!(of(&b).await, Some(NamespaceAccess::Current));

        // Once the broader grant ends, the policy takes over. A removal is final.
        env.advance(Duration::from_secs(130));
        assert_eq!(of(&a).await, Some(NamespaceAccess::Pending));
        registry.maintain().await.unwrap();
        assert_eq!(of(&a).await, Some(NamespaceAccess::Current));
        b.remove_member(account).await.unwrap();
        assert_eq!(of(&b).await, Some(NamespaceAccess::Ended));
        registry.stop_namespace(account).await.unwrap();
        assert_eq!(of(&a).await, None);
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
