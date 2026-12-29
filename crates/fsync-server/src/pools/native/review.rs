//! The check of an offered source. A large or slow tree takes longer than any
//! HTTP request, so one task lists it and keeps its progress in the database.
//! Every replica can report on a run, stop it, or start it again if the server
//! that ran it is gone. A review only lists. It never imports or grants.
use super::*;
use fsync_proto::native::{
    ImportPlan, ImportReview, QUICK_REVIEW_MS, ReviewCommand, ReviewState, SkippedItems,
};
use std::time::Duration;
use tokio::time::{Instant, sleep};
use tree::{Checked, Digest, Failure, Tally, Tree, Watch};

const REVIEW: &[u8] = b"native/review/1/";
/// How often a run saves its progress and notices that it was stopped.
const BEAT: Duration = Duration::from_secs(1);
/// A run without any sign of life for this long can be replaced.
const LOST_MS: Ms = 30_000;
/// How long to offer the result of a slow run to a reopened dialog.
const RECENT_MS: Ms = 15 * 60_000;
/// Keep trying for this long after the first failure that may pass.
const PATIENCE: Duration = Duration::from_secs(60);
/// Answer a small tree at once, without another round trip.
const PROMPT: Duration = Duration::from_millis(500);
/// Within the request timeout of clients that expect the plan itself.
const LEGACY: Duration = Duration::from_secs(45);

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    run: String,
    offer: Digest,
    placement: u64,
    started: Ms,
    seen: Ms,
    state: ReviewState,
    tally: Tally,
    plan: Option<ImportPlan>,
    reason: Option<String>,
}

/// What the owner is asked to approve, including its label and limit.
fn offer(space: &Space, source: &config::Import) -> Result<Digest, StoreError> {
    let mut hash = blake3::Hasher::new_derive_key("sync native import offer 1");
    hash.update(&source.fingerprint(space));
    serde_json::to_writer(&mut hash, &(&source.name, &source.initial_server_access))
        .map_err(|_| invalid("invalid import offer"))?;
    Ok(*hash.finalize().as_bytes())
}

impl Record {
    fn state(&self, now: Ms) -> ReviewState {
        if self.state == ReviewState::Running && now.saturating_sub(self.seen) > LOST_MS {
            return ReviewState::Interrupted;
        }
        self.state
    }

    fn elapsed(&self) -> u64 {
        self.seen.saturating_sub(self.started).max(0) as u64
    }

    /// Starting over would only repeat a long wait for the same answer.
    fn recent(&self, now: Ms) -> bool {
        self.state == ReviewState::Ready
            && self.elapsed() >= QUICK_REVIEW_MS
            && now.saturating_sub(self.seen) < RECENT_MS
    }

    fn view(self, space: Space, name: &str, now: Ms) -> ImportReview {
        ImportReview {
            space_id: SpaceId(space),
            name: name.to_owned(),
            state: self.state(now),
            elapsed_ms: self.elapsed(),
            id: self.run,
            files: self.tally.files,
            folders: self.tally.folders,
            bytes: self.tally.bytes,
            skipped: (self.tally.skipped.into_iter())
                .map(|(name, count)| SkippedItems { name, count })
                .collect(),
            plan: self.plan,
            reason: self.reason,
        }
    }
}

/// The last run, unless the offer or the storage has changed since.
fn load(
    tx: &mut (impl ReadTx + ?Sized),
    space: &Space,
    source: &config::Import,
    placement: u64,
) -> Result<Option<Record>, StoreError> {
    let offer = offer(space, source)?;
    Ok(get::<Record>(tx, REVIEW, space)?.filter(|r| r.offer == offer && r.placement == placement))
}

fn placement(tx: &mut (impl ReadTx + ?Sized), space: &Space) -> Result<u64, StoreError> {
    Ok(get::<State>(tx, STATE, space)?
        .unwrap_or_default()
        .placement)
}

/// Whether the owner has seen this exact plan. The first publication lists
/// the source again under its lease before it imports anything.
pub(super) fn approved(
    tx: &mut (impl ReadTx + ?Sized),
    space: &Space,
    source: &config::Import,
    placement: u64,
    plan: &ImportPlan,
) -> Result<bool, StoreError> {
    Ok(load(tx, space, source, placement)?
        .is_some_and(|r| r.state == ReviewState::Ready && r.plan.as_ref() == Some(plan)))
}

/// A run without its record stops at the next beat.
pub(super) fn forget(tx: &mut (impl WriteTx + ?Sized), space: &Space) -> Result<(), StoreError> {
    tx.delete(Table::Host, &[REVIEW, space].concat())
}

/// The part of a review the operator needs to help the owner.
#[derive(Serialize)]
pub struct Outline {
    state: ReviewState,
    items: u64,
    reason: Option<String>,
}

pub(super) fn outline(
    tx: &mut (impl ReadTx + ?Sized),
    space: &Space,
    source: &config::Import,
    now: Ms,
) -> Result<Option<Outline>, StoreError> {
    let placement = placement(tx, space)?;
    Ok(load(tx, space, source, placement)?.map(|r| Outline {
        state: r.state(now),
        items: r.tally.files + r.tally.folders,
        reason: r.reason,
    }))
}

fn authorized(
    st: &AppState,
    tx: &mut dyn ReadTx,
    principal: &Principal,
    space: Space,
) -> ApiResult<(config::Import, u64)> {
    let auth = authorize_space(&st.chains, tx, principal, space, Need::Owner, st.now_ms())?;
    require_plain(tx, &space, &auth)?;
    require_primary(st, tx, principal, auth.space.owner)?;
    let source =
        adoption::require_review(st, tx, &space, &auth, true)?.ok_or_else(ApiError::not_found)?;
    Ok((source, placement(tx, &space)?))
}

/// The progress or the result of the last run.
pub(crate) async fn progress(
    st: &AppState,
    principal: Principal,
    space: Space,
) -> ApiResult<ImportReview> {
    let ctx = st.clone();
    run_read(st.meta.clone(), move |tx| {
        let (source, placement) = authorized(&ctx, tx, &principal, space)?;
        let last = load(tx, &space, &source, placement)?.ok_or_else(ApiError::not_found)?;
        Ok(last.view(space, &source.name, ctx.now_ms()))
    })
    .await
}

/// Wait for a run to end, but never longer than `limit`.
async fn settled(
    st: &AppState,
    principal: Principal,
    space: Space,
    limit: Duration,
) -> ApiResult<ImportReview> {
    let deadline = Instant::now() + limit;
    let mut pause = Duration::from_millis(20);
    loop {
        let review = progress(st, principal.clone(), space).await?;
        if review.state != ReviewState::Running || Instant::now() + pause > deadline {
            return Ok(review);
        }
        tokio::select! {
            () = sleep(pause) => {}
            () = st.coordination.draining() => return Ok(review),
        }
        pause = (pause * 2).min(BEAT);
    }
}

pub(crate) async fn command(
    st: &AppState,
    principal: Principal,
    space: Space,
    command: ReviewCommand,
) -> ApiResult<ImportReview> {
    request(st, principal, space, command, PROMPT).await
}

/// The plan itself, for clients from before a review reported its progress.
/// A retry joins the run which the first request started.
pub(crate) async fn review(
    st: &AppState,
    principal: Principal,
    space: Space,
) -> ApiResult<ImportPlan> {
    let review = request(st, principal, space, ReviewCommand::Start, LEGACY).await?;
    match (review.state, review.plan) {
        (ReviewState::Ready, Some(plan)) => Ok(plan),
        (ReviewState::Running | ReviewState::Interrupted, _) => Err(ApiError::unavailable()
            .detail("Drive is still checking the files. Try again to see the result.")),
        _ => Err(ApiError::invalid(
            review
                .reason
                .unwrap_or_else(|| Failure::Stopped.reason().into()),
        )),
    }
}

async fn request(
    st: &AppState,
    principal: Principal,
    space: Space,
    command: ReviewCommand,
    limit: Duration,
) -> ApiResult<ImportReview> {
    let run = hex::encode(crate::ids::random_bytes::<16>().map_err(|_| ApiError::unavailable())?);
    let (ctx, who) = (st.clone(), principal.clone());
    let started = run_write(st.meta.clone(), move |tx| {
        let (source, placement) = authorized(&ctx, tx, &who, space)?;
        let now = ctx.now_ms();
        let last = load(tx, &space, &source, placement)?;
        match &command {
            ReviewCommand::Cancel { id } => {
                let mut last = last
                    .filter(|r| r.run == *id)
                    .ok_or_else(ApiError::not_found)?;
                if last.state == ReviewState::Running {
                    last.state = ReviewState::Cancelled;
                    last.reason = Some(Failure::Stopped.reason().into());
                    put(tx, REVIEW, &space, &last)?;
                }
                return Ok(None);
            }
            ReviewCommand::Start if last.as_ref().is_some_and(|r| r.recent(now)) => {
                return Ok(None);
            }
            _ if last.is_some_and(|r| r.state(now) == ReviewState::Running) => return Ok(None),
            _ => {}
        }
        put(
            tx,
            REVIEW,
            &space,
            &Record {
                run: run.clone(),
                offer: offer(&space, &source)?,
                placement,
                started: now,
                seen: now,
                state: ReviewState::Running,
                tally: Tally::default(),
                plan: None,
                reason: None,
            },
        )?;
        Ok::<_, ApiError>(Some(Job {
            st: ctx.clone(),
            space,
            source,
            placement,
            run: run.clone(),
        }))
    })
    .await?;
    if let Some(job) = started {
        // The request may end first. The run belongs to the space.
        crate::runtime::spawn(job.run());
    }
    settled(st, principal, space, limit).await
}

#[derive(Default)]
struct Attempts {
    watch: Watch,
    /// Why the current attempt is not the first one.
    note: std::sync::Mutex<Option<&'static str>>,
}

impl Attempts {
    fn note(&self) -> std::sync::MutexGuard<'_, Option<&'static str>> {
        self.note
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Ends the listing with the task that reports it, however that task ends.
struct Leash(Arc<Attempts>);

impl Drop for Leash {
    fn drop(&mut self) {
        self.0.watch.stop();
    }
}

struct Job {
    st: AppState,
    space: Space,
    source: config::Import,
    placement: u64,
    run: String,
}

fn reason(failure: Failure) -> &'static str {
    match failure {
        Failure::Lease => {
            "An earlier check of this source is still stopping. Wait a moment, then check again."
        }
        Failure::Changed => {
            "Files keep changing during the check. Pause the programs that write here, then check again."
        }
        Failure::Incomplete => {
            "The listing was incomplete. The source may contain a link, a special file or a name that Drive can’t import. Ask the host to check it, then try again."
        }
        failure => failure.reason(),
    }
}

impl Job {
    async fn run(self) {
        let attempts = Arc::new(Attempts::default());
        let _leash = Leash(attempts.clone());
        let mut work = {
            let (st, space, source) = (self.st.clone(), self.space, self.source.clone());
            let (placement, attempts) = (self.placement, attempts.clone());
            tokio::task::spawn_blocking(move || {
                tokio::runtime::Handle::current()
                    .block_on(survey(&st, space, &source, placement, &attempts))
            })
        };
        let outcome = loop {
            tokio::select! {
                finished = &mut work => break finished.unwrap_or(Err(Failure::Unavailable)),
                () = self.st.coordination.draining() => {
                    // Another server, or this one after its restart, can
                    // start over without waiting for the run to look lost.
                    let _ = self.save(|r| r.state = ReviewState::Interrupted).await;
                    return;
                }
                () = sleep(BEAT) => {
                    let (tally, note) = (attempts.watch.tally(), *attempts.note());
                    let saved = self.save(move |r| {
                        r.tally = tally.clone();
                        r.reason = note.map(Into::into);
                    });
                    // A short database outage does not end a long listing.
                    if matches!(saved.await, Ok(false)) {
                        return;
                    }
                }
            }
        };
        let tally = attempts.watch.tally();
        for _ in 0..LOST_MS / 1_000 {
            let (tally, outcome) = (tally.clone(), outcome.clone());
            let saved = self.save(move |r| {
                r.tally = tally.clone();
                (r.state, r.plan, r.reason) = match &outcome {
                    Ok(plan) => (ReviewState::Ready, Some(plan.clone()), None),
                    Err(e) => (ReviewState::Failed, None, Some(reason(*e).into())),
                };
            });
            if saved.await.is_ok() {
                return;
            }
            sleep(BEAT).await;
        }
    }

    /// Update this run. False means it was stopped, replaced or withdrawn.
    async fn save(
        &self,
        change: impl Fn(&mut Record) + Send + 'static,
    ) -> Result<bool, StoreError> {
        let (st, space, placement) = (self.st.clone(), self.space, self.placement);
        let (run, offered) = (self.run.clone(), offer(&space, &self.source)?);
        run_write(self.st.meta.clone(), move |tx| {
            let current = get::<Record>(tx, REVIEW, &space)?
                .filter(|r| r.run == run && r.state == ReviewState::Running);
            let Some(mut record) = current else {
                return Ok(false);
            };
            let same = match st.pools.imports.resolve(tx, &space)? {
                Some(source) => offer(&space, &source)? == offered,
                None => false,
            };
            if !same || self::placement(tx, &space)? != placement {
                forget(tx, &space)?;
                return Ok(false);
            }
            record.seen = st.now_ms();
            change(&mut record);
            put(tx, REVIEW, &space, &record)?;
            Ok(true)
        })
        .await
    }
}

/// List the source, and start over after a failure that may pass by itself,
/// such as a share that reconnects or an earlier run that is still stopping.
async fn survey(
    st: &AppState,
    space: Space,
    source: &config::Import,
    placement: u64,
    attempts: &Attempts,
) -> Checked<ImportPlan> {
    let target = Target {
        pool: pool_id(&source.pool),
        space,
    };
    let bucket = st
        .pools
        .backends
        .get(&target.pool)
        .is_some_and(|pool| pool.is_bucket());
    let mut failed = None;
    let mut pause = Duration::from_secs(1);
    loop {
        attempts.watch.check()?;
        // Each attempt opens the source again, so it also checks that this
        // is the same tree and holds the lock only while it lists.
        let attempt = async {
            let tree =
                Tree::open_at(st, target, tree::Known::First(placement), Some(source)).await?;
            let snapshot = tree.survey(&attempts.watch).await?;
            adoption::plan(space, source, placement, tree.identity(), &snapshot)
        };
        let failure = match attempt.await {
            Err(e @ (Failure::Unavailable | Failure::Changed | Failure::Lease)) => e,
            // A bucket reports an interrupted listing this way. On a disk
            // it means an item that cannot be imported.
            Err(Failure::Incomplete) if bucket => Failure::Unavailable,
            outcome => return outcome,
        };
        if failed.get_or_insert_with(Instant::now).elapsed() > PATIENCE {
            return Err(failure);
        }
        *attempts.note() = Some(match failure {
            Failure::Lease => "Waiting for an earlier check to stop.",
            Failure::Changed => "Files changed during the check. Checking again.",
            _ => "The source did not respond. Trying again.",
        });
        attempts.watch.restore(Tally::default());
        let resume = Instant::now() + pause;
        while Instant::now() < resume {
            attempts.watch.check()?;
            sleep(Duration::from_millis(100)).await;
        }
        pause = (pause * 2).min(Duration::from_secs(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_recent_slow_result_is_reused_and_a_silent_run_is_replaced() {
        let slow = QUICK_REVIEW_MS as Ms;
        let ready = |started, seen| Record {
            run: "run".into(),
            offer: [0; 32],
            placement: 0,
            started,
            seen,
            state: ReviewState::Ready,
            tally: Tally::default(),
            plan: None,
            reason: None,
        };
        assert!(ready(0, slow).recent(slow));
        assert!(!ready(1, slow).recent(slow));
        assert!(ready(0, slow).recent(slow + RECENT_MS - 1));
        assert!(!ready(0, slow).recent(slow + RECENT_MS));
        // Clocks of two servers can disagree.
        assert_eq!(ready(5, 0).elapsed(), 0);

        let mut run = ready(0, slow);
        run.state = ReviewState::Running;
        assert!(!run.recent(slow));
        assert_eq!(run.state(slow + LOST_MS), ReviewState::Running);
        assert_eq!(run.state(slow + LOST_MS + 1), ReviewState::Interrupted);
        run.state = ReviewState::Cancelled;
        assert_eq!(run.state(slow + LOST_MS + 1), ReviewState::Cancelled);
    }
}
