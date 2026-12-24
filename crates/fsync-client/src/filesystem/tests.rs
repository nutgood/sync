use super::*;
use crate::api::testing::ScriptedRealtime;
use crate::host::{Host, HostError, HttpRequest, HttpResponse, Transport, TransportError};
use crate::inner::Inner;
use crate::store::memory::MemoryStore;
use crate::testing::{self, TestClock, yield_now};
use pollster::block_on;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const P: u64 = PART as u64;
const Q: u64 = pace::PROBE;
const ID: &str = "11111111111111111111111111111111";
const KEY: &str = "22222222222222222222222222222222";
const FILE: Target = Target {
    node: 7,
    revision: 33,
};

#[derive(Clone, Default)]
struct Probe {
    started: Rc<RefCell<Vec<u64>>>,
    drop_once: Rc<RefCell<Vec<u64>>>,
    first_pending: Rc<Cell<usize>>,
    reply: Option<u64>,
    // Simulate a link where a request larger than the limit can no
    // longer finish before the host's deadline.
    slow: Option<(TestClock, u64, usize)>,
    sizes: Rc<RefCell<Vec<(u64, usize)>>>,
    cooldown: Option<&'static str>,
}

impl Probe {
    fn open(&self) -> Rc<Inner> {
        let host = Host::new(
            self.clone(),
            MemoryStore::new(),
            self.slow
                .as_ref()
                .map(|s| s.0.clone())
                .unwrap_or_else(|| TestClock::new(1_700_000_000_000)),
        );
        let inner = Inner::new(host, testing::config("t"));
        *inner.api.discovery.borrow_mut() = Some(Rc::new(testing::fake::discovery_doc()));
        inner.api.sessions.install_for_test("tok", [5; 32]);
        inner
    }
}

impl Transport for Probe {
    type Realtime = ScriptedRealtime;
    async fn connect_realtime(&self, _: &str) -> Result<ScriptedRealtime, TransportError> {
        Err(TransportError::Unsupported)
    }

    async fn http(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        let (offset, mime, data) = match req.method {
            Method::Post => {
                assert!(req.url.ends_with("/photos/read"));
                let read: Read = serde_json::from_slice(&req.body).unwrap();
                assert_eq!((read.target, read.version), (FILE, Some(6)));
                assert!(read.length <= PART);
                (
                    read.offset,
                    "application/octet-stream",
                    if self.slow.is_some() {
                        (read.offset..read.offset + u64::from(read.length))
                            .map(|n| (n % 251) as u8)
                            .collect()
                    } else {
                        vec![(read.offset / P) as u8; read.length as usize]
                    },
                )
            }
            Method::Put => {
                let offset: u64 = req.url.rsplit('/').next().unwrap().parse().unwrap();
                assert!(
                    req.url
                        .ends_with(&format!("/photos/uploads/{ID}/13/{KEY}/{offset}"))
                );
                assert!(req.body.iter().all(|b| *b == 42));
                let ack = Reply::Upload {
                    upload: ID.into(),
                    offset: self.reply.unwrap_or(offset + req.body.len() as u64),
                };
                (
                    offset,
                    "application/json",
                    serde_json::to_vec(&ack).unwrap(),
                )
            }
            _ => unreachable!(),
        };
        self.started.borrow_mut().push(offset);
        let n = if req.method == Method::Post {
            data.len()
        } else {
            req.body.len()
        };
        self.sizes.borrow_mut().push((offset, n));
        if let Some((clock, from, limit)) = &self.slow
            && offset >= *from
        {
            yield_now().await;
            if n > *limit {
                clock.advance(req.timeout_ms);
                return Err(TransportError::Timeout);
            }
            clock.advance(2500);
        }
        let fail = self.drop_once.borrow().iter().position(|v| *v == offset);
        if let Some(i) = fail {
            self.drop_once.borrow_mut().remove(i);
            return Ok(HttpResponse {
                status: 503,
                headers: vec![("retry-after".into(), self.cooldown.unwrap_or("2").into())],
                body: Vec::new(),
            });
        }
        if self.started.borrow().len() == 2 {
            // After the single probe, deliver later responses first.
            for _ in 0..3 {
                yield_now().await;
            }
            self.first_pending.set(self.started.borrow().len() - 1);
        }
        Ok(HttpResponse {
            status: 200,
            headers: vec![("content-type".into(), mime.into())],
            body: data,
        })
    }
}

fn library(inner: &Inner) -> Filesystem<'_> {
    Filesystem {
        api: &inner.api,
        path: "/v1/filesystem/photos".into(),
    }
}

#[test]
fn ranges_overlap_but_deliver_in_order_and_always_validate_empty_reads() {
    let probe = Probe::default();
    let inner = probe.open();
    let lib = library(&inner);
    let mut out = Vec::new();
    let size = Q + P * 4 + 3;
    let got = block_on(lib.read_to(FILE, Some(6), 13..13 + size, &mut out)).unwrap();
    assert_eq!(probe.first_pending.get(), IN_FLIGHT);
    assert_eq!(got, size);
    assert_eq!(out.len() as u64, size);
    assert!(out[..Q as usize].iter().all(|&b| b == 0));
    for (i, part) in out[Q as usize..].chunks(PART as usize).enumerate() {
        assert!(part.iter().all(|&b| b == i as u8));
    }
    block_on(lib.read_to(FILE, Some(6), 91..91, &mut out)).unwrap();
    assert_eq!(
        *probe.started.borrow(),
        [
            13,
            Q + 13,
            Q + P + 13,
            Q + 2 * P + 13,
            Q + 3 * P + 13,
            Q + 4 * P + 13,
            91
        ]
    );
}

struct Fragmented(u64);
impl ByteSource for Fragmented {
    fn read<'a>(
        &'a mut self,
        buf: &'a mut [u8],
    ) -> crate::LocalFuture<'a, Result<usize, HostError>> {
        let n = (buf.len() as u64).min(self.0).min(7919) as usize;
        buf[..n].fill(42);
        self.0 -= n as u64;
        Box::pin(std::future::ready(Ok(n)))
    }
}

#[test]
fn replay_checks_every_unconfirmed_part_and_reports_only_verified_positions() {
    let end = 13 + Q + 5 * P + 1;
    let probe = Probe {
        reply: Some(end),
        ..Default::default()
    };
    let inner = probe.open();
    let lib = library(&inner);
    let attempt = UploadAttempt {
        start: 13,
        id: KEY.into(),
    };
    let mut source = Fragmented(end);
    let mut positions = Vec::new();
    let through = block_on(
        lib.write_attempt(ID, 13 + P..end, &mut source, &attempt, |n| {
            positions.push(n)
        }),
    )
    .unwrap();
    assert_eq!(through, end);
    assert_eq!(probe.first_pending.get(), IN_FLIGHT);
    assert_eq!(source.0, 13 + P);
    assert_eq!(
        *probe.started.borrow(),
        [
            13 + P,
            13 + Q + P,
            13 + Q + 2 * P,
            13 + Q + 3 * P,
            13 + Q + 4 * P,
            13 + Q + 5 * P
        ]
    );
    assert_eq!(
        positions,
        [
            13 + Q + P,
            13 + Q + 2 * P,
            13 + Q + 3 * P,
            13 + Q + 4 * P,
            13 + Q + 5 * P,
            end
        ]
    );
}

#[test]
fn isolated_drops_retry_one_part_and_honor_server_backoff_in_each_direction() {
    for upload in [false, true] {
        let probe = Probe::default();
        let inner = probe.open();
        let lib = library(&inner);
        let start = 13 + Q;
        let failed = [start, start + P, start + 3 * P];
        probe.drop_once.borrow_mut().extend(failed);
        let before = inner.host.now_ms();
        let end = start + 4 * P;
        if upload {
            let attempt = UploadAttempt {
                start: 13,
                id: KEY.into(),
            };
            block_on(lib.write_attempt(ID, 13..end, &mut Fragmented(end - 13), &attempt, |_| {}))
                .unwrap();
        } else {
            let mut out = Vec::new();
            block_on(lib.read_to(FILE, Some(6), 13..end, &mut out)).unwrap();
            assert_eq!(out.len() as u64, end - 13);
        }
        // TestClock advances independently for each concurrent retry.
        assert_eq!(inner.host.now_ms() - before, 6000);
        let mut actual = probe.started.borrow().clone();
        actual.sort_unstable();
        assert_eq!(
            actual,
            [
                13,
                start,
                start,
                start + P,
                start + P,
                start + 2 * P,
                start + 3 * P,
                start + 3 * P
            ]
        );
    }
}

#[test]
fn shrink_the_first_probe_or_switch_speed_without_rewinding_the_source() {
    let begin = 13;
    let limit = pace::MIN_PART as usize;
    for upload in [true, false] {
        for from in [begin, begin + Q] {
            let clock = TestClock::new(1_700_000_000_000);
            let probe = Probe {
                slow: Some((clock, from, limit)),
                ..Default::default()
            };
            let inner = probe.open();
            let lib = library(&inner);
            let end = begin + Q + P + 31;
            let mut positions = Vec::new();
            if upload {
                let attempt = UploadAttempt {
                    start: begin,
                    id: KEY.into(),
                };
                let mut source = Fragmented(end - begin);
                block_on(
                    lib.write_attempt(ID, begin..end, &mut source, &attempt, |n| positions.push(n)),
                )
                .unwrap();
                assert_eq!(source.0, 0);
            } else {
                let mut out = Vec::new();
                block_on(lib.read_to(FILE, Some(6), begin..end, &mut out)).unwrap();
                assert_eq!(out.len() as u64, end - begin);
                assert!(
                    out.iter()
                        .enumerate()
                        .all(|(i, &b)| b == ((begin + i as u64) % 251) as u8)
                );
            }
            let sizes = probe.sizes.borrow();
            let mut confirmed = Vec::new();
            let mut current = begin;
            let mut stalled = 0;
            for &(offset, len) in sizes.iter() {
                if offset >= from && len > limit {
                    stalled += 1;
                    continue;
                }
                confirmed.push((offset, len));
            }
            confirmed.sort_unstable();
            assert_eq!(stalled, 1);
            for (offset, len) in confirmed {
                assert_eq!(offset, current);
                current += len as u64;
                if upload {
                    assert_eq!(positions.remove(0), current);
                }
            }
            assert!(positions.is_empty());
            assert_eq!(current, end);
        }
    }
}

#[test]
fn busy_slots_back_off_and_recover_but_long_cooldowns_are_surfaced() {
    for long in [true, false] {
        let probe = Probe {
            cooldown: long.then_some("11"),
            ..Default::default()
        };
        probe.drop_once.borrow_mut().extend([13; 5]);
        let inner = probe.open();
        let fs = library(&inner);
        let before = inner.host.now_ms();
        let mut out = Vec::new();
        let result = block_on(fs.read_to(FILE, Some(6), 13..13 + Q, &mut out));
        if long {
            assert_eq!(
                result.unwrap_err().code(),
                Some(&ProtoErrorCode::Unavailable)
            );
            assert_eq!(inner.host.now_ms(), before);
            assert_eq!(*probe.started.borrow(), [13]);
            assert!(out.is_empty());
        } else {
            assert_eq!(result.unwrap(), Q);
            assert_eq!(out.len() as u64, Q);
            assert!(inner.host.now_ms() - before >= 10_000);
            assert_eq!(probe.sizes.borrow()[3].1, pace::MIN_PART as usize);
        }
    }
}

#[test]
fn incomplete_input_and_unexpected_offsets_do_not_report_success() {
    let probe = Probe {
        reply: Some(99),
        ..Default::default()
    };
    let inner = probe.open();
    let lib = library(&inner);
    let attempt = UploadAttempt {
        start: 13,
        id: KEY.into(),
    };
    let write = |len| {
        block_on(
            lib.write_attempt(ID, 13..36, &mut Fragmented(len), &attempt, |_| {
                panic!("invalid acknowledgement")
            }),
        )
    };
    assert!(matches!(write(22), Err(Error::InvalidArgument(_))));
    assert!(probe.started.borrow().is_empty());
    assert!(matches!(write(23), Err(Error::Protocol(_))));
    assert_eq!(*probe.started.borrow(), [13]);
}
