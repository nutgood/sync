//! ID-based file manager operations. Keep a single provisional snapshot while
//! paging, even if a sync tick commits another batch between two calls.
use std::collections::HashSet;
use std::rc::Rc;

use fsync_tree::{NodeRecord, ROOT, TreeOp, kind};

use crate::tree::{ProvTree, terr};
use crate::{
    Error, LinkSpace, MetaValue, Node, NodeId, NodeKind, PutOptions, PutSource, ReadStream,
    SPACE_NAME_FIELD, Space, SpaceId, VersionId, check_name, objects, tree,
};

/// Metadata for browsing and building local views. Never includes key material.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeInfo {
    /// Stable ID in this space.
    pub id: NodeId,
    /// Absent at the root.
    pub parent: Option<NodeId>,
    /// Display name. The root gets the space name.
    pub name: String,
    /// A mount's target is in `mount`.
    pub kind: NodeKind,
    /// Directly deleted (a child of a deleted folder can still be live).
    pub deleted: bool,
    /// No longer in this space after promotion or a move.
    pub moved_out: bool,
    /// Mounted child space, if any.
    pub mount: Option<SpaceId>,
    /// Active version's plaintext length.
    pub size: Option<u64>,
    /// ID of the displayed head. Use it to bind an edit to what the user read.
    pub version: Option<VersionId>,
    /// Opaque change token for a collaborative document. This includes
    /// provisional edits. It is independent of the binary file version DAG.
    pub document_revision: Option<[u8; 32]>,
    /// Active version's modification time.
    pub mtime_ms: Option<i64>,
    /// Active version's declared type. Untrusted.
    pub media_type: Option<String>,
    /// More than one live version.
    pub conflict: bool,
    /// Application metadata, including only fields the app can decode.
    pub meta: std::collections::BTreeMap<String, MetaValue>,
}

impl NodeInfo {
    pub(crate) fn new(id: NodeId, mut r: NodeRecord) -> Self {
        if !crate::trash::discarded(&r) {
            r.meta.remove(crate::trash::FIELD);
        }
        let document_revision =
            (r.kind == fsync_tree::kind::DOCUMENT).then(|| crate::document::revision(&r));
        let winner = r.winner();
        let size = winner.and_then(|h| h.size);
        let version = winner.map(|h| VersionId(h.version_id));
        let mtime_ms = winner.and_then(|h| h.mtime);
        let media_type = winner.and_then(|h| h.media_type.clone());
        let conflict = r.in_conflict();
        let meta: std::collections::BTreeMap<_, _> = r
            .meta
            .into_iter()
            .filter_map(|(k, v)| Some((k, MetaValue::decode_bytes(&v)?)))
            .collect();
        let name = r
            .name
            .take()
            .unwrap_or_else(|| match meta.get(SPACE_NAME_FIELD) {
                Some(MetaValue::Text(name)) => name.clone(),
                _ => String::new(),
            });
        Self {
            id,
            parent: r.parent,
            name,
            kind: tree::node_kind(r.kind),
            deleted: r.deleted,
            moved_out: r.moved_to.is_some(),
            mount: r.mount,
            size,
            version,
            document_revision,
            mtime_ms,
            media_type,
            conflict,
            meta,
        }
    }
}

/// A read-only snapshot of the verified tree and local pending writes in a space.
/// A single folder lookup only fetches the paths and records it needs.
#[derive(Clone)]
pub struct Directory(Rc<ProvTree>, SpaceId);

impl Directory {
    /// Compare two immutable snapshots, including pending local edits.
    /// Useful for reusing a cached listing across independent client requests.
    pub async fn same_state(&self, other: &Self) -> Result<bool, Error> {
        Ok(self.1 == other.1
            && (Rc::ptr_eq(&self.0, &other.0)
                || self.0.state.state_hash().await.map_err(terr)?
                    == other.0.state.state_hash().await.map_err(terr)?))
    }

    /// The IDs whose records or listing keys may have changed between two
    /// snapshots, including pending writes. The IDs are sorted and unique.
    /// A folder move can affect the paths of children not in this list.
    ///
    /// Returns `None` if the snapshots belong to different spaces, have
    /// different base trees, include changes to other kinds of keys, or
    /// exceed `limit` distinct IDs. In those cases, rebuild the view.
    /// This scans the changes since the common base without fetching pages
    /// or following mounts. Some IDs may still have the same visible data.
    pub fn changed_node_ids(&self, earlier: &Self, limit: usize) -> Option<Vec<NodeId>> {
        use fsync_tree::keys::{self, Key};
        let a = &earlier.0.state;
        let b = &self.0.state;
        if self.1 != earlier.1 || a.reader().root().hash != b.reader().root().hash {
            return None;
        }
        if Rc::ptr_eq(&self.0, &earlier.0) {
            return Some(Vec::new());
        }
        // Merge the two ordered overlays. A key present only in the old
        // snapshot matters too, e.g. after rolling back a pending write.
        let mut old = a.overlay().0.iter().peekable();
        let mut new = b.overlay().0.iter().peekable();
        let mut ids = std::collections::BTreeSet::new();
        loop {
            let key = match (old.peek(), new.peek()) {
                (Some((k, _)), Some((l, _))) if k == l => {
                    let (key, before) = old.next()?;
                    if before == new.next()?.1 {
                        continue;
                    }
                    key
                }
                (Some((k, _)), Some((l, _))) if l < k => new.next()?.0,
                (Some(_), _) => old.next()?.0,
                (None, Some(_)) => new.next()?.0,
                (None, None) => break,
            };
            let id = match keys::parse(key).ok()? {
                Key::Node(id) | Key::Listing { id, .. } => id,
                Key::Journal(_) => return None,
            };
            ids.insert(id);
            if ids.len() > limit {
                return None;
            }
        }
        Some(ids.into_iter().collect())
    }

    /// Look up a node, including a trashed one.
    pub async fn entry(&self, id: NodeId) -> Result<NodeInfo, Error> {
        let r = self
            .0
            .state
            .record(id)
            .await
            .map_err(terr)?
            .ok_or(Error::NotFound)?;
        Ok(NodeInfo::new(id, r))
    }

    /// Read a folder in name/ID order. Pass the last entry's name and ID to continue.
    pub async fn children(
        &self,
        parent: NodeId,
        after: Option<(&str, NodeId)>,
        limit: usize,
    ) -> Result<Vec<NodeInfo>, Error> {
        let state = &self.0.state;
        let folder = self.entry(parent).await?;
        if folder.kind != NodeKind::Folder || folder.deleted || folder.moved_out {
            return Err(Error::InvalidArgument("not a live folder".into()));
        }
        let mut out = Vec::new();
        tree::visit_children(state, parent, after, limit, |_, id, record| {
            out.push(NodeInfo::new(id, record));
        })
        .await?;
        Ok(out)
    }

    /// Page the node map to build a local view (spec 9.2). Includes trash and moved
    /// nodes. Never traverses mounts. Pass the last returned ID to continue.
    pub async fn records(
        &self,
        after: Option<NodeId>,
        limit: usize,
    ) -> Result<Vec<NodeInfo>, Error> {
        Ok(self
            .0
            .state
            .records(after, limit)
            .await
            .map_err(terr)?
            .into_iter()
            .map(|(id, r)| NodeInfo::new(id, r))
            .collect())
    }

    /// Entries available for restore or permanent removal in this space.
    /// A late write into a permanently removed folder can still be recovered.
    /// Never descend into another space or include already discarded entries.
    pub async fn trash_roots(&self) -> Result<Vec<NodeInfo>, Error> {
        let mut after = None;
        let mut trash = Vec::new();
        let mut removed = HashSet::new();
        loop {
            let rows = self.records(after, 512).await?;
            let done = rows.len() < 512;
            for row in rows {
                after = Some(row.id);
                if row.id == ROOT || row.moved_out {
                    continue;
                }
                if row.discarded() {
                    if row.kind == NodeKind::Folder {
                        removed.insert(row.id);
                    }
                } else if row.deleted {
                    trash.push(row);
                }
            }
            if done {
                break;
            }
        }
        // Scan the same immutable snapshot again only if parents are missing.
        // Retaining every live file here would make an empty Trash expensive.
        if !removed.is_empty() {
            let mut after = None;
            loop {
                let rows = self.records(after, 512).await?;
                let done = rows.len() < 512;
                for row in rows {
                    after = Some(row.id);
                    if !row.deleted
                        && !row.moved_out
                        && row.parent.is_some_and(|p| removed.contains(&p))
                    {
                        trash.push(row);
                    }
                }
                if done {
                    break;
                }
            }
        }
        Ok(trash)
    }
}

impl Space {
    /// A snapshot for paged browsing and local views.
    pub async fn directory(&self) -> Result<Directory, Error> {
        Ok(Directory(
            tree::prov(&self.inner, self.cell()?.as_ref()).await?,
            self.id(),
        ))
    }

    /// Move a selection to Trash only if the local tree, including pending
    /// edits and descendants of the selection, still matches the listing.
    /// Returns false without queuing anything if the caller needs to rescan.
    /// This is a local precondition. Other devices can still edit offline.
    pub async fn trash_if_current(
        &self,
        listing: &Directory,
        nodes: &[NodeId],
    ) -> Result<bool, Error> {
        if listing.1 != self.id() || nodes.is_empty() {
            return Err(Error::InvalidArgument(
                "expected a nonempty selection in this space".into(),
            ));
        }
        let expected = listing.0.state.state_hash().await.map_err(terr)?;
        self.staged(
            format!("move {} items to Trash", nodes.len()),
            async |_, _, st| {
                if st.state.state_hash().await.map_err(terr)? != expected {
                    return Ok(false);
                }
                for &node in nodes {
                    crate::versions::delete(st, node).await?;
                }
                Ok(true)
            },
        )
        .await
    }
}

impl LinkSpace {
    /// The shared space only. Links never inherit access to child spaces.
    pub async fn directory(&self) -> Result<Directory, Error> {
        self.space.directory().await
    }

    /// Stream a file by ID, without following a mount or resolving ambiguous names.
    pub async fn read_node(&self, id: NodeId) -> Result<ReadStream, Error> {
        Ok(self.visible_file(id).await?.read(None))
    }

    /// Seek within a linked file. A version is a precondition on its current
    /// contents and cannot be used to retrieve an older revision.
    pub async fn read_node_range(
        &self,
        id: NodeId,
        version: VersionId,
        range: (u64, u64),
    ) -> Result<ReadStream, Error> {
        Ok(self
            .visible_file(id)
            .await?
            .read_current_range(version, range))
    }

    async fn visible_file(&self, id: NodeId) -> Result<Node, Error> {
        let n = self.space.node_by_id(id).await?.ok_or(Error::NotFound)?;
        if n.kind().await? != (NodeKind::File, false) || n.path().await?.is_none() {
            return Err(Error::NotFound);
        }
        Ok(n)
    }
}

pub(crate) async fn check_target(
    st: &objects::Stage,
    parent: NodeId,
    name: &str,
    except: Option<NodeId>,
) -> Result<(), Error> {
    check_name(name)?;
    let r = st.record(parent).await?.ok_or(Error::NotFound)?;
    if r.kind != kind::FOLDER || st.state.path(parent).await.map_err(terr)?.is_none() {
        return Err(Error::InvalidArgument(
            "destination is not a live folder".into(),
        ));
    }
    if let Some(id) = st.state.lookup(parent, name).await.map_err(terr)?
        && Some(id) != except
    {
        return Err(Error::InvalidArgument(Error::NAME_COLLISION.into()));
    }
    Ok(())
}

impl Node {
    /// Restore a trashed item, returning true if a hidden ancestor required
    /// moving it to this space's root. A name collision leaves it in Trash.
    pub async fn restore_from_trash(&self) -> Result<bool, Error> {
        self.restore_named(None).await
    }

    /// Restore with a new name in the same staged write as the content. A
    /// collision at the final destination leaves both existing items alone.
    pub async fn restore_from_trash_as(&self, name: &str) -> Result<bool, Error> {
        self.restore_named(Some(name)).await
    }

    async fn restore_named(&self, name: Option<&str>) -> Result<bool, Error> {
        self.space
            .staged("undelete".into(), async |inner, _, st| {
                crate::versions::restore_from_trash(inner, st, self.id, name).await
            })
            .await
    }

    /// Creates a child folder. Refuses a local name collision instead of silently
    /// opening another folder or resolving the name through a mount.
    pub async fn create_folder(&self, name: &str) -> Result<Node, Error> {
        let parent = self.id;
        let node = objects::new_node_id()?;
        self.space
            .staged(format!("new folder {name}"), async |_, _, st| {
                check_target(st, parent, name, None).await?;
                st.tree(TreeOp::Create {
                    node,
                    parent,
                    name: name.to_owned(),
                    kind: kind::FOLDER,
                })
                .await
            })
            .await?;
        Ok(self.space.node_handle(node))
    }

    /// Creates a new file under this folder by ID. Use [`Node::write`] to
    /// explicitly replace an existing file. Check again after reading the stream.
    pub async fn create_file(
        &self,
        name: &str,
        data: PutSource,
        opts: PutOptions,
    ) -> Result<Node, Error> {
        self.create_file_inner(name, data, opts, false)
            .await
            .map(|(node, _)| node)
    }

    /// Like [`Node::create_file`], requesting early upload even for short
    /// or unknown-length inputs. If the read fails or its name
    /// is taken, no version is published. Unreferenced staged chunks are
    /// reclaimed by the server. Local writes never wait for the upload.
    pub async fn create_file_streaming(
        &self,
        name: &str,
        data: PutSource,
        opts: PutOptions,
    ) -> Result<Node, Error> {
        self.create_file_streaming_with_version(name, data, opts)
            .await
            .map(|(node, _)| node)
    }

    /// Stream a new file and also return the version committed by this call.
    /// A mirror must associate the source bytes with this version, even if a
    /// second device edits the new file before the next directory lookup.
    pub async fn create_file_streaming_with_version(
        &self,
        name: &str,
        data: PutSource,
        opts: PutOptions,
    ) -> Result<(Node, VersionId), Error> {
        self.create_file_inner(name, data, opts, true).await
    }

    async fn create_file_inner(
        &self,
        name: &str,
        data: PutSource,
        opts: PutOptions,
        stream: bool,
    ) -> Result<(Node, VersionId), Error> {
        let node = objects::new_node_id()?;
        let versions = self
            .create_with_ids(vec![(node, name.to_owned(), data, opts)], stream)
            .await?;
        Ok((self.space.node_handle(node), versions[0]))
    }

    /// Create several new files in this folder as a single local transaction.
    /// Returns the handles in input order. A name collision or unreadable file
    /// leaves the whole selection uncommitted. No existing item is replaced.
    pub async fn create_files(
        &self,
        files: Vec<(String, PutSource, PutOptions)>,
    ) -> Result<Vec<Node>, Error> {
        Ok(self
            .create_files_with_versions(files)
            .await?
            .into_iter()
            .map(|(node, _)| node)
            .collect())
    }

    /// Like [`Self::create_files`], also return the exact version staged
    /// for each input. A mirror can record it even if another writer has
    /// already replaced the file by the time it observes the directory.
    pub async fn create_files_with_versions(
        &self,
        files: Vec<(String, PutSource, PutOptions)>,
    ) -> Result<Vec<(Node, VersionId)>, Error> {
        let mut nodes = Vec::with_capacity(files.len());
        let mut inputs = Vec::with_capacity(files.len());
        for (name, data, opts) in files {
            let node = objects::new_node_id()?;
            nodes.push(self.space.node_handle(node));
            inputs.push((node, name, data, opts));
        }
        let versions = self.create_with_ids(inputs, false).await?;
        Ok(nodes.into_iter().zip(versions).collect())
    }

    async fn create_with_ids(
        &self,
        files: Vec<(NodeId, String, PutSource, PutOptions)>,
        stream: bool,
    ) -> Result<Vec<VersionId>, Error> {
        let label = match files.as_slice() {
            [] => return Ok(vec![]),
            [(_, name, _, _)] => format!("upload {name}"),
            _ => format!("upload {} files", files.len()),
        };
        let parent = self.id;
        let cell = self.space.check_writable()?;
        {
            let prov = self.prov().await?;
            let mut seen = HashSet::new();
            for (_, name, _, _) in &files {
                check_name(name)?;
                if (files.len() > 1 && !seen.insert(name))
                    || prov
                        .state
                        .lookup(parent, name)
                        .await
                        .map_err(terr)?
                        .is_some()
                {
                    return Err(Error::InvalidArgument(Error::NAME_COLLISION.into()));
                }
            }
        }
        // Host reads may block. Keep them outside the space mutex and
        // recheck every target against the latest tree once we have it.
        let mut ready = Vec::with_capacity(files.len());
        let mut tails = (files.len() > 1).then(objects::PendingTails::default);
        for (node, name, data, opts) in files {
            let data = objects::prechunk(
                &self.space.inner,
                &cell,
                data,
                &opts,
                if stream {
                    objects::Destination::Stream(node)
                } else {
                    objects::Destination::Node(node)
                },
                tails.as_mut(),
            )
            .await?;
            ready.push((node, name, data, opts));
        }
        if let Some(mut tails) = tails {
            tails.flush(&self.space.inner).await?;
        }
        self.space
            .staged(label, async move |inner, c, st| {
                let mut versions = Vec::with_capacity(ready.len());
                for (node, name, data, opts) in ready {
                    check_target(st, parent, &name, None).await?;
                    st.tree(TreeOp::Create {
                        node,
                        parent,
                        name: name.clone(),
                        kind: kind::FILE,
                    })
                    .await?;
                    versions.push(st.write_version(inner, c, node, &name, data, opts).await?);
                }
                Ok(versions)
            })
            .await
    }

    /// Move and/or rename by ID in this space. Reject a local collision or
    /// cycle before queueing. Concurrent moves still follow spec 7.1.
    pub async fn relocate(&self, parent: NodeId, name: &str) -> Result<(), Error> {
        self.relocate_checked(Some(parent), Some(name), None)
            .await
            .map(|_| ())
    }

    /// As in [`Self::relocate`], but an omitted folder or name stays as it is
    /// when the change is staged. A rename based on an older listing keeps a
    /// move received since then, and a move keeps a newer name.
    pub async fn relocate_with(
        &self,
        parent: Option<NodeId>,
        name: Option<&str>,
    ) -> Result<(), Error> {
        self.relocate_checked(parent, name, None).await.map(|_| ())
    }

    /// As in [`Self::relocate`], but decline a stale move if the source or
    /// destination changed since the caller inspected the local directory.
    pub async fn relocate_if_current(
        &self,
        parent: NodeId,
        name: &str,
        listing: &Directory,
    ) -> Result<bool, Error> {
        self.relocate_checked(Some(parent), Some(name), Some(listing))
            .await
    }

    async fn relocate_checked(
        &self,
        parent: Option<NodeId>,
        name: Option<&str>,
        listing: Option<&Directory>,
    ) -> Result<bool, Error> {
        let node = self.id;
        if node == ROOT {
            return Err(Error::InvalidArgument("cannot move the root".into()));
        }
        let label = name.map_or_else(|| "move item".into(), |name| format!("move to {name}"));
        self.space
            .staged(label, async |_, _, st| {
                if let Some(dir) = listing
                    && (dir.1 != self.space.id()
                        || dir.0.state.state_hash().await.map_err(terr)?
                            != st.state.state_hash().await.map_err(terr)?)
                {
                    return Ok(false);
                }
                let r = st.record(node).await?.ok_or(Error::NotFound)?;
                if !r.listed(node) {
                    return Err(Error::NotFound);
                }
                // A multi-selection can include items already in the destination.
                // Do not sign a redundant rename for them.
                if name.is_none() && parent.is_some() && parent == r.parent {
                    return Ok(true);
                }
                let parent = parent.or(r.parent).ok_or(Error::NotFound)?;
                let name = name.or(r.name.as_deref()).ok_or(Error::NotFound)?;
                check_target(st, parent, name, Some(node)).await?;
                if node == parent
                    || st
                        .state
                        .ancestors(parent)
                        .await
                        .map_err(terr)?
                        .is_some_and(|chain| chain.contains(&node))
                {
                    return Err(Error::InvalidArgument(
                        "a folder cannot contain itself".into(),
                    ));
                }
                let op = if r.parent == Some(parent) {
                    TreeOp::Rename {
                        node,
                        name: name.to_owned(),
                    }
                } else {
                    TreeOp::Move {
                        node,
                        parent,
                        name: (r.name.as_deref() != Some(name)).then(|| name.to_owned()),
                    }
                };
                st.tree(op).await?;
                Ok(true)
            })
            .await
    }
}
