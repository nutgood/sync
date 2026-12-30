//! Account reset notifications, client.md C-18.11.

use std::cell::Cell;
use std::rc::Rc;

use futures::FutureExt;
use pollster::block_on;

use super::fake::FakeServer;
use super::flows::{open, problem_resp, report_reset, server, signed_up};
use crate::events::Event;
use crate::host::{HttpResponse, Method};
use crate::store::memory::MemoryStore;

/// A live hint and an ordinary account read can report the same deadline in
/// either order. A rescheduled reset has a new deadline and needs a new alert.
#[test]
fn reset_alerts_follow_confirmed_deadlines() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "ria@example.org", "laptop");
    signed_up(&a);
    let mut events = a.events();
    for (at, hint_first) in [(1_900_000_000_000, false), (1_900_086_400_000, true)] {
        report_reset(&srv, Some(at));
        for hint in [hint_first, !hint_first, true] {
            if hint {
                block_on(crate::sync_loop::handle_notify(
                    &a.inner,
                    "reset_started",
                    "",
                ))
                .unwrap();
            } else {
                block_on(a.me()).unwrap();
            }
        }
        assert!(
            matches!(events.try_next(), Some(Event::StatusChanged(s)) if s.reset_at_ms == Some(at))
        );
        assert_eq!(
            events.try_next(),
            Some(Event::ResetStarted {
                effective_at_ms: at
            })
        );
        assert_eq!(events.try_next(), None);
    }
}

fn accept_reset_requests(srv: &FakeServer) {
    srv.set_intercept(|req| {
        if !req.url.ends_with("/me/reset") {
            return None;
        }
        let (status, body) = match req.method {
            Method::Post => (
                200,
                serde_json::to_vec(&fsync_proto::api::ResetResponse {
                    requested_at: fsync_proto::json::Time(1_800_000_000),
                    effective_at: fsync_proto::json::Time(1_800_604_800),
                })
                .unwrap(),
            ),
            Method::Delete => (204, vec![]),
            _ => return None,
        };
        Some(HttpResponse {
            status,
            headers: vec![],
            body,
        })
    });
}

// The fake transport yields once per call. Put a bound on progress so a
// paused future holding a lock fails the test instead of hanging it.
fn while_paused<T>(work: impl Future<Output = T>) -> T {
    let mut work = std::pin::pin!(work);
    for _ in 0..16 {
        if let Some(result) = work.as_mut().now_or_never() {
            return result;
        }
    }
    panic!("reset action waited for another paused request");
}

/// A reset uses its own ID token. It can start even when a background read
/// is waiting for the host to finish signing in to a session.
#[test]
fn reset_can_start_during_session_open() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "ria@example.org", "laptop");
    signed_up(&a);
    block_on(a.sign_out()).unwrap();
    let waiting = Rc::new(Cell::new(false));
    let seen = waiting.clone();
    srv.set_stall(move |req| {
        let pause = req.url.ends_with("/v1/sessions");
        seen.set(pause);
        pause
    });
    let mut read = Box::pin(a.me());
    for _ in 0..16 {
        assert!(read.as_mut().now_or_never().is_none());
        if waiting.get() {
            break;
        }
    }
    assert!(waiting.get());
    accept_reset_requests(&srv);
    let info = while_paused(a.recovery().start_reset()).unwrap();
    assert_eq!(a.status().reset_at_ms, Some(info.effective_at.0 * 1000));
}

/// A host can leave an account read unpolled while the user cancels a
/// reset. That read must neither delay cancellation nor revive the alert.
#[test]
fn paused_account_read_cannot_undo_reset_cancellation() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "ria@example.org", "laptop");
    signed_up(&a);
    accept_reset_requests(&srv);
    report_reset(&srv, Some(1_900_000_000_000));
    assert!(block_on(a.me()).unwrap().reset.is_some());
    let mut events = a.events();
    // The fake transport yields once after preparing the response.
    let mut read = Box::pin(a.me());
    assert!(read.as_mut().now_or_never().is_none());
    while_paused(a.recovery().cancel_reset()).unwrap();
    report_reset(&srv, None);
    assert!(block_on(read).unwrap().reset.is_none());
    assert_eq!(a.status().reset_at_ms, None);
    assert!(matches!(events.try_next(), Some(Event::StatusChanged(_))));
    assert_eq!(events.try_next(), None);
}

/// While this device waits for its cancellation receipt, another device
/// can start a new reset. The late receipt cannot clear the new deadline.
#[test]
fn late_reset_cancellation_cannot_clear_a_new_deadline() {
    for fail_refresh in [false, true] {
        let srv = server();
        let a = open(&srv, &MemoryStore::new(), "ria@example.org", "laptop");
        signed_up(&a);
        accept_reset_requests(&srv);
        report_reset(&srv, Some(1_900_000_000_000));
        block_on(a.me()).unwrap();
        let recovery = a.recovery();
        let mut cancel = Box::pin(recovery.cancel_reset());
        assert!(cancel.as_mut().now_or_never().is_none());
        let new = Some(1_900_086_400_000);
        report_reset(&srv, new);
        while_paused(a.me()).unwrap();
        assert_eq!(a.status().reset_at_ms, new);
        if fail_refresh {
            srv.set_intercept(|req| {
                req.url
                    .ends_with("/v1/me")
                    .then(|| problem_resp(fsync_proto::ErrorCode::Unavailable))
            });
        }
        block_on(cancel).unwrap();
        assert_eq!(a.status().reset_at_ms, new);
    }
}

/// Simulate the two orders in which a start and a cancellation can commit.
/// In each case the first receipt arrives last.
#[test]
fn overlapping_reset_actions_follow_the_server() {
    for start_first in [true, false] {
        let srv = server();
        let a = open(&srv, &MemoryStore::new(), "ria@example.org", "laptop");
        signed_up(&a);
        accept_reset_requests(&srv);
        let recovery = a.recovery();
        let mut start = Box::pin(recovery.start_reset());
        let mut cancel = Box::pin(recovery.cancel_reset());
        if start_first {
            assert!(start.as_mut().now_or_never().is_none());
            while_paused(cancel).unwrap();
            report_reset(&srv, None);
            block_on(start).unwrap();
            assert_eq!(a.status().reset_at_ms, None);
        } else {
            assert!(cancel.as_mut().now_or_never().is_none());
            let at = Some(while_paused(start).unwrap().effective_at.0 * 1000);
            report_reset(&srv, at);
            block_on(cancel).unwrap();
            assert_eq!(a.status().reset_at_ms, at);
        }
    }
}

/// Two reads taken before a reset can arrive on either side of its
/// receipt. If the follow-up read fails, the confirmed warning must stay.
#[test]
fn failed_refresh_keeps_the_confirmed_reset_warning() {
    let srv = server();
    let a = open(&srv, &MemoryStore::new(), "ria@example.org", "laptop");
    signed_up(&a);
    accept_reset_requests(&srv);
    let recovery = a.recovery();
    let mut first = Box::pin(a.me());
    let mut second = Box::pin(a.me());
    let mut start = Box::pin(recovery.start_reset());
    assert!(first.as_mut().now_or_never().is_none());
    assert!(second.as_mut().now_or_never().is_none());
    assert!(start.as_mut().now_or_never().is_none());
    block_on(first).unwrap();
    srv.set_intercept(|req| {
        req.url
            .ends_with("/v1/me")
            .then(|| problem_resp(fsync_proto::ErrorCode::Unavailable))
    });
    assert!(start.as_mut().now_or_never().is_none());
    block_on(second).unwrap();
    let info = block_on(start).unwrap();
    assert_eq!(a.status().reset_at_ms, Some(info.effective_at.0 * 1000));
}
