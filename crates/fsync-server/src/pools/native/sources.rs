//! Sync Admin can offer a configured directory to one owner. No request
//! supplies a path. Claiming the source and the destination is atomic and
//! the publisher cannot use either until the owner approves the listing.
use super::*;
use fsync_proto::native::ServerAccess;

const SELECTION: &[u8] = b"native/source/1/";
const CLAIM: &[u8] = b"native/claim/1/";

#[derive(Default, Clone)]
pub(in crate::pools) struct Catalog {
    fixed: BTreeMap<Space, config::Import>,
    named: BTreeMap<String, config::Source>,
    #[cfg(target_os = "linux")]
    roots: Arc<std::sync::Mutex<roots::Checked>>,
}

#[derive(Serialize, Deserialize)]
struct Selection {
    id: String,
    owner: Account,
    location: tree::Digest,
    limit: ServerAccess,
}

#[derive(Serialize)]
pub struct SourceInfo {
    id: String,
    pool: String,
    name: String,
}

#[derive(Serialize)]
pub struct ImportInfo {
    name: String,
    limit: ServerAccess,
    /// Only unapproved offers created through Sync Admin can be withdrawn.
    withdraw: Option<String>,
    /// The owner's check of the offer, without the plan itself.
    review: Option<review::Outline>,
}

pub(in crate::pools) enum SourceStatus {
    Unset,
    Selected(ImportInfo),
    Unavailable,
}

impl config::Source {
    fn offer(&self, owner: Account, limit: ServerAccess) -> config::Import {
        config::Import {
            name: self.name.clone(),
            owner: hex::encode(owner),
            pool: self.pool.clone(),
            root: self.root.clone(),
            mount: self.mount,
            initial_server_access: limit,
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Claim {
    space: Space,
    // On space deletion an existing publisher loses its lease. Do not
    // reuse its directory until the running operation has had time to exit.
    release_after: Option<Ms>,
}

fn claim(tx: &mut (impl ReadTx + ?Sized), id: &str) -> Result<Option<Claim>, StoreError> {
    get(tx, CLAIM, id.as_bytes())
}

fn taken(tx: &mut dyn ReadTx, id: &str, now: Ms) -> Result<bool, StoreError> {
    Ok(claim(tx, id)?.is_some_and(|c| c.release_after.is_none_or(|until| until > now)))
}

impl Catalog {
    pub(in crate::pools) fn new(settings: &config::Settings) -> Result<Self, StoreError> {
        let mut catalog = Self {
            fixed: BTreeMap::new(),
            named: settings.sources.clone(),
            #[cfg(target_os = "linux")]
            roots: settings.roots.clone(),
        };
        for (id, entry) in &settings.imports {
            catalog.fixed.insert(config::space(id)?, entry.clone());
        }
        Ok(catalog)
    }

    /// Run the checks that startup had to skip while this directory was
    /// missing. Call from a blocking thread.
    #[cfg(target_os = "linux")]
    pub(in crate::pools) fn verify(
        &self,
        private: &std::path::Path,
        source: &config::Import,
    ) -> tree::Checked<()> {
        let lock = || self.roots.lock().unwrap_or_else(|e| e.into_inner());
        let path = std::path::Path::new(&source.root);
        if !lock().unavailable.contains(path) {
            return Ok(());
        }
        let root = roots::Root {
            path: path.to_owned(),
            import: Some((private.to_owned(), source.mount)),
        };
        match root.inspect() {
            roots::Found::Ready(volume) => lock()
                .accept(path, volume)
                .then_some(())
                .ok_or(tree::Failure::Identity),
            roots::Found::Unavailable => Err(tree::Failure::Unavailable),
            roots::Found::Invalid => Err(tree::Failure::Identity),
        }
    }

    pub(in crate::pools) fn is_empty(&self) -> bool {
        self.fixed.is_empty() && self.named.is_empty()
    }

    pub(in crate::pools) fn available(
        &self,
        tx: &mut dyn ReadTx,
        now: Ms,
    ) -> Result<Vec<SourceInfo>, StoreError> {
        let mut result = Vec::new();
        tx.prefetch(
            &mut self
                .named
                .keys()
                .map(|id| (Table::Host, [CLAIM, id.as_bytes()].concat())),
        )?;
        for (id, entry) in &self.named {
            if !taken(tx, id, now)? {
                result.push(SourceInfo {
                    id: id.clone(),
                    pool: entry.pool.clone(),
                    name: entry.name.clone(),
                });
            }
        }
        Ok(result)
    }

    pub(super) fn resolve(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        space: &Space,
    ) -> Result<Option<config::Import>, StoreError> {
        self.lookup(tx, space)?.map_err(invalid)
    }

    /// Even a replica that has not loaded the latest config must notice
    /// an existing selection. It cannot fall back to the default root.
    /// The inner error is limited to this space, unlike a database failure.
    pub(super) fn lookup(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        space: &Space,
    ) -> Result<Result<Option<config::Import>, &'static str>, StoreError> {
        let Some(selection) = get::<Selection>(tx, SELECTION, space)? else {
            return Ok(Ok(self.fixed.get(space).cloned()));
        };
        let Some(import) = self
            .named
            .get(&selection.id)
            .map(|s| s.offer(selection.owner, selection.limit))
            .filter(|source| source.fingerprint(space) == selection.location)
        else {
            return Ok(Err("restore the named source selected in Sync Admin"));
        };
        if self.fixed.contains_key(space)
            || claim(tx, &selection.id)?
                != Some(Claim {
                    space: *space,
                    release_after: None,
                })
        {
            return Ok(Err("resolve the conflicting native import assignments"));
        }
        Ok(Ok(Some(import)))
    }

    pub(super) fn assignments(
        &self,
        tx: &mut dyn ReadTx,
    ) -> Result<BTreeMap<Space, config::Import>, StoreError> {
        let mut all = self.fixed.clone();
        for (key, _) in tx.scan(
            Table::Host,
            KeyRange::prefix(SELECTION, &mut Vec::new()),
            1025,
            Dir::Asc,
        )? {
            let id = key[SELECTION.len()..]
                .try_into()
                .map_err(|_| invalid("invalid native source record"))?;
            let source = self
                .resolve(tx, &id)?
                .ok_or_else(|| invalid("missing source selection"))?;
            all.insert(id, source);
        }
        Ok(all)
    }

    pub(in crate::pools) fn info(
        &self,
        tx: &mut dyn ReadTx,
        space: &Space,
        now: Ms,
    ) -> Result<SourceStatus, StoreError> {
        // Only the operator view tolerates a missing selection. A worker,
        // approval or startup check must never substitute another directory.
        let binding = adoption::binding(tx, space)?;
        let import = match self.lookup(tx, space)? {
            Ok(Some(source)) if binding.as_ref().is_none_or(|b| b.matches(space, &source)) => {
                source
            }
            Ok(None) if binding.is_none() => return Ok(SourceStatus::Unset),
            _ => return Ok(SourceStatus::Unavailable),
        };
        let (withdraw, review) = if binding.is_none() {
            (
                get::<Selection>(tx, SELECTION, space)?.map(|s| s.id),
                review::outline(tx, space, &import, now)?,
            )
        } else {
            (None, None)
        };
        Ok(SourceStatus::Selected(ImportInfo {
            name: import.name,
            limit: binding.map_or(import.initial_server_access, |b| b.limit),
            withdraw,
            review,
        }))
    }

    pub(in crate::pools) fn attach(
        &self,
        tx: &mut dyn WriteTx,
        space: &Space,
        row: &t::SpaceRow,
        id: &str,
        limit: ServerAccess,
        now: Ms,
    ) -> Result<String, ControlError> {
        let source = self
            .named
            .get(id)
            .ok_or(ControlError::Stale)?
            .offer(row.owner, limit);
        if row.confidentiality != Confidentiality::Plaintext
            || row.parent.is_some()
            || !adoption::assigned(tx, space, &source)?
        {
            return Err(ControlError::Invalid(
                "Choose a top-level native plaintext space on the same pool.",
            ));
        }
        if self.resolve(tx, space)?.is_some()
            || taken(tx, id, now)?
            || adoption::binding(tx, space)?.is_some()
        {
            return Err(ControlError::Stale);
        }
        let state = get::<State>(tx, STATE, space)?.unwrap_or_default();
        if state.enabled
            || state.root.is_some()
            || !adoption::fresh(tx, space, row.owner, state.writer)?
        {
            return Err(ControlError::Invalid(adoption::FRESH));
        }
        let selected = Selection {
            id: id.into(),
            owner: row.owner,
            location: source.fingerprint(space),
            limit,
        };
        put(tx, SELECTION, space, &selected)?;
        put(
            tx,
            CLAIM,
            id.as_bytes(),
            &Claim {
                space: *space,
                release_after: None,
            },
        )?;
        Ok(format!(
            "Offer source {id} to {} · sharing limit {limit:?}",
            hex::encode(space)
        ))
    }
}

pub(in crate::pools) fn withdraw(
    tx: &mut dyn WriteTx,
    space: &Space,
    id: &str,
) -> Result<String, ControlError> {
    if !get::<Selection>(tx, SELECTION, space)?.is_some_and(|s| s.id == id)
        || adoption::binding(tx, space)?.is_some()
    {
        return Err(ControlError::Stale);
    }
    detach(tx, space, None)?;
    review::forget(tx, space)?;
    Ok(format!("Withdraw source {id} from {}", hex::encode(space)))
}

pub(super) fn detach(
    tx: &mut (impl WriteTx + ?Sized),
    space: &Space,
    release_after: Option<Ms>,
) -> Result<(), StoreError> {
    if let Some(selection) = get::<Selection>(tx, SELECTION, space)? {
        if claim(tx, &selection.id)?
            != Some(Claim {
                space: *space,
                release_after: None,
            })
        {
            return Err(invalid("invalid native source claim"));
        }
        if release_after.is_some() {
            put(
                tx,
                CLAIM,
                selection.id.as_bytes(),
                &Claim {
                    space: *space,
                    release_after,
                },
            )?;
        } else {
            tx.delete(Table::Host, &[CLAIM, selection.id.as_bytes()].concat())?;
        }
        tx.delete(Table::Host, &[SELECTION, space].concat())?;
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::testing::{TestOptions, TestServer};

    #[tokio::test]
    async fn an_outdated_server_still_publishes_the_spaces_it_knows() {
        let dir = tempfile::tempdir().unwrap();
        let pool = dir.path().join("pool");
        std::fs::create_dir(&pool).unwrap();
        let file = dir.path().join("storage.toml");
        std::fs::write(
            &file,
            format!("[pools.a]\ndriver='filesystem'\nroot={pool:?}\nmount='local'\n"),
        )
        .unwrap();
        let mut options = TestOptions::default();
        options
            .config
            .get_or_insert_with(Config::default)
            .storage_file = Some(file);
        let server = TestServer::start(options).await;
        let st = server.server().state().clone();
        let now = st.now_ms();
        let (imported, ordinary) = ([1; 16], [2; 16]);
        // Another replica already offers this source and the owner approved it.
        let offer = config::Source {
            name: "Team files".into(),
            pool: "a".into(),
            root: "/mnt/team".into(),
            mount: None,
        }
        .offer([10; 32], ServerAccess::Off);
        run_write(st.meta.clone(), move |tx| {
            for space in [imported, ordinary] {
                let row = t::SpaceRow {
                    confidentiality: Confidentiality::E2ee,
                    namespace: "test".into(),
                    owner: [10; 32],
                    parent: None,
                    region: "default".into(),
                    status: "active".into(),
                    created_ms: 1,
                    deleted_ms: None,
                    min_suite: 1,
                };
                t::space::T.put(tx, &t::space::key(&space), &row)?;
                let place = Assignment {
                    pool: "a".into(),
                    layout: Layout::Native,
                };
                put(tx, BINDING, &space, &place)?;
                State {
                    enabled: true,
                    ..Default::default()
                }
                .schedule(tx, &space, Some(now))?;
            }
            let selection = Selection {
                id: "media".into(),
                owner: [10; 32],
                location: offer.fingerprint(&imported),
                limit: ServerAccess::Off,
            };
            put(tx, SELECTION, &imported, &selection)?;
            let plan = fsync_proto::native::ImportPlan {
                space_id: SpaceId(imported),
                name: offer.name.clone(),
                files: 0,
                folders: 0,
                bytes: 0,
                ticket: String::new(),
            };
            adoption::pin(tx, &offer, &plan).map_err(|_| invalid("pin"))
        })
        .await
        .unwrap();
        // Only the other space should be scheduled for publication.
        assert_eq!(work::run(&st).await.unwrap(), 1);
        let state = run_read(st.meta.clone(), move |tx| {
            let old = Catalog::default();
            assert!(matches!(
                old.info(tx, &imported, now)?,
                SourceStatus::Unavailable
            ));
            assert!(matches!(old.info(tx, &ordinary, now)?, SourceStatus::Unset));
            get::<State>(tx, STATE, &imported)
        })
        .await
        .unwrap()
        .unwrap();
        assert!(state.enabled && state.lease.is_none());
        assert!(state.reason.is_none());
        assert_eq!(state.due, Some(now));
        // The same rule holds when a fixed source has been removed from
        // this replica's settings after the owner approved it.
        run_write(st.meta.clone(), move |tx| {
            tx.delete(Table::Host, &[SELECTION, &imported].concat())?;
            let old = Catalog::default();
            assert!(matches!(
                old.info(tx, &imported, now)?,
                SourceStatus::Unavailable
            ));
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
        assert_eq!(work::run(&st).await.unwrap(), 0);
        run_read(st.meta.clone(), move |tx| {
            let state = get::<State>(tx, STATE, &imported)?.unwrap();
            assert_eq!(state.due, Some(now));
            assert!(state.reason.is_none() && state.lease.is_none());
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    }
}
