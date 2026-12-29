//! Adoption of an operator-selected tree is distinct from enabling a
//! freshly allocated tree. A plan covers the exact sorted revision listing,
//! never grants authority and is checked again under the publication lease.
use super::*;
use fsync_proto::native::ImportPlan;
use tree::{Checked, Digest, Failure, Snapshot, Tree};

pub(super) const IMPORT: &[u8] = b"native/import/1/";
pub(super) const FRESH: &str =
    "Import into a new, unshared plaintext space without files or history.";
const CHANGED: &str = "The source or destination changed. Review the import again.";

#[derive(Serialize, Deserialize)]
pub(super) struct Binding {
    location: Digest,
    pub pending: Option<ImportPlan>,
    #[serde(default)]
    pub limit: fsync_proto::native::ServerAccess,
}

impl Binding {
    pub fn matches(&self, space: &Space, source: &config::Import) -> bool {
        self.location == source.fingerprint(space)
    }
}

pub(super) fn binding(
    tx: &mut (impl ReadTx + ?Sized),
    space: &Space,
) -> Result<Option<Binding>, StoreError> {
    get(tx, IMPORT, space)
}

pub(super) fn detach(tx: &mut (impl WriteTx + ?Sized), space: &Space) -> Result<(), StoreError> {
    tx.delete(Table::Host, &[IMPORT, space].concat())
}

// Pin approved roots across configuration changes, including an accidental
// startup without the file. Before approval a proposal can be withdrawn.
pub(in crate::pools) async fn check_imports(
    db: Arc<dyn MetaStore>,
    imports: &sources::Catalog,
) -> Result<(), StoreError> {
    let imports = imports.clone();
    run_read(db, move |tx| {
        let imports = imports.assignments(tx)?;
        for (key, value) in tx.scan(Table::Host, KeyRange::prefix(IMPORT, &mut Vec::new()), 1025, Dir::Asc)? {
            let space: Space = key[IMPORT.len()..].try_into().map_err(|_| invalid("invalid import record"))?;
            let pinned: Binding = decode_row(Table::Host, &value)?;
            if !imports.get(&space).is_some_and(|s| pinned.matches(&space, s)) {
                return Err(invalid("restore the original imported root or disconnect it with a reviewed storage move"));
            }
        }
        for (space, source) in &imports {
            let info = t::space::T.get(tx, &t::space::key(space))?;
            let owner = config::account(&source.owner)?;
            if info.as_ref().is_some_and(|s| s.status == "deleted" && s.owner == owner) && binding(tx, space)?.is_none() {
                continue;
            }
            if !info.is_some_and(|s| s.owner == owner && s.parent.is_none()
                && s.confidentiality == Confidentiality::Plaintext && s.status == "active")
                || !assigned(tx, space, source)? {
                return Err(invalid("an import requires the named owner's top-level native plaintext space on that pool"));
            }
            if binding(tx, space)?.is_none()
                && get::<State>(tx, STATE, space)?.is_some_and(|s| s.enabled || s.root.is_some()) {
                return Err(invalid("cannot replace a previously enabled native tree with an import"));
            }
        }
        Ok(())
    }).await
}

pub(super) fn assigned(
    tx: &mut dyn ReadTx,
    space: &Space,
    source: &config::Import,
) -> Result<bool, StoreError> {
    Ok(get::<Assignment>(tx, BINDING, space)?
        .is_some_and(|p| p.layout == Layout::Native && p.pool == source.pool))
}

/// A server with stale settings can neither activate the default root over
/// an approved import nor opt a space into an unreviewed tree.
pub(super) fn proposal(
    st: &AppState,
    tx: &mut dyn ReadTx,
    space: &Space,
    owner: Account,
) -> ApiResult<Option<config::Import>> {
    let source = st.pools.imports.resolve(tx, space)?;
    if let Some(pinned) = binding(tx, space)? {
        if !source.as_ref().is_some_and(|s| pinned.matches(space, s)) {
            return Err(ApiError::unavailable());
        }
        return Ok(None);
    }
    if let Some(source) = source {
        if config::account(&source.owner)? != owner || !assigned(tx, space, &source)? {
            return Err(ApiError::invalid(
                "Check the server's imported root configuration.",
            ));
        }
        return Ok(Some(source));
    }
    Ok(None)
}

pub(super) fn fresh(
    tx: &mut dyn ReadTx,
    space: &Space,
    owner: Account,
    writer: Option<AccountId>,
) -> Result<bool, StoreError> {
    let versions = t::version::T.scan_keys(
        tx,
        KeyRange::prefix(&t::version::prefix1(space), &mut Vec::new()),
        1,
        Dir::Asc,
    )?;
    if !versions.is_empty() {
        return Ok(false);
    }
    for key in t::member::T.scan_keys(
        tx,
        KeyRange::prefix(&t::member::prefix1(space), &mut Vec::new()),
        3,
        Dir::Asc,
    )? {
        let subject = t::member::decode_key(&key)?.subject_id;
        if subject != owner && Some(AccountId(subject)) != writer {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn require_review(
    st: &AppState,
    tx: &mut dyn ReadTx,
    space: &Space,
    auth: &SpaceAuth,
    importing: bool,
) -> ApiResult<Option<config::Import>> {
    let source = proposal(st, tx, space, auth.space.owner)?;
    if source.is_some() != importing {
        return Err(ApiError::invalid(
            "Review the selected external source before granting access.",
        ));
    }
    if importing {
        let state = get::<State>(tx, STATE, space)?.unwrap_or_default();
        if auth.space.parent.is_some()
            || state.enabled
            || state.root.is_some()
            || !fresh(tx, space, auth.space.owner, state.writer)?
        {
            return Err(ApiError::invalid(FRESH));
        }
    }
    Ok(source)
}

fn plan(
    space: Space,
    source: &config::Import,
    placement: u64,
    identity: &str,
    snapshot: &Snapshot,
) -> Checked<ImportPlan> {
    let mut hash = blake3::Hasher::new_derive_key("sync native import review 1");
    hash.update(&source.fingerprint(&space));
    hash.update(&placement.to_be_bytes());
    // Preserve pending approvals from releases before server sharing.
    if source.initial_server_access != fsync_proto::native::ServerAccess::Off {
        serde_json::to_writer(&mut hash, &source.initial_server_access)
            .map_err(|_| Failure::Unsupported)?;
    }
    serde_json::to_writer(&mut hash, &(&source.name, identity, snapshot))
        .map_err(|_| Failure::Unsupported)?;
    let mut files = 0;
    let mut bytes = 0u64;
    for entry in snapshot.values().filter(|r| !r.folder) {
        files += 1;
        bytes = bytes.checked_add(entry.size).ok_or(Failure::Unsupported)?;
    }
    Ok(ImportPlan {
        space_id: SpaceId(space),
        name: source.name.clone(),
        files,
        folders: snapshot.len() as u64 - files,
        bytes,
        ticket: hash.finalize().to_hex().to_string(),
    })
}

pub(crate) async fn review(
    st: &AppState,
    principal: Principal,
    space: Space,
) -> ApiResult<ImportPlan> {
    let ctx = st.clone();
    let (source, placement) = run_read(st.meta.clone(), move |tx| {
        let auth = authorize_space(
            &ctx.chains,
            tx,
            &principal,
            space,
            Need::Owner,
            ctx.now_ms(),
        )?;
        require_plain(tx, &space, &auth)?;
        require_primary(&ctx, tx, &principal, auth.space.owner)?;
        let source =
            require_review(&ctx, tx, &space, &auth, true)?.ok_or_else(ApiError::not_found)?;
        Ok::<_, ApiError>((
            source,
            get::<State>(tx, STATE, &space)?
                .unwrap_or_default()
                .placement,
        ))
    })
    .await?;
    let st = st.clone();
    let target = Target {
        pool: pool_id(&source.pool),
        space,
    };
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(async move {
            let tree = Tree::open_at(&st, target, None, Some(&source)).await?;
            let snapshot = tree.scan().await?;
            plan(space, &source, placement, tree.identity(), &snapshot)
        })
    })
    .await
    .map_err(|_| ApiError::unavailable())?
    .map_err(|failure| ApiError::invalid(failure.reason()))
}

pub(super) fn pin(
    tx: &mut dyn WriteTx,
    source: &config::Import,
    plan: &ImportPlan,
) -> ApiResult<()> {
    let space = plan.space_id.0;
    put(
        tx,
        IMPORT,
        &space,
        &Binding {
            location: source.fingerprint(&space),
            pending: Some(plan.clone()),
            limit: source.initial_server_access,
        },
    )?;
    Ok(())
}

impl work::Lease {
    /// No imports, exports, notifications or deletions before the lease
    /// holder verifies the approved listing and commits the root identity.
    pub async fn accept(&self, tree: &Tree, snapshot: &Snapshot) -> Checked<()> {
        let Some(reviewed) = &self.pending else {
            return Ok(());
        };
        let source = self.import.as_ref().ok_or(Failure::Identity)?;
        let identity = tree.identity().to_owned();
        let matches = *reviewed == plan(self.space, source, self.placement, &identity, snapshot)?;
        let (space, owner) = (self.space, self.owner);
        let accepted = self
            .commit(move |tx| {
                let mut pinned = binding(tx, &space)?.ok_or(Failure::Lease)?;
                let mut state = get::<State>(tx, STATE, &space)?.ok_or(Failure::Lease)?;
                if !matches || !fresh(tx, &space, owner, state.writer)? {
                    state.enabled = false;
                    state.lease = None;
                    state.reason = Some(CHANGED.into());
                    state.schedule(tx, &space, None)?;
                    detach(tx, &space)?;
                    return Ok(false);
                }
                state.root = Some(identity.clone());
                pinned.pending = None;
                put(tx, IMPORT, &space, &pinned)?;
                put(tx, STATE, &space, &state)?;
                Ok(true)
            })
            .await?;
        if accepted {
            Ok(())
        } else {
            Err(Failure::Changed)
        }
    }
}

/// The server must reject a split even for clients predating the status flag.
#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn imported_folder_cannot_be_rebound_as_an_independent_child() {
    use crate::pools::tests::{configure, fixture};
    let (_dir, cfg, db) = fixture();
    configure(
        &cfg,
        r#"[defaults]
plaintext = {pool="a",layout="native"}"#,
    );
    let pools = Pools::open(&cfg, db.clone()).await.unwrap();
    run_write(db, move |tx| {
        let parent = [1; 16];
        let child = [2; 16];
        let owner = [3; 32];
        let plain = Confidentiality::Plaintext;
        pools.bind_new(tx, parent, owner, None, plain)?;
        put(
            tx,
            IMPORT,
            &parent,
            &Binding {
                location: [4; 32],
                pending: None,
                limit: Default::default(),
            },
        )?;
        let denied = pools
            .bind_new(tx, child, owner, Some(parent), plain)
            .unwrap_err();
        assert!(
            denied.to_string().contains("whole imported space"),
            "{denied}"
        );
        assert!(pools.target(tx, child)?.is_none());
        // Ordinary native spaces still support folder grants.
        detach(tx, &parent)?;
        pools.bind_new(tx, child, owner, Some(parent), plain)?;
        assert!(pools.target(tx, child)?.is_some());
        Ok::<(), ApiError>(())
    })
    .await
    .unwrap();
}
