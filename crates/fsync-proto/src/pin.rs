//! Persisted verification positions (spec 4.2 "store the highest chain length and hash",
//! spec 6.5 "persist the highest (seq, head)", spec 7.3 "persist the highest (n, hash)").
//!
//! A client stores a [`Pin`] per account chain and per keyring and a [`LogPin`] per log. A
//! later view from the server is accepted only if it extends the pin (TOFU: the first view
//! seen is trusted; afterwards only extensions).

use crate::codec::{Decode, Decoder, Encode, Encoder, Result as DResult};
use crate::ids::{EntryHash, Head};

/// The newest verified entry of a chain or keyring: its index and hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Pin {
    /// Index of the newest verified entry.
    pub n: u32,
    /// Its entry hash (E-3.3).
    pub hash: EntryHash,
}

/// The newest verified log position.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LogPin {
    /// Log position (0 = empty log).
    pub seq: u64,
    /// Head at `seq` (`HEAD_0` for 0).
    pub head: Head,
}

/// Why a server view does not extend a pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PinError {
    /// The view is shorter than the pin (rollback).
    #[error("view is shorter than the pinned position {pinned} (have {have})")]
    Rollback {
        /// Pinned index or seq.
        pinned: u64,
        /// Number of entries / position the view has.
        have: u64,
    },
    /// The view has a different entry at the pinned index (fork).
    #[error("view diverges at pinned position {at}")]
    Fork {
        /// The pinned index or seq.
        at: u64,
    },
}

impl Pin {
    /// Checks a view given by its entry hashes `hash_at(i)` for `i < len`: it must contain
    /// index `n` with hash `hash`.
    pub fn check(
        &self,
        len: u32,
        hash_at: impl Fn(u32) -> Option<EntryHash>,
    ) -> Result<(), PinError> {
        if len <= self.n {
            return Err(PinError::Rollback {
                pinned: u64::from(self.n),
                have: u64::from(len),
            });
        }
        if hash_at(self.n) != Some(self.hash) {
            return Err(PinError::Fork {
                at: u64::from(self.n),
            });
        }
        Ok(())
    }

    /// Checks the first entry of a resumed fetch (`after = n - 1`): it must be the pinned
    /// entry itself (client.md C-6.2 step 3, C-8.1 step 2). `None` = empty response.
    pub fn check_resume(&self, first: Option<(u32, EntryHash)>) -> Result<(), PinError> {
        match first {
            None => Err(PinError::Rollback {
                pinned: u64::from(self.n),
                have: u64::from(self.n),
            }),
            Some((n, h)) if n == self.n && h == self.hash => Ok(()),
            Some(_) => Err(PinError::Fork {
                at: u64::from(self.n),
            }),
        }
    }
}

impl LogPin {
    /// The empty log.
    pub const EMPTY: LogPin = LogPin {
        seq: 0,
        head: crate::ids::HEAD_0,
    };

    /// Checks a server position `(seq, head_at_pinned_seq)`: the server must be at least at
    /// the pinned seq, and its head at the pinned seq must equal the pinned head.
    ///
    /// The head at the pinned seq is required: extension cannot be decided without it. A
    /// client obtains it by resuming the fetch at `after = seq - 1` and recomputing the
    /// head of the first returned record from the pinned predecessor, or by verifying the
    /// log from a position it already trusts; for `seq = 0` it is `HEAD_0`.
    pub fn check(&self, server_seq: u64, head_at_pinned: Head) -> Result<(), PinError> {
        if server_seq < self.seq {
            return Err(PinError::Rollback {
                pinned: self.seq,
                have: server_seq,
            });
        }
        if head_at_pinned != self.head {
            return Err(PinError::Fork { at: self.seq });
        }
        Ok(())
    }
}

impl Encode for Pin {
    fn encode(&self, e: &mut Encoder) {
        e.array(2);
        e.u64(u64::from(self.n));
        self.hash.encode(e);
    }
}

impl Decode for Pin {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        d.array_of(2)?;
        Ok(Pin {
            n: d.u32()?,
            hash: d.decode()?,
        })
    }
}

impl Encode for LogPin {
    fn encode(&self, e: &mut Encoder) {
        e.array(2);
        e.u64(self.seq);
        self.head.encode(e);
    }
}

impl Decode for LogPin {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        d.array_of(2)?;
        Ok(LogPin {
            seq: d.u64()?,
            head: d.decode()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::from_slice;

    /// spec 4.2 / 7.3: reject a shorter (rollback) or diverging (fork) view.
    #[test]
    fn pin_rules() {
        let hs = [EntryHash([1; 32]), EntryHash([2; 32]), EntryHash([3; 32])];
        let at = |i: u32| hs.get(i as usize).copied();
        let p = Pin {
            n: 1,
            hash: EntryHash([2; 32]),
        };
        assert_eq!(p.check(3, at), Ok(()));
        assert_eq!(p.check(2, at), Ok(()));
        assert_eq!(
            p.check(1, at),
            Err(PinError::Rollback { pinned: 1, have: 1 })
        );
        let q = Pin {
            n: 1,
            hash: EntryHash([9; 32]),
        };
        assert_eq!(q.check(3, at), Err(PinError::Fork { at: 1 }));
        assert_eq!(p.check_resume(Some((1, EntryHash([2; 32])))), Ok(()));
        assert!(p.check_resume(Some((2, EntryHash([2; 32])))).is_err());
        assert!(matches!(
            p.check_resume(None),
            Err(PinError::Rollback { .. })
        ));
        assert_eq!(from_slice::<Pin>(&p.to_cbor()).unwrap(), p);
    }

    /// spec 6.5: the server view must extend the pinned (seq, head).
    #[test]
    fn log_pin_rules() {
        let p = LogPin {
            seq: 5,
            head: Head([5; 32]),
        };
        assert_eq!(p.check(5, Head([5; 32])), Ok(()));
        assert_eq!(p.check(9, Head([5; 32])), Ok(()));
        assert_eq!(
            p.check(4, Head([5; 32])),
            Err(PinError::Rollback { pinned: 5, have: 4 })
        );
        assert_eq!(p.check(9, Head([6; 32])), Err(PinError::Fork { at: 5 }));
        assert_eq!(from_slice::<LogPin>(&p.to_cbor()).unwrap(), p);
        assert_eq!(LogPin::EMPTY.check(0, crate::ids::HEAD_0), Ok(()));
        assert_eq!(
            LogPin::EMPTY.check(3, Head([1; 32])),
            Err(PinError::Fork { at: 0 })
        );
    }
}
