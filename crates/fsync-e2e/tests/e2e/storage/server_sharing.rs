//! A live import with ordinary clients and a real directory or bucket
//! prefix. No provisioning of individual recipients or public link.
use super::*;
use crate::util::read;
use ServerAccess::{Off, Reader, Writer};
use fsync_client::{PutOptions, Role, ServerAccess, Space, Sync};
use fsync_server::{
    pools::{Change, ControlError},
    run_write,
};
use std::fs;

async fn server_key(env: &TestEnv, id: SpaceId) -> [u8; 32] {
    run_read(env.server.server().state().meta.clone(), move |tx| {
        tables::member::T.get(
            tx,
            &tables::member::key(&id.0, &fsync_proto::keyring::SERVER_MEMBER.0),
        )
    })
    .await
    .unwrap()
    .unwrap()
    .key_id
    .unwrap()
}

async fn listed(sync: &Sync, id: SpaceId) -> bool {
    let count = sync
        .spaces()
        .await
        .unwrap()
        .iter()
        .filter(|s| s.space_id == id)
        .count();
    assert!(count <= 1);
    count == 1
}

async fn limit(
    env: &TestEnv,
    space: &Space,
    previous: ServerAccess,
    next: ServerAccess,
    access: ServerAccess,
) -> Result<String, ControlError> {
    change(
        env,
        space,
        Change::Sharing {
            previous,
            next,
            access,
        },
    )
    .await
}

async fn operator(env: &TestEnv, space: &Space) -> serde_json::Value {
    let st = env.server.server().state().clone();
    let owner = space.verified_info().unwrap().owner.0;
    let page = run_read(st.meta.clone(), move |tx| {
        st.pools
            .account(tx, st.cfg.spaces, owner, None, st.now_ms())
    })
    .await
    .unwrap();
    serde_json::to_value(page).unwrap()
}

async fn change(env: &TestEnv, space: &Space, cmd: Change) -> Result<String, ControlError> {
    let st = env.server.server().state().clone();
    let owner = space.verified_info().unwrap().owner.0;
    let id = space.id().0;
    run_write(st.meta.clone(), move |tx| {
        st.pools.change(tx, owner, id, None, &cmd, st.now_ms())
    })
    .await
}

#[test]
fn native_import_server_access() {
    run_local(scenario(TestOptions::default(), None, true));
}

#[test]
fn fixed_import_server_access() {
    run_local(scenario(TestOptions::default(), None, false));
}

#[test]
#[ignore = "use disposable metadata or a dedicated test mount"]
fn native_import_server_access_external() {
    run_local(scenario(external_options(), test_mount(), true));
}

// object_store's Path trims a trailing slash and rejects empty segments.
// Send these fixture requests directly so the bucket receives the exact key.
struct RawKeys<'a> {
    bucket: &'a object_store::aws::AmazonS3,
    region: &'a str,
    root: &'a str,
}

impl RawKeys<'_> {
    async fn request(&self, method: reqwest::Method, key: &str) -> reqwest::StatusCode {
        use object_store::{
            aws::AwsAuthorizer,
            client::{HttpRequest, HttpRequestBody},
            path::Path,
            signer::Signer,
        };
        let prefix = Path::parse(self.root).unwrap();
        let mut url = self
            .bucket
            .signed_url(
                reqwest::Method::GET,
                &prefix,
                std::time::Duration::from_secs(60),
            )
            .await
            .unwrap();
        url.set_query(None);
        url.path_segments_mut().unwrap().extend(key.split('/'));
        let credentials = self.bucket.credentials().get_credential().await.unwrap();
        let mut req = HttpRequest::new(HttpRequestBody::empty());
        *req.method_mut() = method.clone();
        *req.uri_mut() = url.as_str().parse().unwrap();
        AwsAuthorizer::new(&credentials, "s3", self.region)
            .try_authorize(&mut req, None)
            .unwrap();
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .request(method, url)
            .headers(req.headers().clone())
            .header(reqwest::header::CONTENT_LENGTH, "0")
            .send()
            .await
            .unwrap()
            .status()
    }
}

async fn scenario(mut opts: TestOptions, mount: Option<Mounted>, named: bool) {
    use reqwest::{Method, StatusCode};
    let temp = tempfile::tempdir().unwrap();
    // Named disk imports keep the private objects and journal on local
    // disk even when the source lives across an NFS or SMB mount boundary.
    let original_store = native_peer::Volume::for_options(&opts, disk_root(&temp, mount.as_ref()));
    let separate = named && matches!(original_store, native_peer::Volume::Disk(_));
    // The folder belongs to an outside program before a space exists.
    let fixture = SpaceId([17; 16]);
    let (external, root) = original_store.independent(fixture);
    let region = opts
        .config
        .as_ref()
        .and_then(|cfg| cfg.s3.as_ref())
        .map(|s3| s3.region.clone());
    let raw = match &external {
        native_peer::Volume::Bucket(bucket, _) => {
            let raw = RawKeys {
                bucket,
                region: region.as_deref().unwrap(),
                root: &root,
            };
            for folder in ["", "Reports/", "Empty/"] {
                assert_eq!(raw.request(Method::PUT, folder).await, StatusCode::OK);
            }
            Some(raw)
        }
        native_peer::Volume::Disk(_) => None,
    };
    external
        .write(fixture, "Reports/May.txt", Some(b"read me".to_vec()))
        .await;
    pool_config(
        &mut opts,
        &temp,
        "native",
        if separate { None } else { mount.as_ref() },
    );
    let cfg = opts.config.as_mut().unwrap();
    cfg.spaces.allow_plaintext = true;
    cfg.spaces.home = Confidentiality::Plaintext;
    cfg.spaces.plaintext_login = true;
    let config = cfg.storage_file.clone().unwrap();
    let original = fs::read_to_string(&config).unwrap();
    if named {
        let medium = if separate {
            let kind = mount.as_ref().map_or("local", |m| m.kind);
            fsync_server::pools::prepare_native_source(std::path::Path::new(&root), kind).unwrap();
            format!("mount='{kind}'\n")
        } else {
            String::new()
        };
        fs::write(
            &config,
            format!(
                "{original}\n[sources.media]\nname='Team files'\npool='library'\nroot={root:?}\n{medium}"
            ),
        )
        .unwrap();
    }
    let env = TestEnv::start(opts.clone()).await;
    let owner = env
        .account(
            &env.person("owner@example.org"),
            "Owner",
            DeviceOpts::http_only(),
        )
        .await;
    let guest = env
        .account(
            &env.person("guest@example.org"),
            "Guest",
            DeviceOpts::http_only(),
        )
        .await;
    let archive = owner
        .sync
        .create_space_with_confidentiality("Team files", Confidentiality::Plaintext)
        .await
        .unwrap();
    let id = archive.id();
    assert!(archive.set_server_access(Reader).await.is_err());
    let (env, owner, guest, archive) = if named {
        let a = || Change::Attach {
            source: "media".into(),
            limit: Off,
        };
        let cancel = || Change::Withdraw {
            source: "media".into(),
        };
        let other = guest
            .sync
            .create_space_with_confidentiality("Another", Confidentiality::Plaintext)
            .await
            .unwrap();
        let encrypted = guest
            .sync
            .create_space_with_confidentiality("Encrypted", Confidentiality::E2ee)
            .await
            .unwrap();
        assert!(change(&env, &encrypted, a()).await.is_err());
        assert!(
            change(
                &env,
                &archive,
                Change::Attach {
                    source: root.clone(),
                    limit: Writer
                }
            )
            .await
            .is_err()
        );
        let before = operator(&env, &archive).await;
        assert_eq!(before["sources"][0]["id"], "media");
        assert!(!before.to_string().contains(&root));
        change(&env, &archive, a()).await.unwrap();
        assert!(change(&env, &other, a()).await.is_err());
        assert_eq!(
            operator(&env, &other).await["sources"],
            serde_json::json!([])
        );
        let stale = archive.review_native().await.unwrap();
        change(&env, &archive, cancel()).await.unwrap();
        assert!(archive.adopt_native(stale).await.is_err());
        change(&env, &other, a()).await.unwrap();
        other.delete().await.unwrap();
        let used = guest
            .sync
            .create_space_with_confidentiality("In use", Confidentiality::Plaintext)
            .await
            .unwrap();
        put(&used, "/Already here.txt", b"private").await;
        guest.flush().await;
        assert!(change(&env, &used, a()).await.is_err());
        assert!(external.read(fixture, "Already here.txt").await.is_none());
        change(&env, &archive, a()).await.unwrap();
        assert_eq!(
            archive.storage_status().await.unwrap().import.as_deref(),
            Some("Team files")
        );
        (env, owner, guest, archive)
    } else {
        fs::write(&config, format!("{original}\n[imports.{id}]\nname='Team files'\nowner='{}'\npool='library'\nroot={root:?}\ninitial_server_access='reader'\n", owner.account())).unwrap();
        drop(archive);
        let guest = guest.stop().await;
        let owner = owner.stop().await;
        opts.initial_offset_ms = env.server.clock.offset_ms();
        let server = Rc::try_unwrap(env.server).unwrap_or_else(|_| panic!("server borrowed"));
        let env = TestEnv {
            server: Rc::new(server.restart(opts.clone()).await.unwrap()),
        };
        let owner = owner.start(&env).await;
        let guest = guest.start(&env).await;
        let archive = owner.sync.space_by_id(id).await.unwrap();
        (env, owner, guest, archive)
    };
    let plan = archive.review_native().await.unwrap();
    let folders = if raw.is_some() { 2 } else { 1 };
    assert_eq!((plan.files, plan.folders, plan.bytes), (1, folders, 7));
    assert!(!listed(&guest.sync, id).await);
    archive.adopt_native(plan).await.unwrap();
    assert!(archive.set_server_access(Reader).await.is_err());
    let storage = published(&env, &archive).await;
    assert!(storage.imported);
    // The worker publishes on a separate device. Wait for the owner's
    // replica to consume that commit before checking its node handles.
    owner.flush().await;
    let private = storage.server_sharing.unwrap();
    if let Some(raw) = raw {
        let empty = archive.node("/Empty").await.unwrap().unwrap();
        assert_eq!(raw.request(Method::HEAD, "Empty/").await, StatusCode::OK);
        empty.delete().await.unwrap();
        owner.flush().await;
        published(&env, &archive).await;
        assert_eq!(
            raw.request(Method::HEAD, "Empty/").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(raw.request(Method::HEAD, "Reports/").await, StatusCode::OK);
        // An unrelated unrepresentable key must not stop other files syncing.
        assert_eq!(
            raw.request(Method::PUT, r"Reports/odd\name").await,
            StatusCode::OK
        );
        external
            .write(fixture, "Reports/Valid.txt", Some(b"ok".to_vec()))
            .await;
        let status = native_scan(&env, &archive).await;
        assert_eq!(status.issue_count, 1, "{status:?}");
        assert_eq!(status.issues[0].path, r"Reports/odd\name");
        owner.flush().await;
        assert_eq!(read(&archive, "/Reports/Valid.txt").await.unwrap(), b"ok");
        assert!(
            raw.request(Method::DELETE, r"Reports/odd\name")
                .await
                .is_success()
        );
        published(&env, &archive).await;
    }
    // An item grant must never move an imported file or directory out
    // of the externally managed tree, even before the server grant.
    for path in ["/Reports/May.txt", "/Reports"] {
        let node = archive.node(path).await.unwrap().unwrap();
        let err = node
            .share_link(fsync_client::LinkRights::Read)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("whole imported space"), "{err}");
    }
    published(&env, &archive).await;
    assert_eq!(
        external.read(fixture, "Reports/May.txt").await.unwrap(),
        b"read me"
    );
    assert_eq!(
        read(&archive, "/Reports/May.txt").await.unwrap(),
        b"read me"
    );
    if named {
        assert!(
            change(
                &env,
                &archive,
                Change::Withdraw {
                    source: "media".into()
                }
            )
            .await
            .is_err()
        );
    }
    assert_eq!(private.access, Off);
    assert!(!archive.shared_with_people().unwrap());
    assert!(private.can_manage);
    assert!(!listed(&guest.sync, id).await);
    if named {
        assert_eq!(private.limit, Off);
        assert!(archive.set_server_access(Reader).await.is_err());
        limit(&env, &archive, Off, Reader, Off).await.unwrap();
    } else {
        // The initial operator limit alone never authorizes a user.
        assert_eq!(private.limit, Reader);
    }
    assert!(archive.set_server_access(Writer).await.is_err());
    assert!(!listed(&guest.sync, id).await);
    let status = archive.set_server_access(Reader).await.unwrap();
    assert_eq!(status.server_sharing.unwrap().access, Reader);
    assert!(listed(&guest.sync, id).await);
    guest.flush().await;
    let shared = guest.sync.space_by_id(id).await.unwrap();
    assert_eq!(shared.verified_info().unwrap().role, Role::Reader);
    assert!(shared.verified_info().unwrap().via_server);
    assert!(!archive.verified_info().unwrap().via_server);
    assert!(archive.shared_with_people().unwrap());
    assert!(shared.shared_with_people().unwrap());
    assert!(shared.node("/.sync-staging").await.unwrap().is_none());
    assert_eq!(
        read(&shared, "/Reports/May.txt").await.as_deref(),
        Some(&b"read me"[..])
    );
    assert!(
        !shared
            .storage_status()
            .await
            .unwrap()
            .server_sharing
            .unwrap()
            .can_manage
    );
    assert!(shared.set_server_access(Writer).await.is_err());
    assert!(
        shared
            .put(
                "/wrong.txt",
                PutSource::Bytes(b"wrong".to_vec()),
                PutOptions::default()
            )
            .await
            .is_err()
    );
    // Private native roots, vaults, unapproved clients and machine identities are excluded.
    let vault = owner
        .sync
        .create_space_with_confidentiality("Private", Confidentiality::E2ee)
        .await
        .unwrap();
    assert!(vault.set_server_access(Reader).await.is_err());
    assert!(!listed(&guest.sync, vault.id()).await);
    let (machine, _) = crate::machines::service(&env, &owner).await;
    assert!(!listed(&machine, id).await);
    drop(machine);
    // Give a person a direct reader grant before the group becomes writable.
    let reader = env
        .account(
            &env.person("observer@example.org"),
            "Observer",
            DeviceOpts::http_only(),
        )
        .await;
    // Wait for actual membership, since an existing audience member
    // can read the probe even while an invitation is still pending.
    let inv = archive
        .share(
            "/",
            crate::sharing::opts(
                "observer@example.org",
                Role::Reader,
                true,
                fsync_client::Delivery::Instance,
            ),
        )
        .await
        .unwrap();
    reader
        .sync
        .accept_invite(&inv.invite_id.to_hex(), None)
        .await
        .unwrap();
    archive
        .complete_invite_for(inv.invite_id, reader.account())
        .await
        .unwrap();
    let first_key = server_key(&env, id).await;
    // No owner involvement when someone joins later, including an OIDC-only device.
    owner.net.set_offline(true);
    let newcomer = env.person("later@example.org");
    let later = env.device(&newcomer, "New", DeviceOpts::http_only()).await;
    later.sync.sign_in_plaintext().await.unwrap();
    let phone = env
        .device(&newcomer, "Second", DeviceOpts::http_only())
        .await;
    phone.sync.sign_in_plaintext().await.unwrap();
    assert!(phone.sync.plaintext_only());
    phone.flush().await;
    let folder = phone.sync.space_by_id(id).await.unwrap();
    assert_eq!(read(&folder, "/Reports/May.txt").await.unwrap(), b"read me");
    assert!(!listed(&phone.sync, vault.id()).await);
    owner.net.set_offline(false);
    // The operator can suspend and restore, but cannot silently promote.
    assert!(limit(&env, &archive, Reader, Off, Off).await.is_err());
    limit(&env, &archive, Reader, Off, Reader).await.unwrap();
    assert!(shared.storage_status().await.is_err());
    assert!(!listed(&guest.sync, id).await);
    limit(&env, &archive, Off, Writer, Reader).await.unwrap();
    assert!(listed(&guest.sync, id).await);
    guest.flush().await;
    assert_eq!(shared.verified_info().unwrap().role, Role::Reader);
    archive.set_server_access(Writer).await.unwrap();
    guest.flush().await;
    assert_eq!(shared.verified_info().unwrap().role, Role::Writer);
    reader.flush().await;
    assert!(listed(&reader.sync, id).await);
    let direct = reader.sync.space_by_id(id).await.unwrap();
    assert_eq!(direct.verified_info().unwrap().role, Role::Reader);
    assert!(!direct.verified_info().unwrap().via_server);
    assert!(
        direct
            .put(
                "/not-allowed",
                PutSource::Bytes(vec![0]),
                PutOptions::default()
            )
            .await
            .is_err()
    );
    guest.net.set_offline(true);
    put(&shared, "/Reports/June.txt", b"offline edit").await;
    guest.net.set_offline(false);
    guest.flush().await;
    published(&env, &archive).await;
    assert_eq!(
        external.read(fixture, "Reports/June.txt").await.unwrap(),
        b"offline edit"
    );
    external
        .write(fixture, "Reports/June.txt", Some(b"on disk".to_vec()))
        .await;
    published(&env, &archive).await;
    phone.flush().await;
    assert_eq!(
        read(&folder, "/Reports/June.txt").await.unwrap(),
        b"on disk"
    );
    if matches!(external, native_peer::Volume::Disk(_)) {
        // File names are for the owner and operator. Others only learn
        // that something needs attention.
        let link = std::path::Path::new(&root).join("Reports/Payroll");
        if let Some(volume) = mount.as_ref().filter(|m| m.kind == "smb") {
            // SMB without POSIX extensions can't create a symlink. A hard
            // link to a file outside the import must be rejected too.
            let outside = volume.dir.path().join("outside");
            fs::write(&outside, b"private").unwrap();
            fs::hard_link(outside, &link).unwrap();
        } else {
            std::os::unix::fs::symlink("elsewhere", &link).unwrap();
        }
        let status = native_scan(&env, &archive).await;
        assert_eq!(status.issues[0].path, "Reports/Payroll");
        assert_eq!(status.issue_count, 1);
        assert_eq!(status.server_sharing.unwrap().access, Writer);
        let admin = operator(&env, &archive).await;
        assert!(admin.to_string().contains("Reports/Payroll"));
        let other = shared.storage_status().await.unwrap();
        assert_eq!(other.state, fsync_client::Publication::Failed);
        assert!(other.issues.is_empty() && other.issue_count == 0);
        assert!(!other.reason.unwrap().contains("Payroll"));
        fs::remove_file(link).unwrap();
        published(&env, &archive).await;
    }
    put(&folder, "/Phone.txt", b"second device").await;
    phone.flush().await;
    owner.flush().await;
    assert_eq!(
        read(&archive, "/Phone.txt").await.unwrap(),
        b"second device"
    );
    // Revocation rotates the space keys, without changing the NAS.
    archive.set_server_access(Off).await.unwrap();
    // A direct reader still has access.
    assert!(archive.shared_with_people().unwrap());
    assert!(listed(&reader.sync, id).await);
    reader.flush().await;
    assert_eq!(read(&direct, "/Phone.txt").await.unwrap(), b"second device");
    drop(direct);
    drop(reader.stop().await);
    assert!(!listed(&phone.sync, id).await);
    assert!(!listed(&guest.sync, id).await);
    assert!(folder.storage_status().await.is_err());
    assert_eq!(
        external.read(fixture, "Reports/June.txt").await.unwrap(),
        b"on disk"
    );
    put(&archive, "/Private.txt", b"owner").await;
    owner.flush().await;
    archive.set_server_access(Reader).await.unwrap();
    let second_key = server_key(&env, id).await;
    assert_ne!(first_key, second_key);
    guest.flush().await;
    assert_eq!(read(&shared, "/Private.txt").await.unwrap(), b"owner");
    assert_eq!(shared.verified_info().unwrap().role, Role::Reader);
    // Both the admin ceiling and the signed grant survive a server restart.
    drop((folder, archive, shared, vault));
    drop(phone.stop().await);
    drop(later.stop().await);
    drop(owner.stop().await);
    let guest = guest.stop().await;
    opts.initial_offset_ms = env.server.clock.offset_ms();
    let server = Rc::try_unwrap(env.server).unwrap_or_else(|_| panic!("server still borrowed"));
    let env = TestEnv {
        server: Rc::new(server.restart(opts).await.unwrap()),
    };
    let guest = guest.start(&env).await;
    guest.net.set_offline(true);
    let folder = guest.sync.space_by_id(id).await.unwrap();
    assert_eq!(folder.verified_info().unwrap().role, Role::Reader);
    guest.net.set_offline(false);
    let fresh = env
        .account(
            &env.person("another@example.org"),
            "Fresh",
            DeviceOpts::http_only(),
        )
        .await;
    fresh.flush().await;
    let fresh = fresh.sync.space_by_id(id).await.unwrap();
    assert_eq!(read(&fresh, "/Reports/May.txt").await.unwrap(), b"read me");
    assert_eq!(read(&fresh, "/Private.txt").await.unwrap(), b"owner");
}
