//! Offline check of a restored native tree against the durable receipts in
//! the same backup. A file-level restore can legitimately change inode and
//! birth time. Only the explicitly reviewed, byte-identical tree can be
//! rebound. No missing entry is interpreted as a deletion.
use super::*;
use tree::{Digest, Tree};

#[derive(Debug, Serialize)]
pub struct RestoreReview {
    pub pool: String,
    pub revision: u64,
    pub files: usize,
    pub folders: usize,
    pub bytes: u64,
    pub rebind_required: bool,
    pub approved: bool,
    pub fingerprint: String,
}

struct Baseline {
    state: State,
    record: Record,
    assignment: Assignment,
    revision: u64,
    encrypted: bool,
    fingerprint: Digest,
}

fn baseline(
    tx: &mut dyn ReadTx,
    space: &Space,
    source: Option<&config::Import>,
) -> Result<Baseline, StoreError> {
    let assignment = get::<Assignment>(tx, BINDING, space)?
        .filter(|a| a.layout == Layout::Native)
        .ok_or_else(|| invalid("select a native space"))?;
    let record = get::<Record>(tx, REGISTRY, assignment.pool.as_bytes())?
        .filter(|r| r.active)
        .ok_or_else(|| invalid("cannot verify an unattached pool"))?;
    let info = t::space::T
        .get(tx, &t::space::key(space))?
        .filter(|s| s.status == "active")
        .ok_or_else(|| invalid("expected an active space"))?;
    let head = t::space_head::T
        .get(tx, &t::space_head::key(space))?
        .ok_or_else(|| invalid("space has no committed head"))?;
    let state = get::<State>(tx, STATE, space)?
        .filter(|s| s.enabled && s.root.is_some() && s.complete_at(head.seq))
        .ok_or_else(|| invalid("a completed native publication is required"))?;
    if state.lease.is_some() {
        return Err(invalid(
            "a publication was in progress, use a quiescent snapshot",
        ));
    }
    let encrypted = info.confidentiality == Confidentiality::E2ee;
    if encrypted != state.writer.is_none()
        || encrypted && protected::head(tx, space).ok().flatten() != Some(head.seq)
    {
        return Err(invalid("incomplete publication inventory"));
    }
    let prefix = [receipts::WRITING, space].concat();
    if !tx
        .scan(
            Table::Host,
            KeyRange::prefix(&prefix, &mut Vec::new()),
            1,
            Dir::Asc,
        )?
        .is_empty()
    {
        return Err(invalid("unfinished native write"));
    }
    match (source, adoption::binding(tx, space)?) {
        (None, None) => {}
        (Some(root), Some(bound))
            if !encrypted
                && bound.pending.is_none()
                && root.pool == assignment.pool
                && bound.matches(space, root) => {}
        _ => return Err(invalid("restore the exact approved import configuration")),
    }
    let mut hash = blake3::Hasher::new_derive_key("sync native restore baseline 1");
    serde_json::to_writer(
        &mut hash,
        &(
            space,
            head.seq,
            &head.head[..],
            &state,
            &record,
            &assignment,
            encrypted,
            source.map(|r| r.fingerprint(space)),
        ),
    )
    .map_err(|_| invalid("cannot identify restored metadata"))?;
    Ok(Baseline {
        state,
        record,
        assignment,
        encrypted,
        revision: head.seq,
        fingerprint: *hash.finalize().as_bytes(),
    })
}

fn failure(e: tree::Failure) -> StoreError {
    invalid(e.reason())
}

// Open only the registered destination. Never enroll a replacement pool,
// create a blank projection or replay a pending rename in the new tree.
async fn open(
    cfg: &Config,
    db: Arc<dyn MetaStore>,
    space: Space,
    base: &Baseline,
    source: Option<&config::Import>,
    catalog: &sources::Catalog,
    driver: config::Driver,
) -> Result<Tree, StorageOpenError> {
    if driver.fingerprint()? != base.record.location {
        return Err(invalid("the configured pool location changed").into());
    }
    let known = base
        .state
        .root
        .as_deref()
        .ok_or_else(|| invalid("a completed native publication is required"))?;
    let scratch = tempfile::Builder::new()
        .prefix("verify-native-")
        .tempdir_in(cfg.tmp_dir())?;
    match driver {
        #[cfg(target_os = "linux")]
        config::Driver::Filesystem { root, mount } => {
            if let Some(source) = source {
                catalog.verify(&root, source).map_err(failure)?;
            }
            let disk = disk::Disk::open(root, mount, base.record.identity, false)?;
            let files = crate::filesystem::native::Files::verify_restore(
                disk,
                space,
                known,
                source.map(|s| (s.root.as_str(), s.mount)),
                scratch,
            )
            .map_err(failure)?;
            Ok(Tree::Disk(Box::new(files)))
        }
        #[cfg(not(target_os = "linux"))]
        config::Driver::Filesystem { .. } => {
            let _ = catalog;
            Err(invalid("filesystem pools require Linux").into())
        }
        config::Driver::S3 { config } => {
            let target = base.assignment.target(space);
            let store =
                S3BlobStore::named(&config, db, attach::volume_key(&target.pool), true).await?;
            let keys = crate::blob::s3::native::Keys::open(
                store.for_space(&space),
                tree::Known::Root(known),
                source.map(|s| s.root.as_str()),
                scratch,
            )
            .await
            .map_err(failure)?;
            Ok(Tree::S3(Box::new(keys)))
        }
    }
}

async fn review(
    db: Arc<dyn MetaStore>,
    space: Space,
    base: &Baseline,
    tree: &Tree,
) -> Result<RestoreReview, StoreError> {
    let listing = tree.scan().await.map_err(failure)?;
    let mut unverified = listing
        .keys()
        .map(String::as_str)
        .collect::<std::collections::BTreeSet<_>>();
    let mut hash = blake3::Hasher::new_derive_key("sync native restore review 1");
    hash.update(&base.fingerprint);
    serde_json::to_writer(&mut hash, &(tree.identity(), &listing))
        .map_err(|_| invalid("cannot identify restored files"))?;
    let (mut files, mut folders, mut bytes) = (0, 0, 0u64);
    let table = if base.encrypted {
        protected::ITEM
    } else {
        receipts::RECEIPT
    };
    let mut after = None::<Vec<u8>>;
    loop {
        let rows = run_read(db.clone(), move |tx| {
            let prefix = [table, &space].concat();
            let mut end = vec![];
            let mut range = KeyRange::prefix(&prefix, &mut end);
            if let Some(key) = &after {
                range = range.with_start(std::ops::Bound::Excluded(key));
            }
            tx.scan(Table::Host, range, 256, Dir::Asc)
        })
        .await?;
        let done = rows.len() < 256;
        after = rows.last().map(|(k, _)| k.clone());
        for (k, value) in rows {
            let (path, folder, digest) = if base.encrypted {
                let (path, digest) = protected::issued(&space, base.revision, &k, &value)?;
                (path, false, digest)
            } else {
                if receipts::old_intent(&k) {
                    return Err(invalid("unfinished native write"));
                }
                let r: receipts::Receipt = decode_row(Table::Host, &value)?;
                if r.missing || k != receipts::key(&space, &r.path) {
                    return Err(invalid("unsettled or mismatched native receipt"));
                }
                (r.path, r.external.folder, r.digest)
            };
            let item = listing
                .get(&path)
                .filter(|i| i.folder == folder && unverified.remove(path.as_str()))
                .ok_or_else(|| invalid("missing or mismatched entry in the restored tree"))?;
            if folder {
                folders += 1;
            } else {
                let staged = tree.read(&path, item).await.map_err(failure)?;
                if staged.size != item.size || staged.digest != digest {
                    return Err(invalid("restored bytes do not match publication receipts"));
                }
                bytes = bytes
                    .checked_add(staged.size)
                    .ok_or_else(|| invalid("byte count overflow"))?;
                files += 1;
            }
            hash.update(blake3::hash(&value).as_bytes());
        }
        if done {
            break;
        }
    }
    if !unverified.is_empty() {
        return Err(invalid("unexpected entries in the restored tree"));
    }
    if tree.scan().await.map_err(failure)? != listing {
        return Err(invalid("restored tree changed during verification"));
    }
    Ok(RestoreReview {
        pool: base.assignment.pool.clone(),
        revision: base.revision,
        files,
        folders,
        bytes,
        rebind_required: base.state.root.as_deref() != Some(tree.identity()),
        approved: false,
        fingerprint: hash.finalize().to_hex().to_string(),
    })
}

/// Stop all writers before invoking this check. Review first, then supply
/// that review's fingerprint to approve a restored directory at the same
/// location. The original owner grant and receipts stay in force.
pub async fn verify_native_restore(
    cfg: &Config,
    db: Arc<dyn MetaStore>,
    space_id: &str,
    confirm: Option<&str>,
) -> Result<RestoreReview, StorageOpenError> {
    let space = config::space(space_id)?;
    let mut settings = config::Settings::load(cfg)?;
    let catalog = sources::Catalog::new(&settings)?;
    let imports = catalog.clone();
    let (base, source) = run_read(db.clone(), move |tx| {
        let source = imports.resolve(tx, &space)?;
        Ok::<_, StoreError>((baseline(tx, &space, source.as_ref())?, source))
    })
    .await?;
    let driver = settings
        .pools
        .remove(&base.assignment.pool)
        .ok_or_else(|| invalid("restore the configured pool first"))?;
    let tree = open(
        cfg,
        db.clone(),
        space,
        &base,
        source.as_ref(),
        &catalog,
        driver,
    )
    .await?;
    let mut report = review(db.clone(), space, &base, &tree).await?;
    if let Some(expected) = confirm {
        if report.fingerprint != expected || !report.rebind_required {
            return Err(invalid("the review changed or this directory is already attached").into());
        }
        let root = tree.identity().to_owned();
        run_write(db, move |tx| {
            let current = baseline(tx, &space, source.as_ref())?;
            if current.fingerprint != base.fingerprint {
                return Err(invalid("publication changed during verification"));
            }
            let mut state = current.state;
            state.root = Some(root.clone());
            state.listing = None;
            state.checked_ms = None;
            state.reason = None;
            state.schedule(tx, &space, Some(0))
        })
        .await?;
        report.approved = true;
    }
    Ok(report)
}
