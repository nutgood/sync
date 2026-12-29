//! Collaborative rich text and structured documents (§§6.6–6.8, 8.4, 13).
//!
//! ```no_run
//! # use fsync_client::{Error, Space, document::Edit};
//! # async fn example(space: &Space) -> Result<(), Error> {
//! let doc = space.doc("/notes/plan").await?;
//! let base = doc.read().await?;
//! let edits = [Edit::Splice { at: 0, delete: 0, insert: "Hello 🌍".into() }];
//! let next = doc.edit_at(&base.frontier, &edits).await?;
//! doc.tag("first draft").await?;
//! let saved = doc.at_tag("first draft").await?;
//! # Ok(()) }
//! ```

pub(crate) mod fold;
pub(crate) mod history;
mod pending;
mod text;

/// Maximum UTF-8 body size for plain text editing. Rich attributes and fields
/// also count against the engine’s total visible-state limit.
pub const MAX_TEXT_BYTES: usize = fsync_document::MAX_VISIBLE;
pub(crate) mod snapshot;
mod tags;

#[cfg(test)]
pub(crate) mod verification_tests;

use std::rc::Rc;

use fsync_document::Replica;
pub use fsync_document::{Content, Edit, Frontier, Run, Style};
use fsync_tree::{NodeRecord, TreeOp, TreeState, kind};

use crate::inner::{Inner, SpaceCell, SpaceState};
use crate::objects::Stage;
use crate::tree::{ClientPages, ProvTree, terr};
use crate::{DeviceId, Error, LinkSpace, Node, NodeId, Space, objects, tree};
pub(crate) use pending::{
    can_sign, export_draft, has_draft, is_snapshot, is_tag, reapply, snapshot_allowed,
};

pub(crate) const CONFLICT: &str = "document_conflict";

/// A stable document handle, addressed by space and node ID even after a rename.
#[derive(Clone, Debug)]
pub struct Document(Node);

impl Space {
    /// Open an existing Loro document or create it, including missing folders.
    /// Existing documents can be opened by readers. Paths can cross known mounts.
    pub async fn doc(&self, path: &str) -> Result<Document, Error> {
        if let Some(node) = self.node(path).await? {
            return node.document().await;
        }
        let comps = tree::parse_path(path)?;
        let (space, rest) = self.route(&comps).await?;
        let (name, parents) = rest.split_last().ok_or(Error::NotFound)?;
        let id = space
            .staged(format!("Create document {name}"), async |_, _, stage| {
                let dirs: Vec<_> = parents.iter().map(String::as_str).collect();
                let folder = stage.folders(&dirs).await?;
                create(stage, folder, name, true).await
            })
            .await?;
        Ok(Document(space.node_handle(id)))
    }
}

impl Node {
    /// Create an empty document directly below this live folder.
    pub async fn create_document(&self, name: &str) -> Result<Document, Error> {
        let id = self
            .space
            .staged(format!("Create document {name}"), async |_, _, stage| {
                create(stage, self.id, name, false).await
            })
            .await?;
        Ok(Document(self.space.node_handle(id)))
    }

    /// Open this node as a live collaborative document.
    pub async fn document(&self) -> Result<Document, Error> {
        let cell = self.space.cell()?;
        cell.check_not_faulted()?;
        let prov = tree::prov(&self.space.inner, &cell).await?;
        live(&prov.state, self.id).await?;
        Ok(Document(self.clone()))
    }
}

impl LinkSpace {
    /// Open a document in this read-only link. Writes require an account with
    /// write access, which an anonymous link does not have.
    pub async fn document(&self, node: NodeId) -> Result<Document, Error> {
        self.space.node_handle(node).document().await
    }
}

async fn create(
    stage: &mut Stage,
    parent: NodeId,
    name: &str,
    open_existing: bool,
) -> Result<NodeId, Error> {
    if !fsync_tree::keys::valid_name(name) {
        return Err(Error::InvalidArgument("Invalid document name.".into()));
    }
    if stage.state.path(parent).await.map_err(terr)?.is_none() {
        return Err(Error::NotFound);
    }
    if stage
        .record(parent)
        .await?
        .is_none_or(|r| r.kind != kind::FOLDER)
    {
        return Err(Error::InvalidArgument(
            "Choose a folder for the document.".into(),
        ));
    }
    if let Some(id) = stage.state.lookup(parent, name).await.map_err(terr)? {
        if open_existing {
            live(&stage.state, id).await?;
            return Ok(id);
        }
        return Err(Error::InvalidArgument(
            "This name is already in use.".into(),
        ));
    }
    let node = objects::new_node_id()?;
    stage
        .tree(TreeOp::Create {
            node,
            parent,
            name: name.into(),
            kind: kind::DOCUMENT,
        })
        .await?;
    live(&stage.state, node).await?;
    Ok(node)
}

async fn live(state: &TreeState<ClientPages>, id: NodeId) -> Result<NodeRecord, Error> {
    let r = state
        .record(id)
        .await
        .map_err(terr)?
        .ok_or(Error::NotFound)?;
    if r.kind != kind::DOCUMENT {
        return Err(Error::InvalidArgument(
            "This node is not a collaborative document.".into(),
        ));
    }
    if state.path(id).await.map_err(terr)?.is_none() {
        return Err(Error::NotFound);
    }
    Ok(r)
}

pub(crate) fn revision(record: &NodeRecord) -> [u8; 32] {
    record
        .doc
        .as_ref()
        .map_or_else(|| Replica::default().state_hash(), |doc| doc.state)
}

fn engine(err: fsync_document::Error) -> Error {
    use fsync_document::Error as E;
    match err {
        E::Rng => Error::Rng,
        E::History => Error::InvalidArgument(
            "This document revision is unavailable. Reopen the document.".into(),
        ),
        E::Limit => Error::InvalidArgument("This document or edit has reached a size or history limit. Copy the content into a new document to keep editing.".into()),
        E::Memory => Error::DocumentMemory,
        E::Engine => Error::DocumentEngine,
        _ => Error::InvalidArgument(err.to_string()),
    }
}

#[cfg(test)]
thread_local! {
    /// Updates which the engine rules of a simulated build reject.
    static REJECTED: std::cell::RefCell<Vec<Vec<u8>>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Judge these updates by the rules of another build, until cleared.
#[cfg(test)]
pub(crate) fn test_reject(updates: Vec<Vec<u8>>) {
    REJECTED.with(|r| *r.borrow_mut() = updates);
}

/// The verdict on one signed update.
fn judge(replica: &Replica, author: DeviceId, update: &[u8]) -> Result<Option<Replica>, Error> {
    #[cfg(test)]
    if REJECTED.with(|r| r.borrow().iter().any(|u| u == update)) {
        return Ok(None);
    }
    verdict(replica.apply(author, update))
}

/// `None` is a verdict every device reaches for this input. A failure of this
/// device alone is an error instead, so that verification stops and retries
/// rather than committing a different tree from its peers.
fn verdict<T>(result: Result<T, fsync_document::Error>) -> Result<Option<T>, Error> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.is_local() => Err(engine(e)),
        Err(_) => Ok(None),
    }
}

// Each read or edit pairs one verified snapshot with the same space's durable
// outbox under the space mutex. The provisional tree's opaque doc digest is
// never used to authenticate a verified engine snapshot.
struct Current {
    prov: Rc<ProvTree>,
    record: NodeRecord,
    replica: Replica,
    // Present only between a signed history break and its first log batch.
    transition: Option<(Replica, Frontier)>,
}

impl Document {
    /// The corresponding node for renames, moves, metadata and sharing.
    pub fn node(&self) -> &Node {
        &self.0
    }

    async fn current(&self, cell: &SpaceCell, st: &mut SpaceState) -> Result<Current, Error> {
        cell.check_not_faulted()?;
        let inner: &Inner = &self.0.space.inner;
        let prov = tree::prov_locked(inner, cell, st).await?;
        let record = live(&prov.state, self.0.id).await?;
        let verified = &st.tree.as_ref().ok_or(Error::KeyUnavailable)?.state;
        let mut replica = snapshot::load(inner, cell, verified, self.0.id).await?;
        let transition = if let Some(cut) = history::at_tip(cell) {
            let next = cut.copy(self.0.id, &replica)?;
            let prior = std::mem::replace(&mut replica, next);
            Some((prior, replica.content().frontier.clone()))
        } else {
            None
        };
        pending::replay(inner, cell, self.0.id, &mut replica).await?;
        Ok(Current {
            prov,
            record,
            replica,
            transition,
        })
    }

    /// Read rich text runs, the string map and ordered list. This includes
    /// queued edits and loads any missing verified snapshot on demand.
    pub async fn read(&self) -> Result<Content, Error> {
        let cell = self.0.space.cell()?;
        let mut st = cell.state.lock().await;
        let current = self.current(&cell, &mut st).await?;
        Ok(current.replica.content().clone())
    }

    /// Read content and the directory's opaque change token from the same
    /// snapshot. No remote edit can land between those two observations.
    pub async fn read_revision(&self) -> Result<([u8; 32], Content), Error> {
        let cell = self.0.space.cell()?;
        let mut st = cell.state.lock().await;
        let current = self.current(&cell, &mut st).await?;
        Ok((revision(&current.record), current.replica.content().clone()))
    }

    /// Copy the current text, formatting, fields and list into a new
    /// document with independent history. Nothing in the target is created
    /// until both the revision and the requested confidentiality match.
    pub async fn copy_to(
        &self,
        expected: [u8; 32],
        folder: &Node,
        name: &str,
        destination: crate::Confidentiality,
    ) -> Result<Document, Error> {
        use fsync_proto::{
            codec::Bytes,
            op::{OpPlain, PayloadBody},
        };
        let space = folder.space().require_confidentiality(destination)?;
        let replica = {
            let cell = self.0.space.cell()?;
            let mut st = cell.state.lock().await;
            let current = self.current(&cell, &mut st).await?;
            if revision(&current.record) != expected {
                return Err(crate::stale_write());
            }
            current.replica
        };
        // Never hold two different spaces' locks. The fresh insertions and
        // the create operation publish as one outbox entry.
        let id = space
            .staged(format!("Copy document {name}"), async |_, _, stage| {
                let node = create(stage, folder.id, name, false).await?;
                let (_, updates) = replica.fresh_copy(stage.device, None).map_err(engine)?;
                for update in updates {
                    stage
                        .push(objects::plain_op(
                            &OpPlain::Doc,
                            &PayloadBody::Doc(Bytes(update)),
                            Some(node),
                        ))
                        .await?;
                }
                Ok(node)
            })
            .await?;
        Ok(Document(space.node_handle(id)))
    }

    /// Recover the exact revision an external editor originally received.
    /// A stale or unrelated frontier fails rather than selecting a newer base.
    pub async fn read_at(&self, frontier: &Frontier) -> Result<Content, Error> {
        let cell = self.0.space.cell()?;
        let mut st = cell.state.lock().await;
        let current = self.current(&cell, &mut st).await?;
        if &current.replica.content().frontier == frontier {
            return Ok(current.replica.content().clone());
        }
        if let Some((old, _)) = &current.transition
            && &old.content().frontier == frontier
        {
            return Ok(old.content().clone());
        }
        current.replica.version(frontier).map_err(|err| match err {
            fsync_document::Error::History => Error::VersionGone,
            other => engine(other),
        })
    }

    /// Apply one group of edits to the latest locally visible revision.
    pub async fn edit(&self, edits: &[Edit]) -> Result<Frontier, Error> {
        self.apply(None, edits, None).await
    }

    /// Interpret positions in the editor's base revision. The returned vector
    /// is the base plus this edit, so queued keystrokes can use it immediately.
    /// Call `read` to see the merged result, including intervening remote edits.
    pub async fn edit_at(&self, base: &Frontier, edits: &[Edit]) -> Result<Frontier, Error> {
        self.apply(Some(base), edits, None).await
    }

    /// Append a new change restoring the visible content of a named version.
    /// Existing tags and history remain available.
    pub async fn restore(&self, name: &str) -> Result<Frontier, Error> {
        self.apply(None, &[], Some(name)).await
    }

    async fn apply(
        &self,
        base: Option<&Frontier>,
        edits: &[Edit],
        restore: Option<&str>,
    ) -> Result<Frontier, Error> {
        let cell = self.0.space.check_writable()?;
        let inner = &self.0.space.inner;
        let mut st = cell.state.lock().await;
        history::require_anchor(&cell)?;
        let current = self.current(&cell, &mut st).await?;
        let now = current.replica.content();
        // An open editor may still name the exact pre-cut tip. Only this
        // revision is position-equivalent to the fresh copy. Never map an
        // older or concurrent revision heuristically.
        let base = match (&current.transition, base) {
            (Some((prior, fresh)), Some(base)) if base == &prior.content().frontier => Some(fresh),
            _ => base,
        };
        let replacement;
        let edits = if let Some(tag) = restore {
            let saved = tags::version(inner, &cell, self.0.id, &current, tag).await?;
            replacement = replace(now, &saved);
            &replacement
        } else {
            edits
        };
        let mut cursor = base.unwrap_or(&now.frontier).clone();
        let device = inner.ready_identity()?.device_id();
        let peer = pending::peer(inner, cell.id, self.0.id, device).await?;
        let Some(change) = current
            .replica
            .edit(device, peer, base, edits)
            .map_err(engine)?
        else {
            return Ok(cursor);
        };
        let source = pending::Source {
            hash: current.replica.version_hash(&cursor).map_err(engine)?,
            base: cursor.clone(),
            peer: change.peer.id,
            edits: edits.to_vec(),
        };
        cursor.insert(change.peer.id, change.peer.next);
        let name = current.record.name.as_deref().unwrap_or("Document");
        pending::enqueue(inner, &cell, self.0.id, name, change, source).await?;
        Ok(cursor)
    }
}

// A restore is a new edit at the current frontier. It never rewinds counters
// or transports the historical operations into another document.
fn replace(now: &Content, saved: &Content) -> Vec<Edit> {
    let mut edits = Vec::new();
    if !now.runs.is_empty() {
        edits.push(Edit::Splice {
            at: 0,
            delete: now.text().chars().count(),
            insert: String::new(),
        });
    }
    for key in now
        .fields
        .keys()
        .filter(|key| !saved.fields.contains_key(*key))
    {
        edits.push(Edit::Field {
            key: key.clone(),
            value: None,
        });
    }
    for at in (0..now.items.len()).rev() {
        edits.push(Edit::DeleteItem { at });
    }
    edits.extend(saved.copy_edits());
    edits
}
