//! Bind selected rows to the shared reference channel.
//!
//! Ordinary SQLite replication refuses a bound image. Copying its selected
//! columns or durable outbox into a whole-space stream would bypass the
//! collection audience.

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

pub(crate) fn reserved(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("__fsync_ref_")
}

pub(crate) fn unbound(conn: &rusqlite::Connection) -> crate::Result<()> {
    if conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE lower(name) GLOB '__fsync_ref_*')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(crate::Error::Schema(
            "A shared reference projection cannot be replicated through a space stream".into(),
        ));
    }
    Ok(())
}

pub(crate) fn authorize(ctx: &AuthContext<'_>) -> Option<Authorization> {
    match ctx.action {
        AuthAction::Read { table_name, .. }
        | AuthAction::Insert { table_name }
        | AuthAction::Delete { table_name }
        | AuthAction::Update { table_name, .. }
            if reserved(table_name)
                && !ctx
                    .accessor
                    .is_some_and(|name| name.starts_with("__fsync_ref_capture_")) =>
        {
            Some(Authorization::Deny)
        }
        _ => None,
    }
}

mod capture;
mod payload;
mod plan;
mod projection;
mod publish;
mod reader;

pub use plan::{Audiences, Inventory, Plan, SCHEMA, Tables};
pub use projection::{Preparing, PreparingKind};
pub use publish::{Conflict, Draft, Operation, Published};
pub use rusqlite::Connection;

use crate::{Error, Query, Result, Transaction, sql::Engine};
use fsync_client::{
    SpaceId,
    references::{
        Access, Endpoint, Library, LinkKey, LinkQuery, Pending, Progress, RefId, Row, Subscription,
        random_id,
    },
};
use fsync_proto::{ids::Hash32, references::Action};
use rusqlite::{OptionalExtension, Params, params};

const OWNER_ONLY: Error = Error::Policy("This operation requires the publishing database");

fn checked_id(id: &[u8]) -> Result<()> {
    if id.is_empty() || id.len() > 1024 {
        return Err(Error::Key(
            "Use stable nonempty BLOB identifiers of at most 1024 bytes".into(),
        ));
    }
    Ok(())
}

/// State of this projection, separate from ordinary space replication.
#[derive(Default, Clone, Copy, Debug, Eq, PartialEq)]
pub struct Status {
    /// Local commands awaiting a durable receipt. Includes rejected edits.
    pub pending: usize,
    /// Rejected drafts and rows needing an explicit audience.
    pub conflicts: usize,
    /// Accepted edits whose key delivery is still outstanding.
    pub deliveries: usize,
    /// Rows withheld while waiting for the publisher to deliver access.
    pub preparing: usize,
    /// Last applied feed or publisher position.
    pub cut: u64,
    /// False while a snapshot is incomplete, suspended, or awaiting validation.
    pub ready: bool,
    /// A complete reader view covered by a signed checkpoint.
    pub verified: bool,
}

/// An explicit binding on a dedicated local database. Use one handle per file.
/// External connections bypass capture and are outside this contract.
/// The local store contains plaintext. Protect it as application data.
pub struct Binding {
    engine: Engine,
    identity: Hash32,
    session: RefId,
    tables: Tables,
    policy: RefId,
    publisher: bool,
    subscription: Option<Subscription>,
    validated: bool,
}

enum Setup<'a> {
    Publish(&'a Plan),
    Replica(Access),
    Reader(&'a [SpaceId]),
}

impl Binding {
    /// Bind the initial publisher. Consent must match the exact inventory, the
    /// approved policy must have no public fields, and the library must be empty.
    /// Uploads begin only on [Self::flush].
    pub fn publisher(conn: Connection, lib: &Library, policy: RefId, plan: Plan) -> Result<Self> {
        let declaration = lib.policy(policy).ok_or(Error::Stale)?;
        if lib.enrollment().map(|e| e.migration) != Some(plan.digest())
            || declaration.access != plan.access
            || !declaration.fields.is_empty()
        {
            return Err(Error::Policy(
                "The selected rows and disclosure differ from the approved migration",
            ));
        }
        if lib.rows(policy)?.next().transpose()?.is_some() {
            return Err(Error::AlreadyInitialized);
        }
        Self::install(
            conn,
            lib,
            policy,
            plan.tables.clone(),
            Setup::Publish(&plan),
        )
    }

    /// Open another publisher on a verified owner device in the same scope.
    /// Its empty local tables receive fresh primary keys for the existing
    /// aliases. No new migration, audience decision or upload is performed.
    pub fn replica(conn: Connection, lib: &Library, policy: RefId, tables: Tables) -> Result<Self> {
        let declaration = lib.policy(policy).ok_or(Error::Stale)?;
        if lib.enrollment().is_none() || !declaration.fields.is_empty() {
            return Err(Error::Policy("The approved policy is unavailable"));
        }
        Self::install(
            conn,
            lib,
            policy,
            tables,
            Setup::Replica(declaration.access),
        )
    }

    /// Bind an empty local projection for a reader or an album writer.
    /// Supply the declaration from the same trusted invitation as the scope.
    /// This filtered feed contains granting paths only. Index-only policies
    /// can be projected on the owner's devices using [Self::replica].
    /// The explicit list defines the minimum audiences required for verified
    /// coverage. An empty list always yields provisional results.
    pub fn reader(
        conn: Connection,
        lib: &Library,
        declaration: &fsync_client::references::Policy,
        tables: Tables,
        expected: &[SpaceId],
    ) -> Result<Self> {
        if declaration.access != Access::ReadCurrent
            || !declaration.fields.is_empty()
            || lib.policy(declaration.id).is_some_and(|p| p != declaration)
        {
            return Err(Error::Policy(
                "A shared view requires a current-access relation with private link fields",
            ));
        }
        Self::install(conn, lib, declaration.id, tables, Setup::Reader(expected))
    }

    fn install(
        conn: Connection,
        lib: &Library,
        policy: RefId,
        tables: Tables,
        setup: Setup<'_>,
    ) -> Result<Self> {
        let (plan, expected, publisher, access) = match setup {
            Setup::Publish(p) => (Some(p), &[][..], true, p.access()),
            Setup::Replica(a) => (None, &[][..], true, a),
            Setup::Reader(e) => (None, e, false, Access::ReadCurrent),
        };
        if policy.is_zero() || expected.iter().any(|id| id.is_zero()) {
            return Err(Error::InvalidChange);
        }
        capture::clean(&conn)?;
        let engine = Engine::references(conn)?;
        let identity = lib.projection_id()?;
        let session = random_id()?;
        let config = serde_json::to_string(&tables).map_err(|_| Error::SchemaMismatch)?;
        let binding = Self {
            engine,
            identity,
            session,
            tables,
            policy,
            publisher,
            subscription: None,
            validated: true,
        };
        let tables = &binding.tables;
        let tx = binding.engine.conn.unchecked_transaction()?;
        unbound(&tx)?;
        if let Some(plan) = plan {
            plan.recheck(&tx)?;
        } else {
            tables.validate(&tx)?;
            tables.empty(&tx)?;
        }
        tx.execute_batch(capture::INSTALL)?;
        tx.execute("INSERT INTO __fsync_ref_state(singleton,device,policy,tables,publisher,access,session,ready)
            VALUES(1,?1,?2,?3,?4,?5,?6,?4)",params![identity.as_ref(),policy.as_ref(),config,publisher,access as u8,session.as_ref()])?;
        for audience in expected {
            tx.execute(
                "INSERT INTO __fsync_ref_expected VALUES(?1)",
                [audience.as_ref()],
            )?;
        }
        if let Some(plan) = plan {
            capture::seed(&tx, plan)?;
        }
        if publisher && plan.is_none() {
            binding.project(lib, lib.rows(policy)?)?;
            tx.execute("UPDATE __fsync_ref_state SET position=?1", [lib.position()])?;
        }
        capture::install(&tx, tables)?;
        tx.commit()?;
        Ok(binding)
    }

    /// Restore the binding on the same device. Reopening supersedes any
    /// previous handle. A reader calls [Self::follow] or [Self::replay] before
    /// reading again. A publisher can work offline after [Library::open_local].
    pub fn resume(conn: Connection, lib: &Library) -> Result<Self> {
        capture::clean(&conn)?;
        let engine = Engine::references(conn)?;
        let identity = lib.projection_id()?;
        let session = random_id()?;
        let tx = engine.conn.unchecked_transaction()?;
        capture::verify_format(&tx)?;
        let (policy,config,publisher,access)=tx.query_row(
            "SELECT policy,tables,publisher,access FROM __fsync_ref_state WHERE singleton=1 AND applying=0 AND device=?1",
            [identity.as_ref()],|r|Ok((RefId(r.get(0)?),r.get::<_,String>(1)?,r.get::<_,bool>(2)?,r.get::<_,u8>(3)?))
        ).optional()?.ok_or(Error::SchemaMismatch)?;
        let tables: Tables = serde_json::from_str(&config).map_err(|_| Error::SchemaMismatch)?;
        tables.validate(&tx)?;
        if publisher
            && lib
                .policy(policy)
                .is_none_or(|p| p.access as u8 != access || !p.fields.is_empty())
        {
            return Err(Error::Policy("The approved policy is unavailable"));
        }
        tx.execute(
            "UPDATE __fsync_ref_state SET session=?1",
            [session.as_ref()],
        )?;
        capture::install(&tx, &tables)?;
        tx.commit()?;
        Ok(Self {
            engine,
            identity,
            session,
            tables,
            policy,
            publisher,
            subscription: None,
            validated: publisher,
        })
    }

    fn check(&self, lib: &Library) -> Result<()> {
        if lib.projection_id()? != self.identity {
            return Err(Error::SchemaMismatch);
        }
        self.live().map(|_| ())
    }

    fn live(&self) -> Result<bool> {
        self.engine
            .conn
            .query_row(
                "SELECT ready FROM __fsync_ref_state WHERE session=?1 AND applying=0",
                [self.session.as_ref()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(Error::Stale)
    }

    fn ready(&self) -> Result<()> {
        if !self.validated || !self.live()? {
            return Err(Error::Policy(
                "Finish or revalidate the current shared view before using it",
            ));
        }
        Ok(())
    }

    /// How far the projection has advanced and how much work remains.
    pub fn status(&self) -> Result<Status> {
        self.engine.conn.query_row(
            "SELECT (SELECT count(*) FROM __fsync_ref_queue),coalesce(prior_cut,position),ready,verified,(SELECT count(*) FROM __fsync_ref_preparing), (SELECT count(*) FROM __fsync_ref_delivery), (SELECT count(*) FROM __fsync_ref_queue WHERE conflict<>0) FROM __fsync_ref_state WHERE session=?1",
            [self.session.as_ref()],|r|{
                let ready=self.validated && r.get(2)?;
                let pending=r.get(0)?;
                let preparing=if ready {r.get(4)?}else{0};
                Ok(Status{pending,preparing,deliveries:r.get(5)?,conflicts:r.get(6)?,cut:r.get(1)?,ready,verified:ready&&pending==0&&preparing==0&&r.get(3)?})
            }).optional()?.ok_or(Error::Stale)
    }

    /// Read local application tables. The internal queue is never SQL-visible.
    pub fn query(&self, sql: &str, params: impl Params) -> Result<Query> {
        let tx = self.engine.conn.unchecked_transaction()?;
        self.ready()?;
        let result = self.engine.one(sql, params, true)?;
        tx.commit()?;
        Ok(result)
    }

    /// Commit local SQL and the resulting drafts together. No network I/O.
    pub fn transaction<T>(&mut self, job: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let tx = self.engine.conn.unchecked_transaction()?;
        self.ready()?;
        let start = tx.query_row(
            "SELECT coalesce(max(seq),0) FROM __fsync_ref_queue",
            [],
            |r| r.get::<_, u64>(0),
        )?;
        let result = job(&Transaction { db: &self.engine })?;
        if tx.is_autocommit() {
            return Err(Error::Constraint("Transaction was rolled back".into()));
        }
        publish::validate(&tx, start)?;
        tx.commit()?;
        Ok(result)
    }

    /// Approve the space for a new, locally inserted album before publication.
    /// Once approved this binding cannot be silently moved to another audience.
    pub fn bind_audience(&mut self, album: &[u8], space: SpaceId) -> Result<()> {
        if !self.publisher {
            return Err(OWNER_ONLY);
        }
        checked_id(album)?;
        if space.is_zero() {
            return Err(Error::InvalidChange);
        }
        let tx = self.engine.conn.unchecked_transaction()?;
        self.ready()?;
        let n = tx.execute(
            "UPDATE __fsync_ref_queue SET audience=?1,conflict=0 WHERE kind=2 AND action=1 AND album=?2
            AND operation IS NULL AND audience IS NULL",
            params![space.as_ref(), album],
        )?;
        if n != 1 {
            return Err(Error::Stale);
        }
        tx.commit()?;
        Ok(())
    }

    /// Resolve the current public alias of an authorized asset without
    /// deriving it from the local primary key.
    pub fn object(&self, asset: &[u8]) -> Result<Endpoint> {
        self.ready()?;
        Ok(projection::endpoint(&self.engine.conn, 1, asset)?.0)
    }

    /// Select committed links for a local album ID and the bound declaration.
    /// Readers need a complete, verified view. This checks the server index
    /// against the library journal or reader checkpoint. For pending drafts
    /// and immediate offline results, use local SQL instead.
    pub fn links_in<'a>(&'a self, lib: &'a Library, album: &[u8]) -> Result<LinkQuery<'a>> {
        self.check(lib)?;
        let collection = self.collection(album)?;
        Ok(if self.publisher {
            lib.links_in(&collection, self.policy)
        } else {
            self.subscription
                .as_ref()
                .ok_or(Error::Stale)?
                .links_in(lib, &collection, self.policy)
        })
    }

    /// Album and asset IDs of links whose signed attributes this adapter
    /// cannot read. Their position and caption are NULL in the local table.
    /// Supply a caption to replace foreign attributes, or delete the row.
    /// Moving the row alone cannot overwrite another app's caption format.
    pub fn invalid_links(&self, lib: &Library) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.check(lib)?;
        self.ready()?;
        let mut bad = Vec::new();
        let mut inspect = |row: Row<'_>| {
            if let Row::Link {
                key,
                attributes,
                malformed,
                ..
            } = row
                && (malformed || attributes.is_some_and(|b| payload::read_link(&b).is_err()))
            {
                bad.push(key.id);
            }
        };
        if self.publisher {
            for row in lib.rows(self.policy)? {
                inspect(row?);
            }
        } else {
            let sub = self.subscription.as_ref().ok_or(Error::Stale)?;
            let catalog = sub.catalog().ok_or(Error::Stale)?;
            catalog.rows(self.policy).for_each(inspect);
        }
        let mut find = self
            .engine
            .conn
            .prepare_cached("SELECT album,asset FROM __fsync_ref_links WHERE token=?1")?;
        let mut found = Vec::new();
        for id in bad {
            // An endpoint may still be waiting for its own key.
            found.extend(
                find.query_row([id.as_ref()], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?,
            );
        }
        Ok(found)
    }

    /// Resolve an authorized collection's alias and incarnation.
    pub fn collection(&self, album: &[u8]) -> Result<Endpoint> {
        self.ready()?;
        Ok(projection::endpoint(&self.engine.conn, 2, album)?.0)
    }
}
