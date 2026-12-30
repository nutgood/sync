//! Reservations left open by interrupted uploads (client.md C-10.2 step 2).
//!
//! A `PUT` that is cut off leaves its reservation untouched, but the server has to keep the
//! bytes for up to 24 hours. Reserving again for every attempt would soon use up the 1 GiB
//! a writer may have outstanding in a space, so the retry takes over the old one.

use std::cell::RefCell;

use fsync_proto::ids::{ChunkId, SpaceId};

use crate::inner::Inner;

/// Stop before the 24 hours of the server, which counts from an earlier time.
const MAX_AGE_MS: u64 = 23 * 3_600_000;
/// Far more than the uploads in flight at once.
const MAX_OPEN: usize = 64;

struct Reservation {
    space: SpaceId,
    /// The server stages chunks in order. As long as this one is missing, nothing was
    /// staged from the interrupted request.
    first: ChunkId,
    bytes: u64,
    id: String,
    made_ms: u64,
}

#[derive(Default)]
pub(crate) struct Open(RefCell<Vec<Reservation>>);

/// A reservation in use by one `PUT`. It is kept for a retry when dropped, including by
/// cancellation, until the request succeeds or gets a definitive refusal.
pub(super) struct Lease<'a> {
    open: &'a Open,
    reservation: Option<Reservation>,
}

impl Lease<'_> {
    pub(super) fn id(&self) -> &str {
        self.reservation.as_ref().map_or("", |r| &r.id)
    }

    /// Retire a reservation after a definitive response. A temporary response
    /// can arrive before the server has even read the full request body.
    pub(super) fn close(mut self) {
        self.reservation = None;
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Some(reservation) = self.reservation.take() {
            let mut open = self.open.0.borrow_mut();
            if open.len() >= MAX_OPEN {
                open.remove(0);
            }
            open.push(reservation);
        }
    }
}

impl Open {
    pub(super) fn lease(
        inner: &Inner,
        space: SpaceId,
        first: ChunkId,
        bytes: u64,
        id: String,
    ) -> Lease<'_> {
        Lease {
            open: &inner.reservations,
            reservation: Some(Reservation {
                space,
                first,
                bytes,
                id,
                made_ms: inner.now_ms(),
            }),
        }
    }

    /// An open reservation for a request starting with `first`, which the server does not
    /// have. The caller must be ready to reserve anew if it is no longer accepted.
    pub(super) fn resume(
        inner: &Inner,
        space: SpaceId,
        first: ChunkId,
        bytes: u64,
    ) -> Option<Lease<'_>> {
        let now = inner.now_ms();
        let mut open = inner.reservations.0.borrow_mut();
        open.retain(|r| now.checked_sub(r.made_ms).is_some_and(|t| t < MAX_AGE_MS));
        let at = open
            .iter()
            .position(|r| r.space == space && r.first == first && r.bytes >= bytes)?;
        Some(Lease {
            open: &inner.reservations,
            reservation: Some(open.remove(at)),
        })
    }
}
