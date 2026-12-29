//! A background operation may stop at an I/O boundary, except while its
//! local writes are outstanding. On the web, dropping a commit future does
//! not cancel its IndexedDB transaction. Poll through its callback so that
//! the caller also publishes the result to the in-memory replica.

use std::cell::Cell;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use futures::future::LocalBoxFuture;

use super::Db;

type Count = Rc<Cell<usize>>;

#[derive(Default)]
pub(super) struct Scope(Cell<Option<Count>>);

pub(super) struct Write(Count);

impl Scope {
    pub(super) fn writing(&self) -> Option<Write> {
        let count = self.0.take()?;
        self.0.set(Some(count.clone()));
        count.set(count.get() + 1);
        Some(Write(count))
    }
}

impl Drop for Write {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

struct Restore<'a>(&'a Scope, Option<Count>);

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        self.0.0.set(self.1.take());
    }
}

/// Each worker counts only its own writes, even when multiple tasks share
/// one client and executor. Unrelated transfers never hold up a disconnect.
pub(crate) struct Background<'a, T> {
    slot: &'a Scope,
    writes: Count,
    work: LocalBoxFuture<'a, T>,
}

impl Db {
    pub(crate) fn background<'a, T>(
        &'a self,
        work: impl Future<Output = T> + 'a,
    ) -> Background<'a, T> {
        Background {
            slot: &self.active,
            writes: Rc::default(),
            work: Box::pin(work),
        }
    }
}

impl<T> Future for Background<'_, T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let _restore = Restore(self.slot, self.slot.0.replace(Some(self.writes.clone())));
        self.work.as_mut().poll(cx)
    }
}

impl<T> Background<'_, T> {
    /// Wait only for the poll that publishes the last pending commit.
    /// A stalled network request or a queued retry can be dropped immediately.
    pub(crate) async fn finish_writes(mut self) -> Option<T> {
        poll_fn(|cx| {
            if self.writes.get() == 0 {
                return Poll::Ready(None);
            }
            match Pin::new(&mut self).poll(cx) {
                Poll::Ready(value) => Poll::Ready(Some(value)),
                Poll::Pending if self.writes.get() == 0 => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            }
        })
        .await
    }
}
