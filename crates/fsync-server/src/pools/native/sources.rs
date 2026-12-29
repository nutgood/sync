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
        };
        for (id, entry) in &settings.imports {
            catalog.fixed.insert(config::space(id)?, entry.clone());
        }
        Ok(catalog)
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

    /// Even a replica that has not loaded the latest config must notice
    /// an existing selection. It cannot fall back to the default root.
    pub(super) fn resolve(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        space: &Space,
    ) -> Result<Option<config::Import>, StoreError> {
        let Some(selection) = get::<Selection>(tx, SELECTION, space)? else {
            return Ok(self.fixed.get(space).cloned());
        };
        let import = self
            .named
            .get(&selection.id)
            .map(|s| s.offer(selection.owner, selection.limit))
            .filter(|source| source.fingerprint(space) == selection.location)
            .ok_or_else(|| invalid("restore the named source selected in Sync Admin"))?;
        if self.fixed.contains_key(space)
            || claim(tx, &selection.id)?
                != Some(Claim {
                    space: *space,
                    release_after: None,
                })
        {
            return Err(invalid("resolve the conflicting native import assignments"));
        }
        Ok(Some(import))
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
    ) -> Result<Option<ImportInfo>, StoreError> {
        let Some(import) = self.resolve(tx, space)? else {
            return Ok(None);
        };
        let binding = adoption::binding(tx, space)?;
        let (withdraw, review) = if binding.is_none() {
            (
                get::<Selection>(tx, SELECTION, space)?.map(|s| s.id),
                review::outline(tx, space, &import, now)?,
            )
        } else {
            (None, None)
        };
        Ok(Some(ImportInfo {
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
