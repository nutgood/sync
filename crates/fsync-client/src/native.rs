//! Per-space native storage controls. A service account is an ordinary
//! member. The server receives no owner key and can't self-authorize writes.
use crate::{
    Confidentiality, Error, ImportReview, Layout, ReviewCommand, ReviewState, Role, Space,
    StorageStatus, Sync,
    machine::{MachineGrant, MachineRegistration},
};
use fsync_proto::{ErrorCode, native::QUICK_REVIEW_MS};

fn missing(e: &Error) -> bool {
    matches!(
        e,
        Error::Server {
            code: ErrorCode::NotFound,
            ..
        }
    )
}

/// Worth another attempt while the server keeps working.
fn passing(e: &Error) -> bool {
    matches!(
        e,
        Error::Offline
            | Error::Server {
                code: ErrorCode::Unavailable | ErrorCode::RateLimited,
                ..
            }
    )
}

impl Space {
    fn checked_storage(&self, status: StorageStatus) -> Result<StorageStatus, Error> {
        if status.space_id != self.id || self.confidentiality()? != status.confidentiality {
            return Err(Error::Protocol("storage profile mismatch".into()));
        }
        Ok(status)
    }

    /// Compare the durable Sync head to the last visible native revision.
    /// The server can be offline during edits. This call needs a connection.
    pub async fn storage_status(&self) -> Result<StorageStatus, Error> {
        self.checked_storage(self.inner.api.storage_status(self.id).await?)
    }

    /// Set the owner-signed grant for present and future people on this
    /// server. It includes history, excludes separately shared subspaces,
    /// and never authorizes machines, unapproved devices or public links.
    /// Explicit individual grants take priority. Off rotates the epoch.
    pub async fn set_server_access(
        &self,
        access: crate::ServerAccess,
    ) -> Result<StorageStatus, Error> {
        use fsync_proto::{
            ids,
            keyring::{MemberRecord, SERVER_MEMBER},
        };
        let owner = self.inner.ready_identity()?.account_id();
        self.flush().await?;
        let status = self.storage_status().await?;
        let sharing = status.server_sharing.as_ref().ok_or_else(|| {
            Error::InvalidArgument(
                "Wait for a native import to finish its first publication.".into(),
            )
        })?;
        let cell = self.cell()?;
        let view = cell.view().ok_or(Error::KeyUnavailable)?;
        if view.state.confidentiality() != Confidentiality::Plaintext
            || view.state.parent().is_some()
            || view.state.owner() != owner
            || status.layout != Layout::Native
            || !sharing.can_manage
            || access > sharing.limit
        {
            return Err(Error::InvalidArgument(
                "Check the sharing limit in Sync Admin and use the owner's primary device.".into(),
            ));
        }
        let existing = view.state.server_access_at(view.state.len());
        let previous = existing
            .and_then(|m| crate::ServerAccess::for_role(m.role))
            .unwrap_or_default();
        if previous != sharing.access {
            return Err(Error::InvalidArgument(
                "Server access changed. Sync and review it again.".into(),
            ));
        }
        if access == previous {
            return Ok(status);
        }
        match (existing, access.role()) {
            (None, Some(role)) => {
                let offer = self.inner.api.server_recipient(self.id, true).await?;
                if offer.space_id != self.id {
                    return Err(Error::Protocol(
                        "Server recipient belongs to another space.".into(),
                    ));
                }
                let record = MemberRecord::server(ids::key_id(&offer.public.0), role);
                crate::membership::add_member(&self.inner, self.id, record, true, None).await?;
            }
            (Some(_), Some(role)) => {
                crate::membership::set_role(&self.inner, self.id, SERVER_MEMBER, role).await?;
            }
            (Some(_), None) => {
                crate::membership::remove_member(&self.inner, self.id, SERVER_MEMBER).await?;
            }
            (None, None) => return Ok(status),
        }
        self.storage_status().await
    }

    /// Start, stop or follow the server's check of the configured source.
    /// Pass `None` to read its progress about once a second while its state
    /// is `Running`. The check continues without this client. Start it again
    /// if it was `Interrupted`. No command imports anything.
    pub async fn import_review(
        &self,
        command: Option<ReviewCommand>,
    ) -> Result<ImportReview, Error> {
        if self.confidentiality()? != Confidentiality::Plaintext {
            return Err(Error::InvalidArgument(
                "Import needs a plaintext space.".into(),
            ));
        }
        let review = match self
            .inner
            .api
            .import_review(self.id, command.as_ref())
            .await
        {
            Err(e)
                if missing(&e)
                    && matches!(command, Some(ReviewCommand::Start | ReviewCommand::Restart)) =>
            {
                // An older server lists the source within one request.
                let plan = self.inner.api.review_native(self.id).await?;
                ImportReview {
                    space_id: plan.space_id,
                    name: plan.name.clone(),
                    id: String::new(),
                    state: ReviewState::Ready,
                    files: plan.files,
                    folders: plan.folders,
                    bytes: plan.bytes,
                    skipped: Vec::new(),
                    elapsed_ms: 0,
                    plan: Some(plan),
                    reason: None,
                }
            }
            result => result?,
        };
        let complete = match &review.plan {
            Some(plan) => {
                plan.space_id == self.id && plan.name == review.name && plan.ticket.len() == 64
            }
            None => review.state != ReviewState::Ready,
        };
        if review.space_id != self.id || review.name.is_empty() || !complete {
            return Err(Error::Protocol("invalid native import review".into()));
        }
        Ok(review)
    }

    /// Follow a check until it ends. A lost connection or a restarted server
    /// must not discard a long listing.
    async fn reviewed(&self, mut review: ImportReview) -> Result<crate::ImportPlan, Error> {
        let mut pause = 100;
        let mut failures = 0;
        loop {
            let command = match review.state {
                ReviewState::Running => None,
                ReviewState::Interrupted => Some(ReviewCommand::Start),
                ReviewState::Ready => {
                    return review
                        .plan
                        .ok_or_else(|| Error::Protocol("invalid native import review".into()));
                }
                ReviewState::Failed | ReviewState::Cancelled => {
                    let mut problem =
                        fsync_proto::Problem::new(ErrorCode::InvalidRequest, "Invalid request");
                    problem.detail = review.reason;
                    return Err(Error::server(problem));
                }
            };
            self.inner.host.clock.sleep_ms(pause).await;
            pause = (pause * 2).min(2_000);
            match self.import_review(command).await {
                Ok(next) => {
                    review = next;
                    failures = 0;
                }
                Err(e) if passing(&e) && failures < 30 => failures += 1,
                Err(e) => return Err(e),
            }
        }
    }

    /// Inspect the configured source without importing it. Present the
    /// returned label, counts, byte total and external write access for review.
    /// This waits for the whole listing. Use [`Self::import_review`] to show
    /// progress or to stop.
    pub async fn review_native(&self) -> Result<crate::ImportPlan, Error> {
        let review = self.import_review(Some(ReviewCommand::Start)).await?;
        self.reviewed(review).await
    }

    /// Approve the reviewed import and enable ongoing two-way updates.
    /// Pass the original, unmodified review. A changed source requires
    /// another review and explicit approval.
    pub async fn adopt_native(&self, plan: crate::ImportPlan) -> Result<StorageStatus, Error> {
        if plan.space_id != self.id || !self.list("/").await?.is_empty() {
            return Err(Error::InvalidArgument(
                "Import into the reviewed empty space.".into(),
            ));
        }
        // A stale dialog should not even register a writer. Do not repeat a
        // long check for this. The server requires the plan it last showed
        // and lists the source again before the first import.
        let last = match self.import_review(None).await {
            Ok(review) => Some(review),
            Err(e) if missing(&e) => None,
            Err(e) => return Err(e),
        };
        let current = match last {
            Some(ImportReview {
                state: ReviewState::Ready,
                elapsed_ms: QUICK_REVIEW_MS..,
                plan: Some(current),
                ..
            }) => current,
            _ => {
                let review = self.import_review(Some(ReviewCommand::Restart)).await?;
                self.reviewed(review).await?
            }
        };
        if current != plan {
            return Err(Error::InvalidArgument(
                "The source changed. Review the import again.".into(),
            ));
        }
        self.authorize_native(Some(plan)).await
    }

    /// Authorize a distinct, long-lived writer for ordinary files on the
    /// assigned pool. Requires explicit owner consent, on a primary device.
    /// External reads and writes use the disk or bucket ACL. To discontinue
    /// access, revoke the registered machine in the owner's service list.
    pub async fn enable_native(&self) -> Result<StorageStatus, Error> {
        self.authorize_native(None).await
    }

    async fn authorize_native(
        &self,
        import: Option<crate::ImportPlan>,
    ) -> Result<StorageStatus, Error> {
        let owner = self.inner.ready_identity()?.account_id();
        if self.confidentiality()? != Confidentiality::Plaintext
            || self
                .cell()?
                .view()
                .ok_or(Error::KeyUnavailable)?
                .state
                .owner()
                != owner
        {
            return Err(Error::InvalidArgument(
                "Only the owner of a plaintext space can enable an external writer.".into(),
            ));
        }
        let status = self.storage_status().await?;
        if status.layout != Layout::Native || !status.can_activate {
            return Err(Error::InvalidArgument(
                "No native writer is available for this space.".into(),
            ));
        }
        if status.import.as_deref() != import.as_ref().map(|plan| plan.name.as_str()) {
            return Err(Error::InvalidArgument(
                "Review the import before enabling access.".into(),
            ));
        }
        let offer = self
            .inner
            .api
            .publisher_offer(self.id, import.is_some())
            .await?;
        let registration = MachineRegistration::from_bytes(&offer.registration.0)?;
        let writer = registration.account_id();
        let label = format!("Native files · {}", self.id);
        if offer.space_id != self.id
            || registration.owner() != owner
            || registration.device_label() != label
            || status.writer.is_some_and(|id| id != writer)
        {
            return Err(Error::Protocol("invalid native writer registration".into()));
        }
        let sync = Sync {
            inner: self.inner.clone(),
        };
        sync.machines().register(&registration, &label).await?;
        self.flush().await?;
        match self
            .machine_members()?
            .into_iter()
            .find(|grant| grant.account_id == writer)
        {
            Some(grant) if grant.role == Role::Writer && !grant.inherited => {}
            Some(_) => {
                return Err(Error::InvalidArgument(
                    "Existing machine has a different grant.".into(),
                ));
            }
            None => {
                // End of year 9999. Unlike a temporary machine share, this
                // service lives with the space until explicitly revoked.
                let mut grant = MachineGrant::writer(253_402_300_799_000);
                grant.with_history = true;
                self.delegate_machine(writer, grant).await?;
                self.flush().await?;
            }
        }
        let status = self.checked_storage(
            self.inner
                .api
                .activate_publisher(self.id, writer, offer.placement, import)
                .await?,
        )?;
        if status.layout != Layout::Native || status.writer != Some(writer) {
            return Err(Error::Protocol(
                "native writer changed during activation".into(),
            ));
        }
        Ok(status)
    }
}

/// Report only identifiers already authenticated in the log. The server
/// cannot infer subtree visibility (for example, a folder moved to Trash).
/// Fork the verified tree, excluding provisional edits, and release the
/// mutation lock before traversal or network I/O.
pub(crate) async fn inventory(
    inner: &crate::inner::Inner,
    cell: &crate::inner::SpaceCell,
    seq: u64,
) -> Result<(), Error> {
    use crate::{NodeId, VersionId, keyring::keys::Deriver, tree::terr};
    use fsync_proto::{
        ids::NodeTag,
        native::{Inventory, PAGE, ProtectedFile},
    };
    use fsync_tree::{ROOT, kind};
    let (tree, head, keys) = {
        let st = cell.state.lock().await;
        let rec = cell.rec();
        if rec.seq != seq || rec.fault.is_some() || cell.confidentiality()? != Confidentiality::E2ee
        {
            return Ok(());
        }
        let epoch = cell
            .view()
            .and_then(|v| v.state.current_epoch())
            .ok_or(Error::KeyUnavailable)?;
        let keys = Deriver::new(inner)
            .epoch_keys(&cell.id, epoch)
            .ok_or(Error::KeyUnavailable)?;
        let tree = if let Some(tree) = &st.tree {
            tree.state.fork()
        } else {
            crate::tree::load_tree(inner, &cell.id, &rec, &keys)
                .await?
                .state
        };
        (tree, rec.head, keys)
    };
    let mut todo = vec![ROOT];
    let mut files = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    while let Some(parent) = todo.pop() {
        if !seen.insert(parent) {
            return Err(Error::Protocol("cyclic native inventory".into()));
        }
        let mut after = None::<(String, NodeId)>;
        loop {
            let rows = tree
                .children(
                    parent,
                    after.as_ref().map(|(n, id)| (n.as_str(), *id)),
                    PAGE,
                )
                .await
                .map_err(terr)?;
            let done = rows.len() < PAGE;
            let ids: Vec<_> = rows.iter().map(|(_, id)| *id).collect();
            let records = tree.records_by_id(&ids).await.map_err(terr)?;
            for ((name, id), item) in rows.into_iter().zip(records) {
                let item = item.ok_or(Error::NotFound)?;
                if item.parent != Some(parent)
                    || item.deleted
                    || item.moved_to.is_some()
                    || item.name.as_deref() != Some(&name)
                {
                    return Err(Error::Protocol("native inventory changed".into()));
                }
                match item.kind {
                    kind::FOLDER => todo.push(id),
                    kind::FILE => {
                        let winner = item
                            .winner()
                            .filter(|w| w.manifest_id.is_some())
                            .ok_or(Error::NotFound)?;
                        files.push(ProtectedFile {
                            tag: NodeTag(keys.stk.node_tag(&id.0)),
                            version: VersionId(winner.version_id),
                        });
                    }
                    kind::DOCUMENT | kind::MOUNT => {}
                    _ => return Err(Error::Protocol("unsupported inventory node".into())),
                }
                after = Some((name, id));
            }
            if done {
                break;
            }
        }
    }
    // Opaque order avoids disclosing how these files are grouped or named.
    files.sort_unstable_by_key(|f| f.tag);
    let mut after = None;
    for start in (0..files.len().max(1)).step_by(PAGE) {
        if cell.rec.borrow().seq != seq {
            return Ok(());
        }
        let end = (start + PAGE).min(files.len());
        let page = Inventory {
            seq,
            head,
            after,
            complete: end == files.len(),
            files: files[start..end].to_vec(),
        };
        if !inner.api.inventory(cell.id, &page).await? {
            break;
        }
        after = page.files.last().map(|f| f.tag);
    }
    Ok(())
}

fn damaged() -> Error {
    Error::InvalidArgument(
        "The protected file is incomplete, changed or belongs to another version.".into(),
    )
}

fn take<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], Error> {
    let (field, rest) = input.split_first_chunk::<N>().ok_or_else(damaged)?;
    *input = rest;
    Ok(*field)
}

impl crate::Node {
    fn protected_tag(&self) -> Result<[u8; 32], Error> {
        use crate::keyring::keys::Deriver;
        let cell = self.space.cell()?;
        cell.check_not_faulted()?;
        if cell.confidentiality()? != Confidentiality::E2ee {
            return Err(Error::InvalidArgument(
                "Expected an encrypted space.".into(),
            ));
        }
        let epoch = cell
            .view()
            .and_then(|v| v.state.current_epoch())
            .ok_or(Error::KeyUnavailable)?;
        let keys = Deriver::new(&self.space.inner)
            .epoch_keys(&cell.id, epoch)
            .ok_or(Error::KeyUnavailable)?;
        Ok(keys.stk.node_tag(&self.id.0))
    }

    /// The opaque name used by an encrypted native volume. Does not
    /// depend on the plaintext display name or containing directory.
    pub fn protected_filename(&self) -> Result<String, Error> {
        Ok(format!(
            "{}.fsync",
            fsync_proto::ids::NodeTag(self.protected_tag()?)
        ))
    }

    /// Read a copy of an encrypted native file using the locally verified
    /// version and keys. No network fallback or server decryption. Write to
    /// a temporary destination and publish it only after this returns Ok.
    pub async fn read_protected_to(
        &self,
        mut input: &[u8],
        sink: &mut (impl crate::ByteSink + ?Sized),
    ) -> Result<u64, Error> {
        use fsync_chunk::{
            ChunkId, Content, Manifest, SubManifest, edge_list, edges_hash, open_data_chunk,
        };
        use fsync_proto::native::MAGIC;
        if &take::<8>(&mut input)? != MAGIC
            || take::<16>(&mut input)? != self.space.id.0
            || take::<32>(&mut input)? != self.protected_tag()?
        {
            return Err(damaged());
        }
        let version = crate::VersionId(take(&mut input)?);
        let root = ChunkId(take(&mut input)?);
        let tree = self.prov().await?;
        let m = crate::versions::material(
            &self.space.inner,
            &self.space.id,
            &tree.state,
            self.id,
            version,
        )
        .await?;
        if root.0 != m.manifest_id.0 {
            return Err(damaged());
        }
        let mut chunks = std::collections::BTreeMap::new();
        let mut order = Vec::new();
        while !input.is_empty() {
            if order.len() > fsync_chunk::consts::MAX_EDGES {
                return Err(damaged());
            }
            let id = ChunkId(take(&mut input)?);
            let len = u32::from_be_bytes(take(&mut input)?) as usize;
            if len as u64 > fsync_chunk::consts::MAX_CHUNK_CIPHERTEXT {
                return Err(damaged());
            }
            let (bytes, rest) = input.split_at_checked(len).ok_or_else(damaged)?;
            if fsync_chunk::chunk_id(bytes) != id || chunks.insert(id, bytes).is_some() {
                return Err(damaged());
            }
            input = rest;
            order.push(id);
        }
        if order.first() != Some(&root) || edges_hash(&order[1..]) != m.edges_hash {
            return Err(damaged());
        }
        let get = |id: &ChunkId| chunks.get(id).copied().ok_or_else(damaged);
        let manifest =
            Manifest::open_root(&m.fk, &m.manifest_id, get(&root)?).map_err(|_| damaged())?;
        if manifest.size != m.size {
            return Err(damaged());
        }
        let mut subs = Vec::new();
        if let Content::Subs(refs) = &manifest.content {
            for r in refs {
                subs.push(SubManifest::open(r, get(&r.id)?).map_err(|_| damaged())?);
            }
        }
        fsync_chunk::validate(&manifest, &subs).map_err(|_| damaged())?;
        if edge_list(&manifest, &subs).map_err(|_| damaged())? != order[1..] {
            return Err(damaged());
        }
        let direct = match &manifest.content {
            Content::Inline(bytes) => {
                sink.write(bytes).await?;
                return Ok(m.size);
            }
            Content::Chunks(refs) => refs.as_slice(),
            Content::Subs(_) => &[],
        };
        for r in direct.iter().chain(subs.iter().flat_map(|s| s.refs.iter())) {
            let clear = open_data_chunk(r, get(&r.id)?).map_err(|_| damaged())?;
            sink.write(&clear).await?;
        }
        Ok(m.size)
    }
}
