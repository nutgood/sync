//! Storage choice and optional in-place vault enrollment. The SDK verifies
//! existing roots. Operator defaults only apply when a home is first created.
use super::*;
use fsync_client::Confidentiality;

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
        let sync = self.readable_session()?;
        if sync.pending_upgrade().is_some() {
            sync.cancel_enrollment().await?;
        }
        if let Some(task) = self.pairing.take() {
            task.abort();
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

    pub(super) async fn new_space(&mut self, name: String, mode: Confidentiality) -> Result<Value> {
        self.phase_is(&["ready"])?;
        if self.profile()?.paused {
            return Err(message("Resume sync before creating a space."));
        }
        let name = name.trim();
        if !crate::disk::usable(name) || name.eq_ignore_ascii_case(client::HOME) {
            return Err(message(
                "Choose a distinct space name that Finder can display.",
            ));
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
