//! Combine identical *pending* HTTP/WS checks. No replica owns future
//! allowance. A grant is used by at most one request in the committed group.
//! Protected actions and checks spanning several keys stay indivisible.
use super::*;
use std::collections::VecDeque;
use tokio::sync::oneshot;

type Reply = oneshot::Sender<Result<(), ApiError>>;

#[derive(Default)]
pub(super) struct Pending {
    queue: VecDeque<Reply>,
    running: bool,
    denied: Option<Instant>,
}

impl Gate {
    fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.traffic.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) async fn submit(
        self: Arc<Self>,
        store: Arc<dyn MetaStore>,
        bucket: ([u8; 32], Rate),
        cost: f64,
        limit: usize,
    ) -> Result<(), ApiError> {
        let (reply, result) = oneshot::channel();
        {
            let mut pending = self.pending();
            if let Some(wait) = pending
                .denied
                .and_then(|t| t.checked_duration_since(Instant::now()))
            {
                return Err(limited(wait));
            }
            // An overloaded principal cannot accumulate unbounded memory.
            if pending.queue.len() >= 4096 {
                pending.queue.retain(|caller| !caller.is_closed());
                if pending.queue.len() >= 4096 {
                    return Err(ApiError::unavailable());
                }
            }
            pending.queue.push_back(reply);
            if !pending.running {
                pending.running = true;
                // Independent of any one HTTP request's cancellation.
                tokio::spawn(self.clone().drain(store, bucket, cost, limit));
            }
        }
        result
            .await
            .unwrap_or_else(|_| Err(ApiError::unavailable()))
    }

    async fn drain(
        self: Arc<Self>,
        store: Arc<dyn MetaStore>,
        bucket: ([u8; 32], Rate),
        cost: f64,
        limit: usize,
    ) {
        let mut wins = 0;
        loop {
            let group = {
                let mut pending = self.pending();
                let mut group = Vec::new();
                while group.len() < limit {
                    let Some(reply) = pending.queue.pop_front() else {
                        break;
                    };
                    if !reply.is_closed() {
                        group.push(reply);
                    }
                }
                if group.is_empty() {
                    pending.running = false;
                    return;
                }
                group
            };
            let start = Instant::now();
            let count = group.len();
            let result = shared(store.clone(), move |db| {
                db.charge(&mut [bucket], cost, Budget::Traffic, count)
            })
            .await;
            let (accepted, remainder) = match result {
                Ok((n, wait)) if n <= count && (n == count) == wait.is_zero() => {
                    if !wait.is_zero() {
                        self.pending().denied = start.checked_add(wait);
                    }
                    (n, limited(wait))
                }
                _ => (0, ApiError::unavailable()),
            };
            for (i, caller) in group.into_iter().enumerate() {
                let _ = caller.send(if i < accepted {
                    Ok(())
                } else {
                    Err(remainder.clone())
                });
            }
            // Give other replicas a turn when this queue remains busy.
            if accepted < count {
                wins = 0;
            } else {
                wins += 1;
                if wins == 4 && !self.pending().queue.is_empty() {
                    wins = 0;
                    tokio::time::sleep(
                        start
                            .elapsed()
                            .clamp(Duration::from_millis(1), Duration::from_millis(25)),
                    )
                    .await;
                }
            }
        }
    }
}
