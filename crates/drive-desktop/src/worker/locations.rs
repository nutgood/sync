//! Pair explicit file-picker selections with fresh Drive nodes. Each location
//! has independent merge bases, but uses the account's one replica and outbox.
use super::*;
use crate::{
    disk::{Binding, Candidate, fold, usable},
    index::{Base, Location},
    mirror::options,
};
use fsync_tree::ROOT;

pub(super) struct Plan {
    candidate: Candidate,
    token: String,
    expires: Instant,
}

fn bindings(p: &Profile) -> Vec<Binding> {
    p.binding
        .iter()
        .chain(p.locations.iter().map(|l| &l.binding))
        .cloned()
        .collect()
}

impl Worker {
    pub(super) fn preview_location(&mut self, id: u64, path: PathBuf) -> Result<()> {
        self.phase_is(&["ready"])?;
        if self.transfer.is_some() || self.profile()?.paused {
            return Err(message(
                "Resume sync and wait for the current transfer before adding a location.",
            ));
        }
        let others = bindings(&self.profile()?);
        let data = self.data.clone();
        self.link_plan = None;
        self.linking = true;
        let tx = self.tx.clone();
        tokio::task::spawn_local(async move {
            let result =
                tokio::task::spawn_blocking(move || Root::inspect_location(&path, &data, &others))
                    .await;
            let _ = tx.send(Notice::Previewed(
                id,
                result.map_err(Error::from).and_then(|v| v),
            ));
        });
        Ok(())
    }

    pub(super) fn location_preview(&mut self, candidate: Candidate) -> Result<Value> {
        self.phase_is(&["ready"])?;
        let token = hex::encode(crate::random::<20>()?);
        let base = candidate
            .path
            .file_name()
            .and_then(|p| p.to_str())
            .ok_or(Error::Detached)?;
        let base = base.trim_start_matches('.');
        let mut name = base.to_owned();
        let names: std::collections::BTreeSet<_> = self
            .items
            .iter()
            .filter(|i| i.parent == ROOT)
            .map(|i| fold(&i.path))
            .collect();
        for i in 1.. {
            if !names.contains(&fold(&name)) {
                break;
            }
            let (stem, suffix) = if candidate.folder {
                (base, "")
            } else {
                base.rfind('.')
                    .map_or((base, ""), |index| base.split_at(index))
            };
            name = format!("{stem} ({i}){suffix}");
        }
        let result = json!({"selection":candidate, "token":token, "name":name});
        self.link_plan = Some(Plan {
            candidate,
            token,
            expires: Instant::now() + Duration::from_secs(600),
        });
        Ok(result)
    }

    pub(super) fn add_location(&mut self, id: u64, token: String, name: String) -> Result<()> {
        self.require_idle()?;
        if !usable(&name) {
            return Err(message("Choose a name Finder can display."));
        }
        let plan = self
            .link_plan
            .take()
            .filter(|plan| plan.token == token && Instant::now() < plan.expires)
            .ok_or_else(|| message("Review the files again before syncing."))?;
        let space = self.space()?.clone();
        let transfer = self.session()?.transfer();
        self.transfer = Some(TransferJob {
            upload: true,
            path: name.clone(),
            transfer: transfer.clone(),
            total: Rc::new(std::cell::Cell::new(plan.candidate.bytes)),
        });
        self.linking = true;
        let db = self.db.clone();
        let data = self.data.clone();
        let tx = self.tx.clone();
        tokio::task::spawn_local(async move {
            let result = attach(&db, &space, data, plan.candidate, name, transfer).await;
            let _ = tx.send(Notice::Linked(id, result.map(|node| json!({"node":node}))));
        });
        Ok(())
    }
    pub(super) fn change_location(&mut self, id: NodeId, paused: Option<bool>) -> Result<()> {
        self.phase_is(&["ready"])?;
        self.folder_is_free()?;
        if self.transfer.is_some() {
            return Err(message("Wait for the current transfer to finish."));
        }
        if let Some(paused) = paused {
            let mut p = self.profile()?;
            p.locations
                .iter_mut()
                .find(|l| l.id == id)
                .ok_or(Error::Changed)?
                .paused = paused;
            self.db.configure(&p)?;
        } else {
            let old = self
                .profile()?
                .locations
                .into_iter()
                .find(|loc| loc.id == id)
                .ok_or(Error::Changed)?;
            self.db.stop_location(id)?;
            if let Ok(root) = Root::open(old.binding) {
                let _ = root.release();
            }
        }
        self.control.withdraw(Some(id));
        if self.review.as_ref().is_some_and(|r| r.location == Some(id)) {
            self.review = None;
        }
        self.location_issues.remove(&id);
        self.schedule(Duration::ZERO);
        Ok(())
    }
}

pub(crate) async fn attach(
    db: &Index,
    space: &Space,
    data: PathBuf,
    candidate: Candidate,
    name: String,
    transfer: fsync_client::Transfer,
) -> Result<NodeId> {
    cloud::require_ready(space)?;
    let p = db.profile()?.ok_or(Error::Detached)?;
    if p.paused || p.space != Some(space.id()) || p.binding.is_none() || !usable(&name) {
        return Err(Error::Detached);
    }
    let listing = space.directory().await?;
    let mut cursor = None::<(String, NodeId)>;
    let key = fold(&name);
    loop {
        let page = listing
            .children(
                ROOT,
                cursor.as_ref().map(|(name, id)| (name.as_str(), *id)),
                512,
            )
            .await?;
        if page.iter().any(|i| fold(&i.name) == key) {
            return Err(message(
                "An item with this name already exists. Choose another name in My drive.",
            ));
        }
        if page.len() < 512 {
            break;
        }
        cursor = page.into_iter().last().map(|i| (i.name, i.id));
    }
    let parent = cloud::node(space, ROOT).await?;
    let others = bindings(&p);
    let root = tokio::task::spawn_blocking(move || {
        if Root::inspect_location(&candidate.path, &data, &others)? != candidate {
            return Err(message(
                "The selection changed. Review the current files before syncing.",
            ));
        }
        Root::bind_location(&candidate)
    })
    .await??;
    struct Pending<'a>(Option<&'a Root>);
    impl Drop for Pending<'_> {
        fn drop(&mut self) {
            if let Some(root) = self.0 {
                let _ = root.release();
            }
        }
    }
    let mut guard = Pending(Some(&root));
    root.check()?;
    let (id, base) = if let Some(path) = &root.binding.only {
        let scan = root.scan().await?;
        let stamp = *scan.files.get(path).ok_or(Error::Changed)?;
        let (source, digest) = root.upload(path, stamp)?;
        let (node, version) = transfer
            .run(parent.create_file_streaming_with_version(
                &name,
                source,
                options(path, stamp, None),
            ))
            .await?;
        (
            node.id(),
            Some(Base {
                id: node.id(),
                path: path.clone(),
                stamp,
                version: Some(version),
                hash: Some(digest.value()?),
                frontier: None,
            }),
        )
    } else {
        (transfer.run(parent.create_folder(&name)).await?.id(), None)
    };
    db.add_location(
        Location {
            id,
            name,
            binding: root.binding.clone(),
            paused: false,
        },
        base.as_ref(),
    )?;
    guard.0 = None;
    Ok(id)
}

pub(crate) async fn scan(
    db: Rc<Index>,
    sync: Sync,
    space: Space,
    control: Rc<Control>,
) -> Result<Outcome> {
    let profile = db.profile()?.ok_or(Error::Detached)?;
    let binding = profile.binding.ok_or(Error::Detached)?;
    let mut changed = false;
    let main = match Root::open(binding) {
        Ok(root) => {
            Mirror {
                root,
                db: db.clone(),
                sync: sync.clone(),
                space: space.clone(),
                control: control.clone(),
            }
            .run()
            .await
        }
        Err(e) => Err(e),
    };
    let mut out = match main {
        Ok(out) => out,
        // Other locations don't depend on the state of this folder. They do
        // depend on the space, its index and the connection.
        Err(Error::Changed) if !profile.locations.is_empty() && !control.stop.get() => {
            changed = true;
            Outcome::default()
        }
        Err(e @ (Error::Detached | Error::Io(_) | Error::Message(_)))
            if !profile.locations.is_empty() =>
        {
            cloud::require_ready(&space)?;
            let bases = if matches!(e, Error::Detached) {
                BTreeMap::new()
            } else {
                db.bases()?
            };
            let cloud = Cloud::read(&sync, &space, &profile.selection, &bases).await?;
            Outcome {
                items: cloud.items.into_values().collect(),
                listing: Some(cloud.listing),
                issues: vec![Issue {
                    path: "Drive".into(),
                    reason: e.public(),
                }],
                ..Default::default()
            }
        }
        Err(e) => return Err(e),
    };
    let mut local_ids = std::collections::BTreeSet::new();
    let linked: std::collections::BTreeSet<_> = profile.locations.iter().map(|l| l.id).collect();
    for loc in profile.locations.iter().filter(|l| !l.paused) {
        if control.stop.get() {
            return Err(Error::Changed);
        }
        let mut report = match Root::open(loc.binding.clone()) {
            Ok(root) => {
                Mirror {
                    root,
                    db: db.scoped(loc),
                    sync: sync.clone(),
                    space: space.clone(),
                    control: control.clone(),
                }
                .run()
                .await
            }
            Err(e) => Err(e),
        };
        let name = out
            .items
            .iter()
            .find(|i| i.id == loc.id)
            .map_or(loc.name.as_str(), |i| i.path.as_str());
        let display = |path: &str| {
            if loc.binding.only.as_deref() == Some(path) {
                name.to_owned()
            } else {
                format!("{name}/{path}")
            }
        };
        match &mut report {
            Ok(r) => {
                if loc.binding.only.is_none() {
                    local_ids.insert(loc.id);
                }
                local_ids.extend(r.items.iter().filter(|i| i.local).map(|i| i.id));
                out.more |= r.more;
                out.waiting |= r.waiting;
                out.verified += r.verified;
                if let Some(issue) = r.issues.first() {
                    out.locations.insert(loc.id, issue.reason.clone());
                }
                for issue in r
                    .issues
                    .drain(..)
                    .take(100usize.saturating_sub(out.issues.len()))
                {
                    out.issues.push(Issue {
                        path: display(&issue.path),
                        reason: issue.reason,
                    });
                }
                if let Some(mut review) = r.review.take() {
                    for path in &mut review.paths {
                        *path = display(path);
                    }
                    out.locations.insert(
                        loc.id,
                        "Review local deletions before syncing them to Drive.".into(),
                    );
                    out.review.get_or_insert(review);
                }
            }
            Err(Error::Changed) => out.waiting = true,
            Err(e) => {
                out.locations.insert(loc.id, e.public());
                out.issues.push(Issue {
                    path: name.into(),
                    reason: e.public(),
                });
            }
        }
    }
    if changed {
        // Check the main folder again soon. Keep showing the last result.
        return Err(Error::Changed);
    }
    for item in &mut out.items {
        if linked.contains(&item.top) {
            item.linked = true;
            item.local = local_ids.contains(&item.id);
        }
    }
    Ok(out)
}
