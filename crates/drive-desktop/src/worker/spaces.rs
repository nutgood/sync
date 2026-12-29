//! Storage choice and optional in-place vault enrollment. The SDK verifies
//! existing roots. Operator defaults only apply when a home is first created.
use super::*;
use fsync_client::{Confidentiality, ImportPlan, ReviewCommand, SpaceId};
use fsync_tree::ROOT;

/// What to read about a space's external storage.
pub(super) enum Inspection {
    Status,
    /// Wait for the complete check of an offered source.
    Plan(SpaceId),
    /// Start, stop or follow that check.
    Review(SpaceId, Option<ReviewCommand>),
}

impl Worker {
    pub(super) async fn needs_readable_consent(&self) -> Result<bool> {
        let sync = self.session()?;
        let policy = sync.space_policy()?;
        if !policy.allow_plaintext {
            return Ok(false);
        }
        let Some(opts) = sync.sign_in_options().await? else {
            return Ok(false);
        };
        Ok(opts.existing_home.unwrap_or(opts.policy.home) == Confidentiality::Plaintext)
    }

    pub(super) async fn open_readable(&mut self) -> Result<()> {
        self.phase_is(&["storage"])?;
        let mut p = self.profile()?;
        p.readable_home = true;
        self.db.configure(&p)?;
        if !p.has_primary {
            let sync = self.session()?;
            if !sync.offer_plaintext_sign_in().await? {
                // This operator uses normal device enrollment in both modes.
                self.phase = "device";
                return Ok(());
            }
            sync.sign_in_plaintext().await?;
        }
        self.phase = "opening";
        self.activate().await
    }

    fn readable_session(&self) -> Result<&Sync> {
        self.phase_is(&["ready"])?;
        let sync = self.session()?;
        if !sync.plaintext_only() {
            return Err(message("Encrypted spaces are already unlocked."));
        }
        Ok(sync)
    }

    pub(super) async fn unlock_spaces(&mut self) -> Result<Value> {
        let sync = self.readable_session()?;
        if !sync.space_policy()?.allow_e2ee {
            return Err(message("This server does not allow encrypted spaces."));
        }
        // Return sensitive values only to this explicit command, never in
        // status, persistent history, system notifications or the Finder API.
        if let Some(key) = sync.master_key_ceremony() {
            // As in Drive on the web, the FSMK1 prefix is group 1. The
            // protocol's challenge indices start at the first payload group.
            return Ok(json!({"backup":key.text,"groups":key.ask_groups.map(|n| n+1)}));
        }
        if self.profile()?.paused {
            return Err(message("Resume sync to request device approval."));
        }
        let request = match sync.pending_upgrade() {
            Some(request) => request,
            None => sync.request_enrollment(KeyChoice::Primary).await?,
        };
        if self.pairing.is_none() {
            self.wait_for_approval()?;
        }
        Ok(json!({"code":request.code,"fingerprint":request.fingerprint}))
    }

    pub(super) async fn cancel_unlock(&mut self) -> Result<()> {
        // Forget the request here without the network. It may be unreachable,
        // and paused sync must not keep the person waiting.
        let sync = self.readable_session()?.clone();
        let request = sync.withdraw_enrollment().await?;
        if let Some(task) = self.pairing.take() {
            task.abort();
        }
        if !sync.plaintext_only() {
            // Another device approved it first.
            return self.approved().await;
        }
        if let Some(id) = request {
            let net = self.network.clone();
            tokio::task::spawn_local(async move {
                // Best effort. An unanswered request expires on the server.
                let devices = sync.devices();
                let _ = net.resumable(async || devices.decline(&id).await).await;
            });
        }
        self.detail = None;
        Ok(())
    }

    pub(super) async fn confirm_backup(&mut self, answers: Vec<(u8, String)>) -> Result<()> {
        let sync = self.readable_session()?;
        let answers: Vec<_> = answers
            .into_iter()
            .map(|(n, value)| {
                if !(2..=16).contains(&n) {
                    return Err(message(
                        "Enter both numbered groups from your recovery file.",
                    ));
                }
                Ok((n - 1, value))
            })
            .collect::<Result<_>>()?;
        match sync.confirm_master_key(&answers).await {
            Err(fsync_client::Error::InvalidArgument(_)) => {
                return Err(message(
                    "Those groups didn’t match. Try again with the new group numbers.",
                ));
            }
            result => result?,
        }
        self.approved().await
    }

    // The UI names a space by its projected root. Unknown item IDs usually
    // fall through to My Drive for file operations. Never allow that fallback
    // to redirect a permission change.
    pub(super) fn storage_target(&self, root: NodeId, expected: Option<SpaceId>) -> Result<Space> {
        self.phase_is(&["ready"])?;
        if self.profile()?.paused {
            return Err(message("Resume sync to check external storage."));
        }
        let target = self.target(root, false)?;
        if target.node != ROOT || expected.is_some_and(|id| id != target.space.id()) {
            return Err(Error::Changed);
        }
        Ok(target.space)
    }

    /// A slow status read or import inventory must not block Finder requests.
    pub(super) fn inspect_storage(
        &self,
        id: u64,
        root: NodeId,
        inspection: Inspection,
    ) -> Result<()> {
        let expected = match &inspection {
            Inspection::Status => None,
            Inspection::Plan(space) | Inspection::Review(space, _) => Some(*space),
        };
        let space = self.storage_target(root, expected)?;
        let tx = self.tx.clone();
        tokio::task::spawn_local(async move {
            let result = match inspection {
                Inspection::Plan(_) => space
                    .review_native()
                    .await
                    .map(|plan| json!({"plan": plan}))
                    .map_err(Error::from),
                Inspection::Review(_, command) => space
                    .import_review(command)
                    .await
                    .map(|review| json!({"review": review}))
                    .map_err(Error::from),
                Inspection::Status => match space.storage_status().await {
                    Ok(status) => Ok(json!({"publication": status})),
                    // Older Sync servers have no storage endpoint.
                    Err(fsync_client::Error::Server {
                        code: fsync_client::ProtoErrorCode::NotFound,
                        ..
                    }) => Ok(json!({})),
                    Err(e) => Err(Error::from(e)),
                },
            };
            let _ = tx.send(Notice::StorageRead(id, root, space.id(), result));
        });
        Ok(())
    }

    pub(super) async fn enable_native(
        &mut self,
        root: NodeId,
        expected: SpaceId,
        plan: Option<ImportPlan>,
    ) -> Result<Value> {
        self.require_idle()?;
        let space = self.storage_target(root, Some(expected))?;
        let publication = if let Some(plan) = plan {
            space.adopt_native(plan).await?
        } else {
            space.enable_native().await?
        };
        self.schedule(Duration::ZERO);
        self.refresh(false)?;
        Ok(json!({"publication": publication}))
    }

    pub(super) async fn new_space(&mut self, name: String, mode: Confidentiality) -> Result<Value> {
        self.phase_is(&["ready"])?;
        if self.profile()?.paused {
            return Err(message("Resume sync before creating a space."));
        }
        let name = name.trim();
        if !crate::disk::usable(name) || name.eq_ignore_ascii_case(client::HOME) {
            return Err(message("Choose a valid and distinct space name."));
        }
        let space = self
            .session()?
            .create_space_with_confidentiality(name, mode)
            .await?;
        self.schedule(Duration::ZERO);
        self.refresh(false)?;
        Ok(json!({"node":crate::mounts::root_id(space.id())}))
    }
}
