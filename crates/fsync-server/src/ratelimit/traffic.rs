//! Combine identical pending HTTP/WS checks. The store accounts for each
//! grant, which goes to at most one request in this group.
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
                let gate = self.clone();
                tokio::spawn(async move {
                    gate.drain(limit, move |count| {
                        shared(store.clone(), move |db| {
                            db.charge(&mut [bucket], cost, Budget::Traffic, count)
                        })
                    })
                    .await;
                });
            }
        }
        result
            .await
            .unwrap_or_else(|_| Err(ApiError::unavailable()))
    }

    async fn drain<F>(&self, limit: usize, mut check: impl FnMut(usize) -> F)
    where
        F: Future<Output = Result<Charge, ApiError>>,
    {
        let mut wins = 0;
        let mut group = Vec::with_capacity(limit);
        loop {
            // A prepaid prefix leaves the remaining callers in front.
            // Include anyone who joined during that read in the next debit.
            {
                let mut pending = self.pending();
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
            }
            let start = Instant::now();
            let count = group.len();
            let (accepted, remainder) = match check(count).await {
                Ok(Charge::Prepaid(n)) if (1..=count).contains(&n) => {
                    for caller in group.drain(..n) {
                        let _ = caller.send(Ok(()));
                    }
                    group.retain(|caller| !caller.is_closed());
                    continue;
                }
                Ok(Charge::Charged {
                    granted: n,
                    retry_after: wait,
                }) if n <= count && (n == count) == wait.is_zero() => {
                    if !wait.is_zero()
                        && let Some(until) = start.checked_add(wait)
                        && until > Instant::now()
                    {
                        // The same denial covers callers already waiting.
                        // Avoid another trip per group during overload.
                        let mut pending = self.pending();
                        pending.denied = Some(until);
                        group.extend(pending.queue.drain(..));
                    }
                    (n, limited(wait))
                }
                _ => (0, ApiError::unavailable()),
            };
            for (i, caller) in group.drain(..).enumerate() {
                let _ = caller.send(if i < accepted {
                    Ok(())
                } else {
                    Err(remainder.clone())
                });
            }
            // Yield to competing writers only after fresh debits.
            if accepted < count {
                wins = 0;
            } else {
                wins += 1;
                if wins >= 4 && !self.pending().queue.is_empty() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    #[tokio::test]
    async fn prepaid_prefix_is_not_retried_and_denial_covers_the_queue() {
        let gate = Gate::default();
        let mut replies = Vec::new();
        // Simulate a gate with a worker just about to drain it.
        gate.pending().running = true;
        for _ in 0..9 {
            let (sender, receiver) = oneshot::channel();
            gate.pending().queue.push_back(sender);
            replies.push(receiver);
        }
        let attempts = AtomicUsize::new(0);
        gate.drain(4, |count| {
            let attempts = &attempts;
            retry_conflicts(move || {
                assert_eq!(count, 4);
                let result = match attempts.fetch_add(1, Relaxed) {
                    0 => Ok(Charge::Prepaid(2)),
                    1 => Err(StoreError::Conflict),
                    2 => Ok(Charge::Charged {
                        granted: 1,
                        retry_after: Duration::from_secs(10),
                    }),
                    _ => panic!("unnecessary debit during denial"),
                };
                std::future::ready(Ok(result))
            })
        })
        .await;
        assert_eq!(attempts.load(Relaxed), 3);
        assert!(gate.pending().queue.is_empty());
        assert!(!gate.pending().running);
        for (i, reply) in replies.into_iter().enumerate() {
            let result = reply.await.unwrap();
            if i < 3 {
                result.unwrap();
            } else {
                assert_eq!(*result.unwrap_err().code(), ErrorCode::RateLimited);
            }
        }
    }

    #[tokio::test]
    async fn uncertain_debit_does_not_retry_or_fail_a_prepaid_prefix() {
        let gate = Gate::default();
        let (first, first_result) = oneshot::channel();
        let (second, second_result) = oneshot::channel();
        gate.pending().queue.extend([first, second]);
        let attempts = AtomicUsize::new(0);
        gate.drain(8, |count| {
            let attempts = &attempts;
            retry_conflicts(move || {
                let result = match (attempts.fetch_add(1, Relaxed), count) {
                    (0, 2) => Ok(Charge::Prepaid(1)),
                    (1, 1) => Err(StoreError::Interrupted),
                    _ => panic!("unexpected retry or group"),
                };
                std::future::ready(Ok(result))
            })
        })
        .await;
        first_result.await.unwrap().unwrap();
        assert_eq!(
            *second_result.await.unwrap().unwrap_err().code(),
            ErrorCode::Unavailable
        );
        assert!(gate.pending().denied.is_none());
    }
}
