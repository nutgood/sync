use fsync_client::{
    AccountStatus, Directory, Error, MetaValue, NodeId, NodeInfo, NodeKind, SpaceId, VersionId,
    VersionKind,
};
use fsync_tree::ROOT;
use serde_json::{Value, json};

use super::{Drive, Session, status};

const PAGE: usize = 128;

impl Drive {
    fn star_field(&self) -> Option<String> {
        match self.device().ok()?.account_status() {
            AccountStatus::Ready { account_id, .. } => {
                Some(format!("{}{account_id}", super::STAR_PREFIX))
            }
            _ => None,
        }
    }

    pub(super) fn entry(&self, n: &NodeInfo) -> Value {
        let kind = match n.kind {
            NodeKind::Folder => "folder",
            NodeKind::File => "file",
            NodeKind::Mount => "mount",
            NodeKind::Document => "document",
            NodeKind::Other(_) => "other",
        };
        let starred = self
            .star_field()
            .is_some_and(|key| n.meta.get(&key) == Some(&MetaValue::Bool(true)));
        json!({"id":n.id, "parent":n.parent, "name":n.name, "kind":kind, "mount":n.mount, "deleted":n.deleted,
            "moved":n.moved_out, "discarded":n.discarded(), "size":n.size, "modified":n.mtime_ms, "media":n.media_type,
            "conflict":n.conflict, "starred":starred, "version":n.version,
            "documentRevision":n.document_revision.map(fsync_client::VersionId)})
    }

    pub(super) async fn spaces(&self) -> Result<Value, Error> {
        match &self.session {
            Session::Link(link) => {
                let root = link.directory().await?.entry(ROOT).await?;
                Ok(
                    json!({"spaces":[{"id":link.space_id(),"confidentiality":link.confidentiality()?,"root":self.entry(&root),"role":"reader",
                    "parent":null,"owned":false,"fault":false}], "status":null}),
                )
            }
            Session::Device(sync) => {
                let AccountStatus::Ready { account_id, .. } = sync.account_status() else {
                    return Err(Error::NoAccount);
                };
                let mut spaces = vec![];
                for s in sync.followed_spaces()? {
                    // One inaccessible share must not hide other local roots.
                    // Never present an unreadable directory as an empty folder.
                    let mut shared = false;
                    let (root, unavailable) = if s.fault.is_some() {
                        (
                            None,
                            Some("Verification failed for this space. Keep this browser’s data."),
                        )
                    } else {
                        let entry = async {
                            let space = sync.space_by_id(s.space_id).await?;
                            shared = s.owner != account_id || space.shared_with_people()?;
                            space.directory().await?.entry(ROOT).await
                        };
                        match entry.await {
                            Ok(e) => (Some(self.entry_in(s.space_id, &e)), None),
                            Err(Error::KeyUnavailable) => {
                                (None, Some("Waiting for the keys to this space."))
                            }
                            Err(Error::UnsupportedEngine) => (
                                None,
                                Some("Update Drive to open this space. Keep this browser’s data."),
                            ),
                            Err(Error::Offline) => {
                                (None, Some("Reconnect to finish loading this space."))
                            }
                            Err(Error::Store(e)) => return Err(Error::Store(e)),
                            Err(_) => (
                                None,
                                Some("This space is unavailable. Check access and sync again."),
                            ),
                        }
                    };
                    spaces.push(json!({"id":s.space_id, "root":root, "role":s.role, "confidentiality":s.confidentiality,
                        "unavailable":unavailable,
                        "owned":s.owner == account_id, "shared":shared, "viaServer":s.via_server, "parent":s.parent, "fault":s.fault.is_some(),
                        "seq":s.seq,"keyring":s.keyring_n}));
                }
                Ok(
                    json!({"spaces":spaces, "status":status(&sync.status()), "policy":sync.space_policy()?,
                    "plaintextOnly":sync.plaintext_only(), "upgradePending":sync.pending_upgrade().is_some()}),
                )
            }
        }
    }

    pub(super) async fn directory(&self, space: SpaceId) -> Result<Directory, Error> {
        match &self.session {
            Session::Device(sync) => sync.space_by_id(space).await?.directory().await,
            Session::Link(link) if link.space_id() == space => link.directory().await,
            _ => Err(Error::NotFound),
        }
    }

    async fn snapshot(&self, space: SpaceId, continuation: bool) -> Result<Directory, Error> {
        if !continuation {
            return self.directory(space).await;
        }
        self.page
            .take()
            .filter(|(s, _)| *s == space)
            .map(|(_, d)| d)
            .ok_or_else(|| Error::InvalidArgument("Refresh the list before continuing.".into()))
    }

    fn rows(&self, space: SpaceId, directory: Directory, rows: Vec<NodeInfo>) -> Value {
        let more = rows.len() == PAGE;
        self.page.replace(more.then_some((space, directory)));
        let entries: Vec<_> = rows.iter().map(|n| self.entry_in(space, n)).collect();
        json!({"entries":entries, "more":more})
    }

    pub(super) async fn list(
        &self,
        space: SpaceId,
        parent: NodeId,
        after: Option<(String, NodeId)>,
    ) -> Result<Value, Error> {
        let dir = self.snapshot(space, after.is_some()).await?;
        let rows = dir
            .children(
                parent,
                after.as_ref().map(|(name, id)| (name.as_str(), *id)),
                PAGE,
            )
            .await?;
        Ok(self.rows(space, dir, rows))
    }

    pub(super) async fn scan(&self, space: SpaceId, after: Option<NodeId>) -> Result<Value, Error> {
        self.device()?; // Link viewers have no trash, search or history API.
        let dir = self.snapshot(space, after.is_some()).await?;
        let rows = dir.records(after, PAGE).await?;
        Ok(self.rows(space, dir, rows))
    }

    pub(super) async fn download(
        &self,
        space: SpaceId,
        node: NodeId,
        version: Option<VersionId>,
        range: Option<(u64, u64)>,
        interactive: bool,
        sink: &wasm_bindgen::JsValue,
    ) -> Result<(), Error> {
        if let Some((start, end)) = range {
            let version = version.ok_or(Error::NotFound)?;
            if end <= start || end - start > 4 * 1024 * 1024 {
                return Err(Error::InvalidArgument("invalid preview range".into()));
            }
            let stream = match &self.session {
                Session::Link(link) if space == link.space_id() => {
                    link.read_node_range(node, version, (start, end)).await?
                }
                Session::Link(_) => return Err(Error::NotFound),
                Session::Device(_) => self
                    .node(space, node)
                    .await?
                    .read_current_range(version, (start, end)),
            };
            crate::host::read_to(stream, sink).await?;
            return Ok(());
        }
        let stream = match &self.session {
            Session::Link(link) if space == link.space_id() && version.is_none() => {
                link.read_node(node).await?
            }
            Session::Link(_) => return Err(Error::NotFound),
            Session::Device(_) => {
                let n = self.node(space, node).await?;
                match version {
                    Some(id) => n.at(id).await?.read(None),
                    None => n.read(None),
                }
            }
        };
        let stream = if interactive {
            stream.interactive()
        } else {
            stream
        };
        crate::host::read_to(stream, sink).await?;
        Ok(())
    }

    pub(super) async fn star(&self, space: SpaceId, node: NodeId, on: bool) -> Result<(), Error> {
        let field = self.star_field().ok_or(Error::NoAccount)?;
        let meta = self.node(space, node).await?.meta();
        if on {
            meta.set(&field, MetaValue::Bool(true)).await
        } else {
            meta.remove(&field).await
        }
    }

    pub(super) async fn versions(&self, space: SpaceId, node: NodeId) -> Result<Value, Error> {
        let n = self.node(space, node).await?;
        let winner = n.conflicts().await?.first().map(|v| v.id);
        let mut versions = vec![];
        for v in n.versions().await? {
            let VersionKind::Content {
                size,
                media_type,
                mtime_ms,
                name,
            } = v.kind
            else {
                continue;
            };
            let service = self.device()?.machines().attribution(v.author).await?;
            versions.push(json!({"id":v.id,"head":v.is_head, "current":winner == Some(v.id), "name":name,
                "service":service,"author":v.author,
                "size":size, "media":media_type, "modified":mtime_ms, "seq":v.seq, "checkpoint":v.author.is_zero()}));
        }
        Ok(json!(versions))
    }
}
