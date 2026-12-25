//! Network admission for server-readable uploads. We buffer a bounded part
//! per slot. A slow connection must never consume a metadata or read slot.
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use axum::extract::{Path, Request, State};
use axum::http::header;
use axum::response::Response;
use axum::routing::put;
use axum::{Extension, Router};
use fsync_proto::ErrorCode;
use fsync_proto::filesystem::{Access, IN_FLIGHT, PART, Reply, UploadAttempt};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use super::routes::principal;
use super::transfer::Gates;
use super::uploads::Part;
use crate::auth::{authenticate_session_headers, session::lookup_session};
use crate::error::{ApiError, ApiResult};
use crate::http::{json, storage::Upload};
use crate::state::AppState;

// A quarter of slots at every level remain available for missing prefixes.
// Keep these separate from encrypted object spooling (no scratch files).
pub(super) struct Slots<const N: usize> {
    active: Arc<Semaphore>,
    queue: Semaphore,
    waiting: Semaphore,
}
impl<const N: usize> Default for Slots<N> {
    fn default() -> Self {
        Self {
            active: Arc::new(Semaphore::new(N)),
            queue: Semaphore::new(N),
            waiting: Semaphore::new(3 * N / 4),
        }
    }
}

impl<const N: usize> Slots<N> {
    /// Allow a short, bounded FIFO queue as the last part of a previous
    /// transfer is being flushed. Queued requests do not read their bodies.
    async fn enter(&self) -> ApiResult<OwnedSemaphorePermit> {
        if let Ok(permit) = self.active.clone().try_acquire_owned() {
            return Ok(permit);
        }
        let _position = self.queue.try_acquire().map_err(|_| busy())?;
        self.active
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| busy())
    }
}

fn busy() -> ApiError {
    ApiError::unavailable().retry_after(1)
}

#[derive(Default)]
struct Limits {
    process: Slots<32>,
    accounts: Gates<Slots<8>>,
}

struct Verified {
    session: [u8; 32],
    offset: u64,
    stream: Option<UploadAttempt>,
    bytes: Vec<u8>,
    confirmed: OnceLock<u64>,
    // Outlive a disconnected client while a neighboring request writes this body.
    _held: (
        Arc<Slots<8>>,
        OwnedSemaphorePermit,
        OwnedSemaphorePermit,
        OwnedSemaphorePermit,
    ),
}

pub(super) struct Progress {
    queue: std::sync::Mutex<Vec<Weak<Verified>>>,
    wake: Notify,
    waiting: Semaphore,
}
impl Default for Progress {
    fn default() -> Self {
        Self {
            queue: Default::default(),
            wake: Notify::new(),
            waiting: Semaphore::new(IN_FLIGHT - 1),
        }
    }
}

impl Progress {
    // This registry belongs to one mount and upload handle. Store only weak
    // references so cancelled requests release memory and admission slots.
    fn register(&self, item: &Arc<Verified>) {
        if item.stream.is_some() {
            let mut queue = self.queue.lock().unwrap();
            queue.retain(|p| p.strong_count() != 0);
            queue.push(Arc::downgrade(item));
        }
    }

    fn following(&self, head: &Verified) -> Vec<Arc<Verified>> {
        let mut batch = Vec::new();
        if head.stream.is_none() || head.bytes.is_empty() {
            return batch;
        }
        let queue = self.queue.lock().unwrap();
        let mut next = head.offset.checked_add(head.bytes.len() as u64);
        while let Some(at) = next {
            if batch.len() == IN_FLIGHT - 1 {
                break;
            }
            let Some(part) = queue.iter().filter_map(Weak::upgrade).find(|p| {
                p.offset == at
                    && p.session == head.session
                    && p.stream == head.stream
                    && p.confirmed.get().is_none()
                    && !p.bytes.is_empty()
            }) else {
                break;
            };
            next = at.checked_add(part.bytes.len() as u64);
            batch.push(part);
        }
        batch
    }
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/filesystem/{id}/uploads/{upload}/{offset}", put(part))
        .route(
            "/v1/filesystem/{id}/uploads/{upload}/{start}/{attempt}/{offset}",
            put(pipelined),
        )
        .layer(Extension(Arc::new(Limits::default())))
}

async fn part(
    State(state): State<AppState>,
    Path((id, key, offset)): Path<(String, String, u64)>,
    Extension(limits): Extension<Arc<Limits>>,
    req: Request,
) -> ApiResult<Response> {
    write_part(state, limits, id, key, offset, None, req).await
}

async fn pipelined(
    State(state): State<AppState>,
    Path((id, key, start, attempt, offset)): Path<(String, String, u64, String, u64)>,
    Extension(limits): Extension<Arc<Limits>>,
    req: Request,
) -> ApiResult<Response> {
    write_part(
        state,
        limits,
        id,
        key,
        offset,
        Some(UploadAttempt { start, id: attempt }),
        req,
    )
    .await
}

async fn collect(mut body: Upload) -> ApiResult<Vec<u8>> {
    let large = || ApiError::invalid("File part exceeds the maximum length.");
    let max = u64::from(PART);
    let length = body.length().unwrap_or(max);
    if length > max {
        return Err(large());
    }
    let mut data = Vec::with_capacity(length as usize);
    while let Some(bytes) = body.next().await? {
        if bytes.len() > length as usize - data.len() {
            return Err(large());
        }
        data.extend_from_slice(&bytes);
    }
    Ok(data)
}

async fn write_part(
    state: AppState,
    limits: Arc<Limits>,
    id: String,
    key: String,
    offset: u64,
    stream: Option<UploadAttempt>,
    req: Request,
) -> ApiResult<Response> {
    let (parts, body) = req.into_parts();
    let pending = authenticate_session_headers(&state, &parts).await?;
    let (mount, role) = state.filesystem.get(&id, &pending.ctx)?;
    if role == Access::Reader {
        return Err(ApiError::new(ErrorCode::NotWriter));
    }
    if !parts.headers.get(header::CONTENT_TYPE).is_some_and(|v| {
        v.as_bytes()
            .eq_ignore_ascii_case(b"application/octet-stream")
    }) {
        return Err(ApiError::invalid("Expected application/octet-stream."));
    }
    let account = limits
        .accounts
        .get(&hex::encode(pending.ctx.account_id))
        .await;
    let started = Instant::now();
    // Keep the account gate and memory permits alive through a disconnected
    // client's last blocking write. The catalog can outlive the HTTP future.
    let slots = tokio::time::timeout(Duration::from_millis(750), async {
        Ok::<_, ApiError>((
            account.clone(),
            account.enter().await?,
            mount.inbound.enter().await?,
            limits.process.enter().await?,
        ))
    })
    .await
    .map_err(|_| busy())??;
    let bytes = collect(Upload::new(body, &state.cfg.uploads)).await?;
    let session = pending.finish(&fsync_crypto::session::body_hash(&bytes))?;
    if started.elapsed() >= Duration::from_millis(100) {
        lookup_session(&state, session.token_hash).await?;
    }
    let user = principal(&session);
    let progress = mount.progress.get(&key).await;
    let request = Arc::new(Verified {
        session: session.token_hash,
        offset,
        stream,
        bytes,
        confirmed: OnceLock::new(),
        _held: slots,
    });
    progress.register(&request);
    let mut permits = None;
    let mut prior = None;
    let mut deadline = Instant::now();
    loop {
        // Register before checking the offset. Notify from the blocking
        // job itself, even if the original connection closes during fsync.
        let advanced = progress.wake.notified();
        tokio::pin!(advanced);
        advanced.as_mut().enable();
        let notify = progress.clone();
        let item = request.clone();
        let handle = key.clone();
        let step = mount
            .run(&state, &session, move |db| {
                if let Some(&offset) = item.confirmed.get() {
                    return Ok(Part::Stored(
                        Reply::Upload {
                            upload: handle,
                            offset,
                        },
                        0,
                    ));
                }
                // Authentication, session renewal and admission all precede
                // this point. The catalog lock serializes overlapping batches.
                let group = notify.following(&item);
                let tails = group
                    .iter()
                    .map(|p| (p.offset, p.bytes.as_slice()))
                    .collect::<Vec<_>>();
                let step = db.part_if_ready(
                    &user,
                    handle,
                    offset,
                    &item.bytes,
                    item.stream.as_ref(),
                    &tails,
                )?;
                if let Part::Stored(_, count) = step {
                    for part in &group[..count] {
                        let _ = part.confirmed.set(part.offset + part.bytes.len() as u64);
                    }
                    notify.wake.notify_waiters();
                }
                Ok(step)
            })
            .await;
        let current = match step {
            Ok(Part::Stored(reply, _)) => return Ok(json(&reply)),
            Ok(Part::Waiting(current)) => current,
            Err(error) => {
                // A previous batch can finish this part while this waiter
                // is queued behind an unrelated slow operation.
                if error.code() == &ErrorCode::Unavailable
                    && let Some(&offset) = request.confirmed.get()
                {
                    lookup_session(&state, session.token_hash).await?;
                    return Ok(json(&Reply::Upload {
                        upload: key,
                        offset,
                    }));
                }
                return Err(error);
            }
        };
        // No catalog lock or blocking thread while idle. Duplicate replies
        // wake us but cannot extend the deadline without durable progress.
        if permits.is_none() {
            let full = |_| busy();
            permits = Some((
                progress.waiting.try_acquire().map_err(full)?,
                account.waiting.try_acquire().map_err(full)?,
                mount.inbound.waiting.try_acquire().map_err(full)?,
                limits.process.waiting.try_acquire().map_err(full)?,
            ));
        }
        if prior.is_none_or(|n| current > n) {
            deadline = Instant::now() + Duration::from_secs(25);
            prior = Some(current);
        }
        if Instant::now() >= deadline || tokio::time::timeout_at(deadline, advanced).await.is_err()
        {
            return Err(ApiError::unavailable().retry_after(1));
        }
        lookup_session(&state, session.token_hash).await?;
    }
}

#[tokio::test]
async fn inbound_queue_is_bounded_and_yields_a_freed_slot_to_a_waiter() {
    let slots = Slots::<1>::default();
    let held = slots.enter().await.unwrap();
    let mut next = Box::pin(slots.enter());
    assert!(futures_util::poll!(&mut next).is_pending());
    assert!(slots.enter().await.is_err());
    drop(held);
    assert!(slots.active.clone().try_acquire_owned().is_err());
    let admitted = next.await.unwrap();
    assert_eq!(slots.queue.available_permits(), 1);
    drop(admitted);
    assert!(slots.enter().await.is_ok());
}

#[tokio::test]
async fn grouping_requires_the_same_authorization_and_stream_without_gaps() {
    let progress = Progress::default();
    let account = Arc::new(Slots::<8>::default());
    let mount = Slots::<16>::default();
    let limits = Slots::<32>::default();
    let enqueue = async |session, offset, id: &str| {
        let part = Arc::new(Verified {
            session: [session; 32],
            offset,
            stream: Some(UploadAttempt {
                start: 0,
                id: id.repeat(16),
            }),
            bytes: vec![0; 2],
            confirmed: OnceLock::new(),
            _held: (
                account.clone(),
                account.enter().await.unwrap(),
                mount.enter().await.unwrap(),
                limits.enter().await.unwrap(),
            ),
        });
        progress.register(&part);
        part
    };
    let head = enqueue(1, 0, "ab").await;
    let _other_session = enqueue(2, 2, "ab").await;
    let _other_attempt = enqueue(1, 2, "cd").await;
    let later = enqueue(1, 4, "ab").await;
    assert!(progress.following(&head).is_empty());
    let next = enqueue(1, 2, "ab").await;
    let group = progress.following(&head);
    assert_eq!(group.len(), 2);
    assert!(Arc::ptr_eq(&group[0], &next) && Arc::ptr_eq(&group[1], &later));
    drop(next);
    // Disconnects retain the slots of in-flight writes only until the
    // owning blocking operation releases its group.
    assert_eq!(account.active.available_permits(), 3);
    drop(group);
    assert_eq!(account.active.available_permits(), 4);
    assert!(progress.following(&head).is_empty());
    let max = enqueue(1, u64::MAX, "ab").await;
    assert!(progress.following(&max).is_empty());
}
