//! Finder uses the already signed-in worker. It can request metadata,
//! version-bound byte streams and edits, never a session or replica key.
use crate::{Error, Result, cloud, disk, documents, documents::TextFault, mirror};
use fsync_client::{NodeId, ProtoErrorCode, Space, Sync, Transfer, VersionId, document::Frontier};
use fsync_client_native::{FileMode, save_document, save_file};
use fsync_tree::ROOT;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
};
use tokio::sync::Mutex;

mod catalog;
mod saves;
mod turns;
use catalog::{Catalog, Record};
use saves::{Entry, Request, Saved, Saves};
use turns::{Target, Turns};

/// Compare an unexplained repeat with the current content up to this size.
const COMPARE: u64 = 16 * 1024 * 1024;

const SETTLE: usize = 4;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum Query {
    Anchor,
    Page {
        parent: Option<NodeId>,
        cursor: Option<String>,
    },
    Changes {
        parent: Option<NodeId>,
        anchor: String,
    },
    Item {
        node: NodeId,
        /// The version Finder holds, if it will take on the one reported.
        #[serde(default)]
        version: Option<VersionId>,
    },
    Pin {
        nodes: Vec<NodeId>,
        on: bool,
    },
    Fetch {
        node: NodeId,
        version: Option<VersionId>,
        /// Finder reports what becomes of the download. Earlier extensions
        /// don't, so their downloads count once they are written.
        #[serde(default)]
        confirm: bool,
    },
    Create {
        parent: NodeId,
        name: String,
        folder: bool,
        /// Finder's own name for the new item before it has a Drive ID.
        #[serde(default)]
        source: Option<String>,
    },
    /// The download with this receipt is complete and goes to Finder next.
    Deliver {
        node: NodeId,
        receipt: Receipt,
    },
    /// Finder has the reply that carried this receipt.
    Received {
        node: NodeId,
        receipt: Receipt,
    },
    Write {
        node: NodeId,
        #[serde(rename = "metadata")]
        _metadata: Option<String>,
        version: VersionId,
    },
    Move {
        node: NodeId,
        #[serde(default)]
        version: Option<VersionId>,
        metadata: String,
        parent: NodeId,
        name: String,
    },
    Delete {
        node: NodeId,
        metadata: String,
    },
}
impl Query {
    pub fn changes_tree(&self) -> bool {
        matches!(
            self,
            Self::Create { .. } | Self::Write { .. } | Self::Move { .. } | Self::Delete { .. }
        )
    }
    pub fn transfers_bytes(&self) -> bool {
        matches!(
            self,
            Self::Fetch { .. } | Self::Create { folder: false, .. } | Self::Write { .. }
        )
    }
    fn target(&self) -> Option<Target> {
        match self {
            Self::Create { parent, name, .. } => Some(Target::Name(*parent, disk::fold(name))),
            Self::Write { node, .. } | Self::Move { node, .. } | Self::Delete { node, .. } => {
                Some(Target::Item(*node))
            }
            _ => None,
        }
    }
    /// Items that Finder must already know in order to ask this.
    fn names(&self) -> &[NodeId] {
        match self {
            Self::Item { node, .. }
            | Self::Fetch { node, .. }
            | Self::Deliver { node, .. }
            | Self::Received { node, .. }
            | Self::Write { node, .. }
            | Self::Move { node, .. }
            | Self::Delete { node, .. } => std::slice::from_ref(node),
            Self::Pin { nodes, .. } => nodes,
            _ => &[],
        }
    }
}

/// What Drive notes once Finder has a reply. Finder only hands it back, so
/// that nothing has to be remembered for replies that never arrive.
#[derive(Default, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct Receipt {
    /// The downloaded version, unless this confirms a create.
    version: Option<VersionId>,
    /// The revision of a downloaded document.
    base: Option<Frontier>,
}

impl TryFrom<String> for Receipt {
    type Error = serde_json::Error;
    fn try_from(text: String) -> std::result::Result<Self, Self::Error> {
        let (version, base) = serde_json::from_str(&text)?;
        Ok(Self { version, base })
    }
}

impl Receipt {
    fn token(&self) -> Result<String> {
        Ok(serde_json::to_string(&(&self.version, &self.base))?)
    }
}

/// Finder needs the same reply when it retries a request. Only the worker
/// needs to know whether to add a new entry to Activity.
pub(crate) struct Reply {
    pub data: Value,
    pub replayed: bool,
}

impl Reply {
    fn new(data: Value) -> Self {
        Self {
            data,
            replayed: false,
        }
    }

    fn fault(name: &str) -> Self {
        Self::new(fault(name))
    }

    fn replay(data: Value) -> Self {
        Self {
            data,
            replayed: true,
        }
    }
}

/// How a request relates to an earlier one whose reply Finder never got.
enum Earlier {
    /// Its content is already in Drive, as this version.
    Saved(Option<VersionId>),
    /// It continues this Mac's own last save, which is still current.
    Continued(VersionId),
    Unrelated,
}

pub(crate) fn fault(name: &str) -> Value {
    json!({"fault":name})
}
pub(crate) fn failure(e: &Error) -> Value {
    use fsync_client::Error as E;
    fault(match e {
        Error::Changed | Error::Sync(E::VersionGone) => "stale",
        _ if e.disk_full() => "diskFull",
        Error::Sync(err) if err.is_name_collision() => "collision",
        Error::Sync(E::InvalidArgument(s))
            if s.contains("changed") || s.ends_with("not a live folder") =>
        {
            "stale"
        }
        Error::Sync(E::InvalidArgument(_)) => "invalid",
        Error::Sync(E::NotFound) => "missing",
        Error::Sync(E::Host(fsync_client::HostError::Cancelled)) => "cancelled",
        Error::Sync(E::QuotaExceeded) => "quota",
        Error::Sync(e) if e.code() == Some(&ProtoErrorCode::QuotaExceeded) => "quota",
        Error::Text(TextFault::Encoding) => "encoding",
        Error::Text(TextFault::Size) => "size",
        Error::Sync(E::NoAccount) => "account",
        Error::Sync(E::KeyUnavailable) => "key",
        _ => "unavailable",
    })
}

#[derive(Clone)]
pub(crate) struct Finder {
    catalog: Rc<Mutex<Catalog>>,
    saves: Rc<Saves>,
    turns: Turns,
    data: PathBuf,
    sync: Sync,
    space: Space,
    #[cfg(test)]
    interrupt: tests::Interrupt,
}
impl Finder {
    pub fn open(data: &Path, sync: Sync, space: Space) -> Result<Self> {
        Ok(Self {
            catalog: Rc::new(Mutex::new(Catalog::open(data)?)),
            saves: Rc::new(Saves::open(data)?),
            turns: Turns::default(),
            data: data.to_owned(),
            sync,
            space,
            #[cfg(test)]
            interrupt: Default::default(),
        })
    }

    /// Describe a change that is already saved. A later failure must not make
    /// Finder repeat it, so fall back to what is known about the item.
    async fn committed(&self, id: NodeId, version: Option<VersionId>, known: Record) -> Value {
        match self.listed(id).await {
            Ok(Some(item)) => self.reported(item, version).await,
            // Another device removed it in the meantime.
            Ok(None) => fault("missing"),
            Err(_) => self.reported(known, version).await,
        }
    }

    /// Describe an item to Finder, which holds the contents of `held`. macOS
    /// takes them for the described version unless it is told to download.
    async fn reported(&self, item: Record, held: Option<VersionId>) -> Value {
        let refetch = match held {
            Some(held) => self.behind(&item, held).await,
            None => Ok(false),
        };
        match refetch {
            Ok(refetch) => json!({"item":item,"refetch":refetch}),
            // The request can be repeated. Never report a version that a
            // later save could overwrite unseen.
            Err(_) => fault("unavailable"),
        }
    }

    /// Whether Finder has to download the listed version. The user can save
    /// again before it does, so remember what this Mac still holds.
    async fn behind(&self, item: &Record, held: VersionId) -> Result<bool> {
        let Some(current) = item.version else {
            return Ok(false);
        };
        let mut catalog = self.catalog.lock().await;
        if held == current {
            return catalog.outdated(item.id, current);
        }
        let earlier = self.saves.last(Request::Write(item.id, held))?;
        let base = match earlier.map(|e| e.saved) {
            Some(Saved::File(version)) if version == current => return Ok(false),
            Some(Saved::Document(frontier)) => Some(frontier),
            Some(_) => None,
            None => catalog.base(item.id, held)?,
        };
        match base {
            Some(frontier) if item.document => catalog.remember(item.id, current, &frontier)?,
            _ => catalog.outdate(item.id, current)?,
        }
        Ok(true)
    }

    /// Look up an item after changing it. The change is already stored, so a
    /// tree that keeps moving is worth another look before giving up.
    async fn listed(&self, id: NodeId) -> Result<Option<Record>> {
        #[cfg(test)]
        self.interrupted("stored").await;
        let mut catalog = self.catalog.lock().await;
        let mut last = Ok(());
        for _ in 0..SETTLE {
            last = catalog.refresh(&self.sync, &self.space).await;
            if last.is_ok() {
                return catalog.entry(id);
            }
        }
        last.and(Ok(None))
    }

    /// Report a merged edit. It is no conflict any more: Finder would keep a
    /// copy of text that Drive already has. If the result cannot be
    /// read back, have Finder download it instead.
    async fn saved_document(
        &self,
        before: Record,
        target: &fsync_client::Node,
        file: &str,
        saved: &Frontier,
    ) -> Value {
        let id = before.id;
        let mut item = before;
        let mut size = file.len();
        for _ in 0..SETTLE {
            match self.listed(id).await {
                Ok(Some(current)) => item = current,
                Ok(None) => return fault("missing"),
                Err(_) => break,
            }
            #[cfg(test)]
            self.interrupted("listed").await;
            let Ok((version, content)) = documents::latest(target).await else {
                break;
            };
            if item.version != Some(version) {
                continue;
            }
            let merged = content.text();
            size = merged.len();
            if merged != file {
                break;
            }
            if self
                .catalog
                .lock()
                .await
                .remember(id, version, &content.frontier)
                .is_err()
            {
                break;
            }
            item.size = size as u64;
            return json!({"item":item,"refetch":false});
        }
        // This Mac still holds the text it sent. A further save before the
        // download must be compared with that text, not with the merged one.
        if let Some(version) = item.version
            && self
                .catalog
                .lock()
                .await
                .remember(id, version, saved)
                .is_err()
        {
            // The same request finds this save again.
            return fault("unavailable");
        }
        item.size = size as u64;
        json!({"item":item,"refetch":true})
    }

    async fn write_document(
        &self,
        item: Record,
        version: VersionId,
        target: fsync_client::Node,
        base: Option<Frontier>,
        file: String,
    ) -> Result<Reply> {
        let request = Request::Write(item.id, version);
        let hash: [u8; 32] = blake3::hash(file.as_bytes()).into();
        let earlier = self.saves.find(request, &hash)?;
        let mut base = base;
        match &earlier {
            // Read that revision to see that nobody cancelled the edit.
            Some(Entry {
                content,
                saved: Saved::Document(frontier),
                ..
            }) => match target.document().await?.read_at(frontier).await {
                Ok(_) if *content == hash => {
                    return Ok(Reply::replay(
                        self.saved_document(item, &target, &file, frontier).await,
                    ));
                }
                // The user kept typing in the text Drive already has.
                Ok(_) => base = Some(frontier.clone()),
                Err(fsync_client::Error::VersionGone) => {}
                Err(e) => return Err(e.into()),
            },
            Some(Entry {
                content,
                saved: Saved::Started,
                from,
                ..
            }) => {
                // Drive stopped during that save. Continue only from its text
                // or if nothing was added since, or it could appear twice.
                let current = target.document().await?.read().await?;
                let text = current.text();
                if text == file {
                    let saved = Saved::Document(current.frontier.clone());
                    let _ = self.saves.record(request, &Entry::new(hash, saved));
                    let saved = &current.frontier;
                    return Ok(Reply::replay(
                        self.saved_document(item, &target, &file, saved).await,
                    ));
                }
                if blake3::hash(text.as_bytes()).as_bytes() != content
                    && from.as_ref().or(base.as_ref()) != Some(&current.frontier)
                {
                    return Ok(Reply::fault("stale"));
                }
                base = Some(current.frontier);
            }
            _ => {}
        }
        let original = match base {
            Some(frontier) => frontier,
            None if item.version == Some(version) => {
                documents::read(&target, version).await?.frontier
            }
            None => return Ok(Reply::fault("stale")),
        };
        let started = Entry {
            from: Some(original.clone()),
            ..Entry::new(hash, Saved::Started)
        };
        self.saves.record(request, &started)?;
        let saved = match documents::save(&target, &original, &file).await {
            // Nothing changed, so the version may still be current. A later
            // download of it must not be compared with this text.
            Ok(frontier) if frontier == original => {
                self.saves.forget(request)?;
                return Ok(Reply::replay(
                    self.saved_document(item, &target, &file, &frontier).await,
                ));
            }
            Ok(frontier) => {
                // The marker above still prevents a second insertion if
                // this record can't be written.
                let saved = Saved::Document(frontier.clone());
                let _ = self.saves.record(request, &Entry::new(hash, saved));
                frontier
            }
            Err(e) => {
                match &earlier {
                    Some(entry) => self.saves.record(request, entry)?,
                    None => self.saves.forget(request)?,
                }
                if let Error::Sync(fsync_client::Error::InvalidArgument(reason)) = &e {
                    // A merge can exceed the text limit, lose the opened
                    // revision or still wait for its sharing settings.
                    return Ok(Reply::fault(if reason.contains("limit") {
                        "size"
                    } else if reason.contains("revision") {
                        "stale"
                    } else {
                        "unavailable"
                    }));
                }
                return Err(e);
            }
        };
        Ok(Reply::new(
            self.saved_document(item, &target, &file, &saved).await,
        ))
    }

    /// Save a regular file on top of the version it is based on, never on
    /// top of another one. `request` names what Finder would send again.
    async fn replace(
        &self,
        item: Record,
        expected: VersionId,
        request: Request<'_>,
        source: Option<[u8; 32]>,
        path: &Path,
        transfer: &Transfer,
    ) -> Result<Reply> {
        let location = self
            .catalog
            .lock()
            .await
            .target(&self.space, item.id, true)?;
        let (stamp, body, digest) = disk::import_hashed(path, &self.data)?;
        let target = cloud::node(&location.space, location.node).await?;
        let opts = mirror::options(
            &item.name,
            stamp,
            location
                .space
                .directory()
                .await?
                .entry(location.node)
                .await?
                .media_type,
        );
        let modified = opts.mtime_ms.and_then(|ms| ms.try_into().ok());
        let version = transfer
            .run(target.write_if_current(expected, body, opts))
            .await?;
        if let Ok(hash) = digest.value() {
            let saved = match request {
                Request::Write(..) => Saved::File(version),
                Request::Create(..) => Saved::Created(item.id, Some(version)),
            };
            // Losing this record only affects a repeated request.
            let entry = Entry {
                source,
                ..Entry::new(hash, saved)
            };
            let _ = self.saves.record(request, &entry);
        }
        let known = Record {
            size: stamp.len,
            modified,
            version: Some(version),
            ..item
        };
        Ok(Reply::new(
            self.committed(known.id, Some(version), known).await,
        ))
    }

    /// The content already in Drive is what this request wants to save.
    async fn same_content(&self, item: &Record, size: u64, hash: &[u8; 32]) -> Result<bool> {
        if item.document || item.folder || item.size != size || size > COMPARE {
            return Ok(false);
        }
        let source = self
            .catalog
            .lock()
            .await
            .target(&self.space, item.id, false)?;
        let (record, mut stream) = cloud::node(&source.space, source.node)
            .await?
            .read_snapshot()
            .await?;
        Ok(record.version == item.version
            && blake3::hash(&stream.read_to_end().await?).as_bytes() == hash)
    }

    /// Look for an earlier write from this base. Compare versions, not only
    /// contents: someone else may have restored what this Mac had saved.
    async fn earlier_write(&self, item: &Record, base: VersionId, path: &Path) -> Result<Earlier> {
        let (stamp, hash) = disk::hash_import(path, &self.data).await?;
        if let Some(Entry {
            content,
            saved: Saved::File(version),
            ..
        }) = self.saves.find(Request::Write(item.id, base), &hash)?
        {
            let current = item.version == Some(version);
            if content != hash {
                if current {
                    return Ok(Earlier::Continued(version));
                }
            } else if current || self.retains(item.id, version).await? {
                return Ok(Earlier::Saved(Some(version)));
            }
        }
        Ok(self.identical(item, stamp.len, &hash).await)
    }

    /// Look for an earlier request that created the item in this place. Newer
    /// contents replace those of the first request only if it is certain to be
    /// the same file, sent again because its reply was lost. Otherwise macOS
    /// gives the new file another name.
    async fn earlier_create(
        &self,
        request: Request<'_>,
        source: Option<[u8; 32]>,
        current: &Record,
        path: Option<&Path>,
    ) -> Result<Earlier> {
        let file = match path {
            Some(path) => Some(disk::hash_import(path, &self.data).await?),
            None => None,
        };
        let hash = file.map_or([0; 32], |f| f.1);
        if let Some(entry) = self.saves.find(request, &hash)?
            && let Saved::Created(id, version) = entry.saved
            && id == current.id
        {
            let same = source.is_some() && source == entry.source;
            let open = self.saves.open_create(id)?;
            // Finder already has that item, so this is a different file even
            // if its contents are equal.
            if !open && !same && source.is_some() && entry.source.is_some() {
                return Ok(Earlier::Unrelated);
            }
            if entry.content == hash {
                return Ok(Earlier::Saved(version));
            }
            if open
                && same
                && let Some(version) = version
                && current.version == Some(version)
                && !current.document
                && !current.read_only
            {
                return Ok(Earlier::Continued(version));
            }
        }
        Ok(match file {
            Some((stamp, hash)) => self.identical(current, stamp.len, &hash).await,
            None => Earlier::Unrelated,
        })
    }

    /// Ask Finder to confirm a create that can still be repeated.
    fn receipted(&self, mut reply: Reply) -> Reply {
        let id = serde_json::from_value(reply.data["item"]["id"].clone());
        if let Ok(id) = id
            && self.saves.open_create(id).unwrap_or(false)
            && let Ok(token) = Receipt::default().token()
        {
            reply.data["receipt"] = token.into();
        }
        reply
    }

    /// Without a record, the same bytes still need no second save. They may
    /// be someone else's, so a later change is never put on top of them.
    async fn identical(&self, item: &Record, size: u64, hash: &[u8; 32]) -> Earlier {
        if self.same_content(item, size, hash).await.unwrap_or(false) {
            Earlier::Saved(item.version)
        } else {
            Earlier::Unrelated
        }
    }

    async fn retains(&self, id: NodeId, version: VersionId) -> Result<bool> {
        let source = self.catalog.lock().await.target(&self.space, id, false)?;
        let versions = cloud::node(&source.space, source.node)
            .await?
            .versions()
            .await?;
        Ok(versions.iter().any(|v| v.id == version))
    }

    #[cfg(test)]
    pub(crate) async fn run(
        &self,
        query: Query,
        path: Option<PathBuf>,
        transfer: Transfer,
    ) -> Result<Value> {
        Ok(self.execute(query, path, transfer).await?.data)
    }

    pub async fn execute(
        &self,
        query: Query,
        path: Option<PathBuf>,
        transfer: Transfer,
    ) -> Result<Reply> {
        use Query::*;
        if query.transfers_bytes() != path.is_some() {
            return Ok(Reply::fault("invalid"));
        }
        // Even a request that is refused below shows that Finder knows them.
        for id in query.names() {
            self.saves.close_create(*id)?;
        }
        // Wait before looking anything up. An identical request that is still
        // running would otherwise look like a conflict with this one.
        let _turn = match query.target() {
            Some(target) => Some(self.turns.take(target).await),
            None => None,
        };
        let mut catalog = self.catalog.lock().await;
        // Neither depends on the current tree. A receipt stays valid if the
        // item has changed since.
        match &query {
            Deliver { node, receipt } => {
                if let (Some(version), Some(base)) = (receipt.version, &receipt.base) {
                    catalog.deliver(*node, version, base)?;
                }
                return Ok(Reply::new(json!({})));
            }
            Received { node, receipt } => {
                match (receipt.version, &receipt.base) {
                    (Some(version), Some(base)) => catalog.remember(*node, version, base)?,
                    (Some(version), None) => catalog.downloaded(*node, version)?,
                    _ => {}
                }
                return Ok(Reply::new(json!({})));
            }
            _ => {}
        }
        catalog.refresh(&self.sync, &self.space).await?;
        let space = &self.space;
        // Serialize snapshot validation only. A large Finder operation must
        // never stall enumeration, browsing or another independent download.
        match query {
            Anchor => catalog.current().map(Reply::new),
            Page { parent, cursor } => catalog.list(parent, cursor.as_deref()).map(Reply::new),
            Changes { parent, anchor } => catalog.changes(parent, &anchor).map(Reply::new),
            Item { node, version } => {
                let Some(item) = catalog.entry(node)? else {
                    return Ok(Reply::fault("missing"));
                };
                drop(catalog);
                Ok(Reply::new(self.reported(item, version).await))
            }
            Pin { nodes, on } => {
                if nodes.is_empty() || nodes.len() > 4096 || nodes.contains(&ROOT) {
                    return Ok(Reply::fault("invalid"));
                }
                for id in &nodes {
                    if catalog.entry(*id)?.is_none() {
                        return Ok(Reply::fault("missing"));
                    }
                }
                catalog.pin(&nodes, on)?;
                catalog.refresh(&self.sync, space).await?;
                catalog.current().map(Reply::new)
            }
            Deliver { .. } | Received { .. } => Ok(Reply::fault("invalid")),
            Create {
                parent,
                name,
                folder,
                source,
            } => {
                if !disk::usable(&name) {
                    return Ok(Reply::fault("invalid"));
                }
                let Some(dir) = catalog.entry(parent)? else {
                    return Ok(Reply::fault("missing"));
                };
                if !dir.folder || dir.read_only {
                    return Ok(Reply::fault("readonly"));
                }
                let request = Request::Create(parent, &name, folder);
                let origin = source.map(|s| blake3::hash(s.as_bytes()).into());
                if let Some(current) = catalog.named(parent, &name)? {
                    drop(catalog);
                    let path = path.as_deref();
                    let earlier = self.earlier_create(request, origin, &current, path);
                    let reply = match earlier.await? {
                        Earlier::Saved(version) => {
                            Reply::replay(self.committed(current.id, version, current).await)
                        }
                        Earlier::Continued(version) => {
                            let path = path.ok_or(Error::Changed)?;
                            self.replace(current, version, request, origin, path, &transfer)
                                .await?
                        }
                        Earlier::Unrelated => return Ok(Reply::fault("collision")),
                    };
                    return Ok(self.receipted(reply));
                }
                let location = catalog.target(space, parent, true)?;
                drop(catalog);
                let target = cloud::node(&location.space, location.node).await?;
                let mut known = Record {
                    id: ROOT,
                    parent,
                    name: name.clone(),
                    folder,
                    pinned: dir.pinned,
                    ..Record::root()
                };
                let mut hash = [0; 32];
                if folder {
                    let node = transfer.run(target.create_folder(&name)).await?;
                    known.id = location.visible(node.id());
                } else {
                    let (stamp, source, digest) =
                        disk::import_hashed(&path.ok_or(Error::Changed)?, &self.data)?;
                    let options = mirror::options(&name, stamp, None);
                    known.modified = options.mtime_ms.and_then(|ms| ms.try_into().ok());
                    let (node, version) = transfer
                        .run(target.create_file_streaming_with_version(&name, source, options))
                        .await?;
                    known.id = location.visible(node.id());
                    known.size = stamp.len;
                    known.version = Some(version);
                    hash = digest.value().unwrap_or(hash);
                }
                // Losing this record only affects a repeated request.
                let saved = Saved::Created(known.id, known.version);
                let entry = Entry {
                    source: origin,
                    ..Entry::new(hash, saved)
                };
                let _ = self.saves.record(request, &entry);
                let data = self.committed(known.id, known.version, known).await;
                Ok(self.receipted(Reply::new(data)))
            }
            Fetch {
                node,
                version,
                confirm,
            } => {
                let Some(item) = catalog.entry(node)? else {
                    return Ok(Reply::fault("missing"));
                };
                if item.folder || item.version.is_none() {
                    return Ok(Reply::fault("invalid"));
                }
                if version.is_some() && version != item.version {
                    return Ok(Reply::fault("stale"));
                }
                let source = catalog.target(space, node, false)?;
                drop(catalog);
                if item.document {
                    let target = cloud::node(&source.space, source.node).await?;
                    let revision = item.version.ok_or(Error::Changed)?;
                    let content = documents::read(&target, revision).await?;
                    let bytes = transfer
                        .run(save_document(
                            &content,
                            path.ok_or(Error::Changed)?,
                            FileMode::CreateNew,
                        ))
                        .await?;
                    let mut item = item;
                    item.size = bytes;
                    let mut data = json!({"item": item, "bytes": bytes});
                    // Finder doesn't have this yet. Until it does, a save
                    // still starts from the previous text.
                    if confirm {
                        let receipt = Receipt {
                            version: Some(revision),
                            base: Some(content.frontier),
                        };
                        data["receipt"] = receipt.token()?.into();
                    } else {
                        let mut catalog = self.catalog.lock().await;
                        catalog.remember(node, revision, &content.frontier)?;
                    }
                    return Ok(Reply::new(data));
                }
                let (record, stream) = cloud::node(&source.space, source.node)
                    .await?
                    .read_snapshot()
                    .await?;
                if record.version != item.version {
                    return Ok(Reply::fault("stale"));
                }
                let bytes = transfer
                    .run(save_file(
                        stream,
                        path.ok_or(Error::Changed)?,
                        FileMode::CreateNew,
                    ))
                    .await?;
                let mut data = json!({"item":item,"bytes":bytes});
                let catalog = self.catalog.lock().await;
                if let Some(version) = item.version
                    && catalog.outdated(node, version)?
                {
                    if confirm {
                        let receipt = Receipt {
                            version: Some(version),
                            base: None,
                        };
                        data["receipt"] = receipt.token()?.into();
                    } else {
                        catalog.downloaded(node, version)?;
                    }
                }
                Ok(Reply::new(data))
            }
            Write { node, version, .. } => {
                let Some(item) = catalog.entry(node)? else {
                    return Ok(Reply::fault("missing"));
                };
                if item.folder || item.read_only {
                    return Ok(Reply::fault("readonly"));
                }
                if catalog.outdated(node, version)? {
                    return Ok(Reply::fault("stale"));
                }
                if item.document {
                    let location = catalog.target(space, node, true)?;
                    let base = catalog.base(node, version)?;
                    drop(catalog);
                    let file = documents::load(&path.ok_or(Error::Changed)?, &self.data)?;
                    let target = cloud::node(&location.space, location.node).await?;
                    return self.write_document(item, version, target, base, file).await;
                }
                drop(catalog);
                let path = path.ok_or(Error::Changed)?;
                // Content is bound to the observed version. Moving, renaming
                // or pinning the same node leaves that version untouched.
                let expected = if item.version == Some(version) {
                    version
                } else {
                    match self.earlier_write(&item, version, &path).await? {
                        Earlier::Saved(saved) => {
                            return Ok(Reply::replay(self.committed(node, saved, item).await));
                        }
                        Earlier::Continued(saved) => saved,
                        Earlier::Unrelated => return Ok(Reply::fault("stale")),
                    }
                };
                let request = Request::Write(node, version);
                self.replace(item, expected, request, None, &path, &transfer)
                    .await
            }
            Move {
                node,
                version,
                metadata,
                parent,
                name,
            } => {
                let Some(current) = catalog.entry(node)? else {
                    return Ok(Reply::fault("missing"));
                };
                let Some(dest) = catalog.entry(parent)? else {
                    return Ok(Reply::fault("missing"));
                };
                if node == ROOT || current.read_only || !dest.folder || dest.read_only {
                    return Ok(Reply::fault("readonly"));
                }
                if !disk::usable(&name) || current.document && !documents::is_document_name(&name) {
                    return Ok(Reply::fault("invalid"));
                }
                if current.metadata != metadata {
                    // An earlier reply may have been lost after the move.
                    if current.parent != parent || current.name != name {
                        return Ok(Reply::fault("stale"));
                    }
                    drop(catalog);
                    return Ok(Reply::replay(self.reported(current, version).await));
                }
                if catalog.collision(parent, &name, Some(node))? {
                    return Ok(Reply::fault("collision"));
                }
                let source = catalog.target(space, node, true)?;
                let destination = catalog.target(space, parent, true)?;
                if source.anchor() || !source.same_branch(&destination) {
                    return Ok(Reply::fault("readonly"));
                }
                let listing = catalog.snapshot(node)?;
                drop(catalog);
                let target = cloud::node(&source.space, source.node).await?;
                if !transfer
                    .run(target.relocate_if_current(destination.node, &name, &listing))
                    .await?
                {
                    return Ok(Reply::fault("stale"));
                }
                let known = Record {
                    parent,
                    name,
                    ..current
                };
                // The name was current. The contents may be from an earlier
                // version all the same.
                let held = version.or(known.version);
                return Ok(Reply::new(self.committed(node, held, known).await));
            }
            Delete { node, metadata } => {
                let Some(current) = catalog.entry(node)? else {
                    return Ok(Reply::replay(json!({})));
                };
                if node == ROOT || current.read_only {
                    return Ok(Reply::fault("readonly"));
                }
                if current.metadata != metadata {
                    return Ok(Reply::fault("stale"));
                }
                let source = catalog.target(space, node, true)?;
                if source.anchor() {
                    return Ok(Reply::fault("readonly"));
                }
                let listing = catalog.snapshot(node)?;
                drop(catalog);
                if !transfer
                    .run(source.space.trash_if_current(&listing, &[source.node]))
                    .await?
                {
                    return Ok(Reply::fault("stale"));
                }
                Ok(Reply::new(json!({})))
            }
        }
    }
}

#[cfg(test)]
mod repeat_tests;
#[cfg(test)]
mod tests;
