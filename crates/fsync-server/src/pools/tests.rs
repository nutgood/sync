use super::*;
use crate::{BlobKey, SqliteStore};
use std::fs;
use tempfile::{TempDir, tempdir};

pub(super) fn fixture() -> (TempDir, Config, Arc<dyn MetaStore>) {
    let dir = tempdir().unwrap();
    let cfg = Config {
        data_dir: dir.path().join("data"),
        storage_file: Some(dir.path().join("pools.toml")),
        spaces: SpacePolicy {
            allow_plaintext: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let db = Arc::new(SqliteStore::open(dir.path().join("metadata")).unwrap());
    fs::create_dir(dir.path().join("a")).unwrap();
    fs::create_dir(dir.path().join("b")).unwrap();
    (dir, cfg, db)
}

pub(super) fn configure(cfg: &Config, rules: &str) {
    let file = cfg.storage_file.as_ref().unwrap();
    let dir = file.parent().unwrap();
    fs::write(
        file,
        format!(
            r#"
[pools.a]
driver = "filesystem"
root = {:?}
mount = "local"

[pools.b]
driver = "filesystem"
root = {:?}
mount = "local"

{rules}"#,
            dir.join("a"),
            dir.join("b")
        ),
    )
    .unwrap();
}

#[tokio::test]
async fn a_pool_requires_the_original_volume_on_every_operation() {
    let (dir, cfg, db) = fixture();
    configure(&cfg, "");
    let pools = Pools::open(&cfg, db.clone()).await.unwrap();
    let other = Pools::open(&cfg, db.clone()).await.unwrap();
    let a = Target {
        pool: pool_id("a"),
        space: [2; 16],
    };
    let b = Target {
        pool: pool_id("b"),
        ..a
    };
    let c = Target {
        space: [3; 16],
        ..a
    };
    let key = BlobKey([7; 32]);
    for (target, text) in [(a, "first"), (b, "second"), (c, "third")] {
        let store = pools.resolve(target).unwrap();
        store.put(key, text.into()).await.unwrap();
        store.put(key, text.into()).await.unwrap();
        assert!(store.put(key, "different".into()).await.is_err());
        let peer = other.resolve(target).unwrap();
        assert_eq!(
            peer.get_range(key, 0, text.len() as u64).await.unwrap(),
            text
        );
        assert!(matches!(
            peer.get_range(key, 1, text.len() as u64).await,
            Err(BlobError::Range)
        ));
    }
    let path = dir.path().join("a");
    let retained = dir.path().join("old");
    fs::rename(&path, &retained).unwrap();
    fs::create_dir(&path).unwrap();
    let store = pools.resolve(a).unwrap();
    assert!(pools.check().await.is_err());
    assert!(store.get_range(key, 0, 1).await.is_err());
    assert!(store.put(key, "missing".into()).await.is_err());
    assert!(store.delete(key).await.is_err());
    assert!(Pools::open(&cfg, db.clone()).await.is_err());
    assert!(fs::read_dir(&path).unwrap().next().is_none());
    fs::remove_dir(path.clone()).unwrap();
    fs::rename(retained, &path).unwrap();
    pools.check().await.unwrap();
    assert_eq!(store.get_range(key, 1, 3).await.unwrap(), "irs");
    store.delete(key).await.unwrap();
    store.delete(key).await.unwrap();
    assert_eq!(pools.resolve(b).unwrap().len(key).await.unwrap(), Some(6));
    assert_eq!(pools.resolve(c).unwrap().len(key).await.unwrap(), Some(5));
    let otherdb = Arc::new(SqliteStore::open(dir.path().join("other")).unwrap());
    assert!(Pools::open(&cfg, otherdb).await.is_err());
    let mut disabled = cfg.clone();
    disabled.storage_file = None;
    assert!(Pools::open(&disabled, db).await.is_err());
}

#[tokio::test]
async fn invalid_policies_and_wrong_mounts_fail_before_use() {
    let (dir, cfg, db) = fixture();
    let file = cfg.storage_file.as_ref().unwrap();
    for rule in [
        "[defaults]\nplaintext = { pool = 'missing' }",
        "[defaults]\nplaintext = { pool = 'a', layout = 'bad' }",
        "[defaults]\nplaintext = { pool = 'a', typo = true }",
        "[users.somebody]\nhome = 'plaintext'",
        "[tenants.org]\naccounts = []\n[tenants.org.defaults]",
    ] {
        configure(&cfg, rule);
        assert!(Pools::open(&cfg, db.clone()).await.is_err());
    }
    configure(&cfg, "");
    let contents = fs::read_to_string(file).unwrap();
    fs::write(file, contents.replace("/b\"", "/a\"")).unwrap();
    assert!(Pools::open(&cfg, db.clone()).await.is_err());
    assert!(fs::read_dir(dir.path().join("a")).unwrap().next().is_none());
    for mount in ["nfs", "smb"] {
        fs::write(file, contents.replace("local", mount)).unwrap();
        let fresh = Arc::new(SqliteStore::open(dir.path().join(mount)).unwrap());
        assert!(Pools::open(&cfg, fresh).await.is_err());
    }
    fs::write(file, contents).unwrap();
    fs::write(dir.path().join("a/photo.jpg"), b"existing").unwrap();
    assert!(Pools::open(&cfg, db.clone()).await.is_err());
    assert_eq!(fs::read_dir(dir.path().join("a")).unwrap().count(), 1);
    assert_eq!(
        fs::read(dir.path().join("a/photo.jpg")).unwrap(),
        b"existing"
    );
}

#[tokio::test]
async fn tenant_then_user_override_stays_bound_on_restart_and_grants() {
    let (_dir, cfg, db) = fixture();
    let user = [1; 32];
    let second = [2; 32];
    configure(
        &cfg,
        &format!(
            r#"
[defaults]
e2ee = {{ pool="a" }}
plaintext = {{ pool="a" }}
[tenants.team]
accounts = ["{}", "{}"]
[tenants.team.defaults]
home = "plaintext"
plaintext = {{pool="b"}}
[users."{}"]
e2ee = {{ pool="b" }}
"#,
            hex::encode(user),
            hex::encode(second),
            hex::encode(user)
        ),
    );
    let pools = Pools::open(&cfg, db.clone()).await.unwrap();
    let base = cfg.spaces;
    run_write(db.clone(), move |tx| {
        assert_eq!(
            pools.policy(tx, base, Some(&user))?.home,
            Confidentiality::Plaintext
        );
        assert_eq!(pools.policy(tx, base, None)?.home, Confidentiality::E2ee);
        for (i, owner, mode) in [
            (1, user, Confidentiality::E2ee),
            (2, second, Confidentiality::E2ee),
            (3, second, Confidentiality::Plaintext),
            (4, [3; 32], Confidentiality::Plaintext),
        ] {
            pools.bind_new(tx, [i; 16], owner, None, mode)?;
        }
        Ok::<_, ApiError>(())
    })
    .await
    .unwrap();
    configure(
        &cfg,
        r#"[defaults]
e2ee = { pool = "a" }
plaintext = { pool = "b" }"#,
    );
    let pools = Pools::open(&cfg, db.clone()).await.unwrap();
    run_write(db, move |tx| {
        pools.bind_new(tx, [5; 16], user, Some([1; 16]), Confidentiality::E2ee)?;
        pools.bind_new(tx, [6; 16], user, None, Confidentiality::E2ee)?;
        for (i, name) in [(1, "b"), (2, "a"), (3, "b"), (4, "a"), (5, "b"), (6, "a")] {
            assert_eq!(
                pools.target(tx, [i; 16])?,
                Some(Target {
                    pool: pool_id(name),
                    space: [i; 16]
                })
            );
        }
        Ok::<_, ApiError>(())
    })
    .await
    .unwrap();
}

#[test]
fn import_roots_are_distinct_from_private_data_and_from_each_other() {
    let (tmp, mut cfg, _) = fixture();
    let dir = tmp.path();
    let public = dir.join("public");
    fs::create_dir_all(public.join("inside")).unwrap();
    fs::create_dir_all(dir.join("a/sub")).unwrap();
    fs::create_dir(&cfg.data_dir).unwrap();
    std::os::unix::fs::symlink(&public, dir.join("alias")).unwrap();
    let import = |byte, root: &std::path::Path| {
        format!(
            "[imports.{}]\nname = 'Reports'\nowner = '{}'\npool = 'a'\nroot = {root:?}\n",
            hex::encode([byte; 16]),
            hex::encode([4; 32]),
        )
    };
    let good = import(1, &public);
    configure(&cfg, &good);
    config::Settings::load(&cfg).unwrap();
    for bad in [
        import(1, &cfg.data_dir),
        import(1, &dir.join("alias")),
        import(1, &dir.join("a/sub")),
        import(1, &dir.join("b")),
        import(1, dir),
        import(0, &public),
        import(2, &dir.join("missing")),
        good.clone() + &import(2, &public),
        good.clone() + &import(2, &public.join("inside")),
    ] {
        configure(&cfg, &bad);
        assert!(config::Settings::load(&cfg).is_err(), "{bad}");
    }
    configure(&cfg, &good);
    let secret = public.join("private");
    fs::write(&secret, "fixture").unwrap();
    cfg.private_paths.push(secret);
    assert!(config::Settings::load(&cfg).is_err());
}

#[test]
fn the_native_scan_limit_is_optional_and_bounded() {
    let (_dir, cfg, _db) = fixture();
    let load = |rules: &str| {
        configure(&cfg, rules);
        config::Settings::load(&cfg).and_then(|s| s.native.idle_ms())
    };
    assert_eq!(load("").unwrap(), 60_000);
    assert_eq!(load("[native]\nscan_seconds = 5").unwrap(), 5_000);
    assert_eq!(load("[native]\nscan_seconds = 86400").unwrap(), 86_400_000);
    for bad in ["scan_seconds = 4", "scan_seconds = 86401", "interval = 9"] {
        assert!(load(&format!("[native]\n{bad}")).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn an_import_entry_outlives_its_purged_space() {
    use crate::store::tables as t;
    let (dir, cfg, db) = fixture();
    let space = [1; 16];
    let root = dir.path().join("public");
    fs::create_dir(&root).unwrap();
    configure(
        &cfg,
        &format!(
            "[imports.{}]\nname = 'Reports'\nowner = '{}'\npool = 'a'\nroot = {root:?}\n",
            hex::encode(space),
            hex::encode([4; 32]),
        ),
    );
    let row = |status: &str| t::SpaceRow {
        confidentiality: Confidentiality::Plaintext,
        namespace: "test".into(),
        owner: [4; 32],
        parent: None,
        region: "default".into(),
        status: status.into(),
        created_ms: 1,
        deleted_ms: None,
        min_suite: 1,
    };
    let deleted = row("deleted");
    run_write(db.clone(), move |tx| {
        t::space::T.put(tx, &t::space::key(&space), &deleted)
    })
    .await
    .unwrap();
    Pools::open(&cfg, db.clone()).await.unwrap();
    run_write(db.clone(), move |tx| {
        t::space::T.delete(tx, &t::space::key(&space))
    })
    .await
    .unwrap();
    Pools::open(&cfg, db.clone()).await.unwrap();
    // An active space still has to match its entry exactly.
    let active = row("active");
    run_write(db.clone(), move |tx| {
        t::space::T.put(tx, &t::space::key(&space), &active)
    })
    .await
    .unwrap();
    assert!(Pools::open(&cfg, db).await.is_err());
}
