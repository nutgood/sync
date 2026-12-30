//! Operator actions run in the same write transaction as the admin audit
//! event. A move updates placement only. Names, signed logs, grants, quotas
//! and the verified confidentiality profile are never rewritten here.
use super::*;
use crate::{
    Ms,
    store::tables::{self as t, AccountKind, AccountStatus},
};
use moves::{Job, Stage};

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("The account or space no longer exists.")]
    Missing,
    #[error("Storage settings changed. Refresh and review them again.")]
    Stale,
    #[error("{0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Store(#[from] StoreError),
}

type Result<T> = std::result::Result<T, ControlError>;

#[derive(Serialize)]
pub struct OperatorSpace {
    pub id: String,
    pub namespace: String,
    pub parent: Option<String>,
    pub confidentiality: Confidentiality,
    pub created_ms: Ms,
    pub home: bool,
    pub assignment: Option<Assignment>,
    pub publication: Option<fsync_proto::native::StorageStatus>,
    pub import: Option<native::sources::ImportInfo>,
    pub source_warning: Option<&'static str>,
    /// Relative to this pool only. Never expose a configured source path.
    pub native_directory: Option<String>,
    pub operation: Option<moves::Progress>,
}

#[derive(Serialize)]
pub struct OperatorPage {
    pub pools: Vec<PoolInfo>,
    pub sources: Vec<native::sources::SourceInfo>,
    pub policy: SpacePolicy,
    pub inherited: Defaults,
    pub overrides: Defaults,
    pub spaces: Vec<OperatorSpace>,
    pub next: Option<String>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
pub enum Change {
    Review {
        destination: Option<Assignment>,
    },
    /// Select an allowlisted source. The owner still approves the exact
    /// listing and signs any server-wide role on their own device.
    Attach {
        source: String,
        limit: fsync_proto::native::ServerAccess,
    },
    Withdraw {
        source: String,
    },
    /// Set an upper bound for the owner's signed server-wide grant.
    Sharing {
        previous: fsync_proto::native::ServerAccess,
        next: fsync_proto::native::ServerAccess,
        access: fsync_proto::native::ServerAccess,
    },
    Start,
    /// Explicitly leave the old external files where they are. Requires
    /// acknowledging both sides of the replication boundary.
    Disconnect {
        head: u64,
        published: Option<u64>,
    },
    Pause,
    Resume,
    /// Return new writes to the prior pool, then copy back verified objects.
    /// Disconnecting a live native view also requires its reviewed revisions.
    Reverse {
        head: Option<u64>,
        published: Option<u64>,
    },
    Dismiss,
}

fn check_account(tx: &mut dyn ReadTx, owner: &Account) -> Result<()> {
    let row = t::account::T
        .get(tx, &t::account::key(owner))?
        .filter(|row| row.status != AccountStatus::Reset)
        .ok_or(ControlError::Missing)?;
    if row.kind != AccountKind::Person {
        return Err(ControlError::Invalid(
            "Choose the person who owns the space.",
        ));
    }
    Ok(())
}

const OFFLINE: ControlError = ControlError::Invalid(
    "The destination is offline. Check the storage connection and try again.",
);

impl crate::AppState {
    /// Check the destination immediately before changing placement, without
    /// holding the account transaction open during disk or network I/O. The
    /// write rechecks the same operation revision, placement and pool status.
    pub async fn check_storage_move(
        &self,
        owner: Account,
        space: Space,
        revision: Option<&str>,
        change: &Change,
    ) -> Result<()> {
        let reverse = match change {
            Change::Start | Change::Disconnect { .. } | Change::Resume => false,
            Change::Reverse { .. } => true,
            _ => return Ok(()),
        };
        let revision = revision.ok_or(ControlError::Stale)?.to_owned();
        let target = run_read(self.meta.clone(), move |tx| {
            let job = get::<Job>(tx, moves::JOB, &space)?
                .filter(|j| j.owner == owner && j.progress.revision == revision)
                .ok_or(ControlError::Stale)?;
            Ok::<_, ControlError>(if reverse {
                job.progress.source
            } else {
                job.progress.destination
            })
        })
        .await?;
        if let Some(target) = target {
            let slot = self
                .pools
                .backends
                .get(&pool_id(&target.pool))
                .ok_or(ControlError::Stale)?;
            slot.probe().await.map_err(|_| OFFLINE)
        } else {
            let check = async {
                if self.blobs.shared() {
                    return self.blobs.check().await.map_err(|_| OFFLINE);
                }
                let guard = self
                    .pools
                    .volume_probe
                    .clone()
                    .try_lock_owned()
                    .map_err(|_| OFFLINE)?;
                let state = self.clone();
                tokio::task::spawn_blocking(move || {
                    let _guard = guard;
                    crate::store::verify_volume(&state.cfg, state.meta.as_ref())
                })
                .await
                .map_err(|_| OFFLINE)?
                .map_err(|_| OFFLINE)
            };
            tokio::time::timeout(std::time::Duration::from_secs(3), check)
                .await
                .map_err(|_| OFFLINE)?
        }
    }
}

impl Pools {
    fn online(&self, destination: Option<&Assignment>) -> Result<()> {
        if let Some(assignment) = destination {
            let slot = self
                .backends
                .get(&pool_id(&assignment.pool))
                .ok_or(ControlError::Stale)?;
            if !slot.available() {
                return Err(OFFLINE);
            }
        }
        Ok(())
    }

    fn inherited(&self, policy: SpacePolicy, owner: &Account) -> Defaults {
        let mut inherited = self.defaults.clone();
        if let Some(user) = self.configured.get(owner) {
            inherited.overlay(user);
        }
        inherited.home.get_or_insert(policy.home);
        inherited
    }

    pub fn account(
        &self,
        tx: &mut dyn ReadTx,
        policy: SpacePolicy,
        owner: Account,
        after: Option<Space>,
        now: Ms,
    ) -> Result<OperatorPage> {
        check_account(tx, &owner)?;
        const PAGE: usize = 48;
        let mut end = Vec::new();
        let prefix = t::space_by_owner::prefix1(&owner);
        let mut range = KeyRange::prefix(&prefix, &mut end);
        let start = after.map(|id| t::space_by_owner::key(&owner, &id));
        if let Some(start) = &start {
            range = range.with_start(std::ops::Bound::Excluded(start));
        }
        let keys = t::space_by_owner::T.scan_keys(tx, range, PAGE + 1, Dir::Asc)?;
        let more = keys.len() > PAGE;
        let ids = keys
            .iter()
            .take(PAGE)
            .map(|k| t::space_by_owner::decode_key(k).map(|k| k.space_id))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        tx.prefetch(&mut ids.iter().flat_map(|id| {
            [
                (Table::Space, t::space::key(id)),
                (Table::Host, [BINDING, id].concat()),
                (Table::Host, [moves::JOB, id].concat()),
            ]
        }))?;
        let mut spaces = Vec::with_capacity(ids.len());
        let next = if more {
            ids.last().map(hex::encode)
        } else {
            None
        };
        let mut homes = BTreeMap::new();
        let chains = crate::domain::state::ChainCache::default();
        for space in ids {
            if let Some(row) = t::space::T.get(tx, &t::space::key(&space))?
                && row.owner == owner
                && row.status == "active"
            {
                if !homes.contains_key(&row.namespace) {
                    let key = crate::domain::home::key(&owner, &row.namespace);
                    homes.insert(row.namespace.clone(), tx.get(Table::Host, &key)?);
                }
                let assignment = get::<Assignment>(tx, BINDING, &space)?;
                let (publication, place) = if assignment
                    .as_ref()
                    .is_some_and(|a| a.layout == Layout::Native)
                {
                    let head = t::space_head::T
                        .get(tx, &t::space_head::key(&space))?
                        .map_or(0, |h| h.seq);
                    let (mut status, place) = native::report(&chains, tx, space, &row, head, now)?;
                    native::add_issues(tx, &space, &mut status)?;
                    (Some(status), place)
                } else {
                    (None, None)
                };
                use native::sources::SourceStatus;
                let source = if publication.is_some()
                    && row.parent.is_none()
                    && row.confidentiality == Confidentiality::Plaintext
                {
                    self.imports.info(tx, &space, now)?
                } else {
                    SourceStatus::Unset
                };
                let (import, source_warning) = match source {
                    SourceStatus::Selected(info) => (Some(info), None),
                    SourceStatus::Unset => (None, None),
                    SourceStatus::Unavailable => (
                        None,
                        Some(
                            "This server cannot find the selected source. Check the storage settings on each server, then refresh.",
                        ),
                    ),
                };
                let id = hex::encode(space);
                let native_directory = place
                    .filter(|_| source_warning.is_none() && import.is_none())
                    .map(|place| match place.directory() {
                        Some(dir) => format!("spaces/{id}/{dir}/files/"),
                        None => format!("spaces/{id}/files/"),
                    });
                spaces.push(OperatorSpace {
                    import,
                    source_warning,
                    native_directory,
                    home: homes[&row.namespace].as_deref() == Some(space.as_slice()),
                    id,
                    namespace: row.namespace,
                    parent: row.parent.map(hex::encode),
                    created_ms: row.created_ms,
                    confidentiality: row.confidentiality,
                    assignment,
                    publication,
                    operation: get::<Job>(tx, moves::JOB, &space)?.map(|job| job.progress),
                });
            }
        }
        Ok(OperatorPage {
            pools: self.list().collect(),
            sources: self.imports.available(tx, now)?,
            policy,
            inherited: self.inherited(policy, &owner),
            overrides: get(tx, USER, &owner)?.unwrap_or_default(),
            spaces,
            next,
        })
    }

    pub fn set_defaults(
        &self,
        tx: &mut dyn WriteTx,
        policy: SpacePolicy,
        owner: Account,
        previous: &Defaults,
        next: &Defaults,
    ) -> Result<()> {
        check_account(tx, &owner)?;
        if !self.enabled() {
            return Err(ControlError::Invalid(
                "Configure storage pools before assigning them.",
            ));
        }
        self.validate(policy, next).map_err(|_| {
            ControlError::Invalid("Choose an allowed home profile and a configured pool.")
        })?;
        if get::<Defaults>(tx, USER, &owner)?.unwrap_or_default() != *previous {
            return Err(ControlError::Stale);
        }
        if *next == Defaults::default() {
            tx.delete(Table::Host, &[USER, &owner].concat())?;
        } else {
            put(tx, USER, &owner, next)?;
        }
        Ok(())
    }

    /// Return an audit description without paths, filenames or credentials.
    pub fn change(
        &self,
        tx: &mut dyn WriteTx,
        owner: Account,
        space: Space,
        revision: Option<&str>,
        cmd: &Change,
        now: Ms,
    ) -> Result<String> {
        check_account(tx, &owner)?;
        let row = t::space::T
            .get(tx, &t::space::key(&space))?
            .filter(|s| s.owner == owner && s.status == "active")
            .ok_or(ControlError::Missing)?;
        let existing = get::<Job>(tx, moves::JOB, &space)?;
        if existing.as_ref().map(|job| job.progress.revision.as_str()) != revision {
            return Err(ControlError::Stale);
        }
        if let Change::Attach { source, limit } = cmd {
            if existing.is_some() {
                return Err(ControlError::Invalid(
                    "Finish or dismiss the storage operation before selecting a source.",
                ));
            }
            return self.imports.attach(tx, &space, &row, source, *limit, now);
        }
        if let Change::Withdraw { source } = cmd {
            return native::sources::withdraw(tx, &space, source);
        }
        if let Change::Sharing {
            previous,
            next,
            access,
        } = *cmd
        {
            return native::sharing::set_limit(tx, &space, previous, next, access);
        }
        let current = get::<Assignment>(tx, BINDING, &space)?;
        let stamp = hex::encode(
            crate::ids::random_bytes::<16>().map_err(|_| invalid("operation ID unavailable"))?,
        );
        let id = hex::encode(space);
        let mut job = match cmd {
            Change::Review { destination } => {
                if existing
                    .as_ref()
                    .is_some_and(|j| !matches!(j.progress.stage, Stage::Ready | Stage::Complete))
                {
                    return Err(ControlError::Stale);
                }
                if let Some(dest) = destination {
                    if !self.names.contains_key(&dest.pool) {
                        return Err(ControlError::Invalid("Select a configured pool."));
                    }
                    self.online(Some(dest))?;
                    if current.as_ref() == Some(dest) {
                        return Err(ControlError::Invalid("Select a different destination."));
                    }
                }
                Job::new(owner, current.clone(), destination.clone(), now)
            }
            _ => existing.ok_or(ControlError::Stale)?,
        };
        let status = job.progress.stage;
        let description = match cmd {
            Change::Review { destination } => {
                if destination.is_some() {
                    "Review move"
                } else {
                    "Measure usage"
                }
            }
            Change::Start | Change::Disconnect { .. }
                if status == Stage::Ready && current == job.progress.source =>
            {
                let dest = job
                    .progress
                    .destination
                    .as_ref()
                    .ok_or(ControlError::Stale)?;
                self.online(Some(dest))?;
                let native_source = current.as_ref().is_some_and(|a| a.layout == Layout::Native);
                match cmd {
                    Change::Disconnect { head, published } if native_source => {
                        native::detach(tx, &space, *head, *published, now)?
                    }
                    Change::Start if !native_source => {}
                    _ => {
                        return Err(ControlError::Invalid(
                            "Review the native copy and confirm disconnection before moving.",
                        ));
                    }
                }
                // New allocations go straight to the new pool. A previously
                // authorized upload must recheck this binding before commit.
                put(tx, BINDING, &space, dest)?;
                job.begin();
                if native_source {
                    "Disconnect native files and start move"
                } else {
                    "Start move"
                }
            }
            Change::Pause if status == Stage::Copying => {
                job.progress.stage = Stage::Paused;
                "Pause move"
            }
            Change::Resume
                if matches!(status, Stage::Paused | Stage::Failed)
                    && current == job.progress.destination =>
            {
                self.online(current.as_ref())?;
                job.progress.stage = Stage::Copying;
                job.progress.problem = None;
                "Resume move"
            }
            Change::Reverse { head, published }
                if matches!(status, Stage::Paused | Stage::Failed)
                    && current == job.progress.destination =>
            {
                self.online(job.progress.source.as_ref())?;
                if current.as_ref().is_some_and(|a| a.layout == Layout::Native) {
                    native::detach(
                        tx,
                        &space,
                        head.ok_or(ControlError::Stale)?,
                        *published,
                        now,
                    )?;
                } else if head.is_some() || published.is_some() {
                    return Err(ControlError::Stale);
                }
                // Reversing a move never reattaches a disconnected external
                // directory, whose contents and permissions may have changed.
                job.reverse();
                match &job.progress.destination {
                    Some(back) => put(tx, BINDING, &space, back)?,
                    None => tx.delete(Table::Host, &[BINDING, &space].concat())?,
                }
                "Reverse move"
            }
            Change::Dismiss
                if matches!(status, Stage::Reviewing | Stage::Ready | Stage::Complete) =>
            {
                job.remove(tx, space)?;
                return Ok(format!("Dismiss storage report · {id}"));
            }
            _ => return Err(ControlError::Stale),
        };
        job.progress.revision = stamp;
        job.progress.updated_ms = now;
        let destination = job.progress.destination.as_ref().map_or(
            if job.progress.returning {
                "installation storage"
            } else {
                "usage only"
            },
            |dest| dest.pool.as_str(),
        );
        let description = format!("{description} · {id} · {destination}");
        job.save(tx, space, job.runnable().then_some(now))?;
        Ok(description)
    }
}
