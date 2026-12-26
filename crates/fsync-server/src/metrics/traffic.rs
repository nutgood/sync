//! Fixed-size counters per operation. No paths, user input or identifiers are retained.
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::task::{Context, Poll, ready};
use std::time::Instant;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{MatchedPath, Request, State};
use axum::http::{Method, header};
use axum::middleware::Next;
use axum::response::Response;
use hyper::body::{Frame, SizeHint};

// Store only one increment per completed request. The exposition computes
// cumulative bucket counts from the same snapshot as +Inf and _count.
pub(super) const BOUNDS_MS: [u64; 16] = [
    1, 5, 10, 25, 50, 100, 250, 500, 1_000, 2_500, 5_000, 10_000, 30_000, 60_000, 120_000, 300_000,
];
pub(super) const CLASSES: [&str; 6] = ["1xx", "2xx", "3xx", "4xx", "5xx", "other"];

#[derive(Default)]
pub(super) struct Traffic {
    upload: Arc<Counters>,
    download: Arc<Counters>,
    filesystem_upload: Arc<Counters>,
    filesystem_download: Arc<Counters>,
    commit: Arc<Counters>,
    other: Arc<Counters>,
}

impl Traffic {
    pub fn groups(&self) -> [(&'static str, &Counters); 6] {
        [
            ("upload", &self.upload),
            ("download", &self.download),
            ("filesystem_upload", &self.filesystem_upload),
            ("filesystem_download", &self.filesystem_download),
            ("commit", &self.commit),
            ("other", &self.other),
        ]
    }
}

#[derive(Default)]
pub(super) struct Counters {
    pub active: AtomicU64,
    pub responses: [AtomicU64; CLASSES.len()],
    pub interrupted: AtomicU64,
    pub received: AtomicU64,
    pub sent: AtomicU64,
    pub elapsed_us: AtomicU64,
    pub buckets: [AtomicU64; BOUNDS_MS.len() + 1],
}

pub(super) async fn observe(
    State(stats): State<Arc<Traffic>>,
    request: Request,
    next: Next,
) -> Response {
    let path = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str);
    let counters = match (request.method(), path) {
        (_, Some("/healthz" | "/readyz")) => return next.run(request).await,
        (&Method::PUT, Some("/v1/spaces/{space_id}/chunks")) => &stats.upload,
        (
            &Method::POST,
            Some("/v1/spaces/{space_id}/chunks/read" | "/v1/spaces/{space_id}/chunks/read-batch"),
        ) => &stats.download,
        (
            &Method::PUT,
            Some(
                "/v1/filesystem/{id}/uploads/{upload}/{offset}"
                | "/v1/filesystem/{id}/uploads/{upload}/{start}/{attempt}/{offset}",
            ),
        ) => &stats.filesystem_upload,
        (&Method::POST, Some("/v1/filesystem/{id}/read")) => &stats.filesystem_download,
        (
            &Method::POST,
            Some(
                "/v1/spaces/{space_id}/log"
                | "/v1/spaces/{space_id}/trash/log"
                | "/v1/spaces/{space_id}/derived/{tag}/{version}/{slot}/log",
            ),
        ) => &stats.commit,
        _ => &stats.other,
    };
    let head = request.method() == Method::HEAD;
    let mut active = Active::start(counters.clone());
    let request = request.map(|body| {
        if body.is_end_stream() {
            body
        } else {
            Body::new(CountBody {
                body,
                direction: Direction::Request(counters.clone()),
            })
        }
    });
    let response = next.run(request).await;
    let status = response.status();
    let class = (usize::from(status.as_u16()) / 100 - 1).min(CLASSES.len() - 1);
    counters.responses[class].fetch_add(1, Relaxed);
    // Chunk reads declare Content-Length but use an open-ended StreamBody.
    // Hyper can drop that body immediately after the last declared byte,
    // without ever polling the stream for None.
    let remaining = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok()?.parse().ok())
        .or_else(|| response.body().size_hint().exact());
    if head
        || remaining == Some(0)
        || (remaining.is_none() && response.body().is_end_stream())
        || status.is_informational()
        || matches!(status.as_u16(), 204 | 304)
    {
        active.complete();
        response
    } else {
        response.map(|body| {
            Body::new(CountBody {
                body,
                direction: Direction::Response { active, remaining },
            })
        })
    }
}

struct Active {
    counters: Arc<Counters>,
    started: Option<Instant>,
}

impl Active {
    fn start(counters: Arc<Counters>) -> Self {
        counters.active.fetch_add(1, Relaxed);
        Self {
            counters,
            started: Some(Instant::now()),
        }
    }

    fn complete(&mut self) {
        let Some(started) = self.started.take() else {
            return;
        };
        self.counters.active.fetch_sub(1, Relaxed);
        let us = started.elapsed().as_micros().try_into().unwrap_or(u64::MAX);
        let bucket = BOUNDS_MS.partition_point(|ms| ms * 1000 < us);
        self.counters.buckets[bucket].fetch_add(1, Relaxed);
        self.counters.elapsed_us.fetch_add(us, Relaxed);
    }

    fn interrupt(&mut self) {
        if self.started.take().is_some() {
            self.counters.active.fetch_sub(1, Relaxed);
            self.counters.interrupted.fetch_add(1, Relaxed);
        }
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.interrupt();
    }
}

enum Direction {
    Request(Arc<Counters>),
    Response {
        active: Active,
        remaining: Option<u64>,
    },
}

/// Preserve size hints, trailers and backpressure. In particular, an HTTP 200
/// followed by a cancelled body must not appear as a short, successful read.
struct CountBody {
    body: Body,
    direction: Direction,
}

impl HttpBody for CountBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let frame = ready!(Pin::new(&mut self.body).poll_frame(cx));
        let (bytes, end) = match &frame {
            Some(Ok(f)) => (
                f.data_ref().map_or(0, Bytes::len) as u64,
                f.is_trailers() || self.body.is_end_stream(),
            ),
            Some(Err(_)) => {
                if let Direction::Response { active, .. } = &mut self.direction {
                    active.interrupt();
                }
                return Poll::Ready(frame);
            }
            None => (0, true),
        };
        match &mut self.direction {
            Direction::Request(c) if bytes > 0 => {
                c.received.fetch_add(bytes, Relaxed);
            }
            Direction::Request(_) => {}
            Direction::Response { active, remaining } => {
                if bytes > 0 {
                    active.counters.sent.fetch_add(bytes, Relaxed);
                }
                let complete = match remaining {
                    Some(left) => {
                        *left = left.checked_sub(bytes).unwrap_or(u64::MAX);
                        *left == 0
                    }
                    None => end,
                };
                if complete {
                    active.complete();
                } else if end {
                    active.interrupt();
                }
            }
        }
        Poll::Ready(frame)
    }
}
