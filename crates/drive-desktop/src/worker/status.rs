use super::*;

/// Rate samples use completed HTTP bodies, not Finder bytes. A cached read
/// produces no download traffic. Keep a short window to smooth chunk bursts.
pub(super) struct Rates {
    samples: std::collections::VecDeque<(Instant, u64, u64)>,
}
impl Default for Rates {
    fn default() -> Self {
        Self {
            samples: std::collections::VecDeque::from([(Instant::now(), 0, 0)]),
        }
    }
}
impl Rates {
    fn rate(&mut self, (up, down): (u64, u64)) -> (u64, u64) {
        let now = Instant::now();
        if self
            .samples
            .back()
            .is_none_or(|s| s.0.elapsed() >= Duration::from_millis(300))
        {
            self.samples.push_back((now, up, down));
        }
        while self.samples.len() > 1 && self.samples[0].0.elapsed() > Duration::from_secs(4) {
            self.samples.pop_front();
        }
        let (start, u, d) = self.samples[0];
        let secs = start.elapsed().as_secs_f64().max(0.4);
        (
            ((up - u) as f64 / secs) as u64,
            ((down - d) as f64 / secs) as u64,
        )
    }
}

impl Worker {
    pub(super) fn library(&self) -> Result<()> {
        let total = self.items.len();
        if total == 0 {
            self.output(
                json!({"event":"library","first":true,"last":true,"items":[],"revision":self.revision}),
            )?
        }
        for (n, batch) in self.items.chunks(512).enumerate() {
            self.output(
                json!({"event":"library","first":n==0,"last":(n+1)*512>=total,
                "items":batch,"revision":self.revision}),
            )?;
        }
        Ok(())
    }
    pub(super) fn activity(&self) -> Result<()> {
        self.output(json!({"event":"activity","items":self.db.activity()?}))?;
        Ok(())
    }
    pub(super) async fn maintenance(&mut self) -> Result<()> {
        if self.creds.requested.get() && !self.removed && self.phase != "login" {
            self.phase = "login";
            self.editor = None;
            self.cancel_transfer();
            self.cancel_finder();
            self.control.stop.set(true);
            self.detail = Some("Sign in again to resume sync. This device keeps its files.".into());
            self.items.clear();
            self.listing = None;
            self.mounts = Mounts::default();
            self.revision += 1;
            self.library()?;
        }
        // Warn about these before anyone disconnects.
        self.unsaved = match &self.conn {
            Some(sync) if self.stranded() => {
                if sync.status().pending_batches > 0 {
                    self.unsaved().await.ok()
                } else {
                    Some(0)
                }
            }
            _ => None,
        };
        if !matches!(self.phase, "folder" | "ready") {
            return Ok(());
        }
        if self.db.activity_changed() {
            self.activity()?;
        }
        self.start_scan()?;
        self.watch_usage()?;
        if let Some(s) = &self.conn {
            let status = s.status();
            if status.pending_batches > 0 || !status.blocked.is_empty() {
                // A full account blocks writes in other spaces as well.
                let writes = s.pending_writes().await?;
                self.pending=Value::Array(writes.iter().take(60).map(|(_, w)|json!({"id":w.intent,"name":w.label,"bytes":w.pending_bytes,
                    "state":w.state,"blocked":w.blocked.as_ref().map(|e|e.as_str()),"time":w.created_ms,
                    "cancellable":queue::cancellable(w),"recovery":w.recovery_only})).collect())
            } else {
                self.pending = json!([])
            }
        }
        Ok(())
    }
    pub(super) fn emit_status(&mut self, force: bool) -> io::Result<()> {
        let status = self.conn.as_ref().map(Sync::status).unwrap_or_default();
        self.emit_snapshot(force, status)
    }

    pub(super) fn emit_snapshot(
        &mut self,
        force: bool,
        status: fsync_client::Status,
    ) -> io::Result<()> {
        let account = self
            .db
            .profile()
            .map_err(|_| io::Error::other("Cannot open Drive settings"))?;
        let p = account.as_ref();
        let pending = status.pending_batches;
        let incomplete = !status.history_incomplete.is_empty();
        let update = self
            .home
            .as_ref()
            .is_some_and(|s| status.update_required.contains(&s.id()));
        let memory = !status.waiting_for_memory.is_empty();
        let engine = !status.document_errors.is_empty();
        let full = status.storage_full;
        let paused = p.is_some_and(|p| p.paused);
        let progress = self
            .transfer
            .as_ref()
            .map(TransferJob::progress)
            .or_else(|| {
                self.finder_jobs
                    .values()
                    .find_map(activity::FinderJob::progress)
            })
            .or_else(|| self.control.progress());
        let busy = self.scanning
            || self.exporting.is_some()
            || self.refreshing
            || self.linking
            || self.scheduled.is_some_and(|i| i <= Instant::now());
        let state = if self.removed {
            "removed"
        } else if self.creds.requested.get() {
            "login"
        } else if update {
            "update"
        } else if !status.faulted.is_empty() || !status.blocked.is_empty() {
            "blocked"
        } else if paused {
            "paused"
        } else if status.reset_at_ms.is_some()
            || memory
            || engine
            || full
            || self.detail.is_some() && status.online
        {
            "attention"
        } else if self.review.is_some() {
            "review"
        } else if !status.online {
            "offline"
        } else if progress.is_some() || pending > 0 {
            "syncing"
        } else if busy || self.waiting {
            "checking"
        } else if !self.issues.is_empty() || self.detail.is_some() {
            "attention"
        } else if self.last_good.is_none() {
            "checking"
        } else if incomplete {
            // History affects checkpoints. Keep the current transfer or
            // connectivity state visible while there is other work to do.
            "attention"
        } else {
            "synced"
        };
        let (upload, download) = self.rates.rate(self.network.totals());
        let mut device = None;
        let mut account_id = None;
        let mut approval = None;
        if let Some(sync) = self.conn.as_ref() {
            match sync.device_status() {
                AccountStatus::Ready {
                    device_id,
                    account_id: id,
                } => {
                    device = Some(device_id);
                    account_id = Some(id)
                }
                AccountStatus::PendingEnrollment {
                    code, fingerprint, ..
                } if self.phase == "pairing" => {
                    approval = Some(json!({"code":code,"fingerprint":fingerprint}))
                }
                _ => {}
            }
        }
        let space = self.home.as_ref().map(Space::id);
        let privacy = self.home.as_ref().and_then(|s| s.confidentiality().ok());
        let policy = self.conn.as_ref().and_then(|sync| sync.space_policy().ok());
        let detail = self.detail.as_deref().or_else(|| {
            if full {
                Some("This device is out of storage. Free some space and sync will continue.")
            } else if engine {
                Some("Sync could not read a document on this device. It will retry in a minute.")
            } else if memory {
                Some("Sync needs more memory to read a document. It will retry in a minute.")
            } else {
                incomplete.then_some(
                    "This device can’t verify all earlier changes or create checkpoints for affected spaces. Drive will retry. If this continues, save unsent changes and check your files on another device before pairing a fresh copy of Drive.",
                )
            }
        });
        let mut next = json!({
            "event":"status","phase":self.phase,"state":state,"detail":detail,
            "enrollmentRevision":self.enrollment_revision,
            "label":self.label,"name":p.map(|p|p.name.as_str()),"unverified":p.is_some_and(|p|p.unverified),
            "drive":self.site.as_ref().map(|s|&s.drive),"api":self.site.as_ref().map(|s|&s.api),
            "local":self.site.as_ref().is_some_and(|s|s.local),"provider":self.site.as_ref().and_then(|s|s.provider.as_ref()),
            "hasProfile":p.is_some(),"account":account_id,"device":device,"space":space,"approval":approval,
            "folder":p.and_then(|p|p.binding.as_ref().map(|b|&b.path)),
            "binding":p.and_then(|p|p.binding.as_ref()),
            "locations":p.map(|p|&p.locations),"locationIssues":self.location_issues,
            "selection":p.map(|p|&p.selection),"askBeforeDelete":p.is_some_and(|p|p.ask_before_delete),
            "online":status.online,"realtime":status.realtime,"paused":paused,"busy":busy,"progress":progress,"saving":self.transfer.is_some(),
            "pending":pending,"pendingBytes":status.pending_bytes,"queue":self.pending,
            "uploadRate":upload,"downloadRate":download,"verified":self.verified,"lastGood":self.last_good,
            "review":self.review,"issues":self.issues,"used":self.usage.map(|(used,_)|used),"quota":self.usage.map(|(_,quota)|quota),
        });
        next["finderRevision"] = json!(self.finder_revision);
        next["resetAt"] = json!(status.reset_at_ms);
        next["historyIncomplete"] = json!(status.history_incomplete);
        next["cancelling"] = json!(self.cancelling());
        next["unsaved"] = json!(self.unsaved);
        next["storage"] = json!({
            "confidentiality":privacy,
            "readableLogin":policy.is_some_and(|p| p.plaintext_login),
            "allowPlaintext":policy.is_some_and(|p| p.allow_plaintext),
            "allowEncrypted":policy.is_some_and(|p| p.allow_e2ee),
            "plaintextOnly":self.conn.as_ref().is_some_and(Sync::plaintext_only),
            "unlocking":self.phase == "ready" && self.pairing.is_some(),
        });
        if force || self.prev != next {
            self.prev = next;
            self.output(self.prev.clone())?;
        }
        Ok(())
    }
}
