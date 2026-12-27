//! Optional counters for the in-browser protocol guide. The counters receive
//! no keys, inputs, outputs, message lengths, timestamps or return codes.
//! A nested scope owns its calls, so a server request is counted separately
//! from the SDK call that awaits it.

use std::cell::RefCell;
use std::collections::BTreeMap;

type Name = &'static str;

thread_local! {
    static ACTIVE: RefCell<Option<Counts>> = const { RefCell::new(None) };
}

/// Numbers of calls to selected suite functions, grouped by public purpose.
#[derive(Default)]
pub struct Counts(BTreeMap<(Name, Name), u64>);

impl Counts {
    /// Add the work done by this synchronous invocation. For a future, wrap
    /// each poll individually so other tasks on the thread remain separate.
    pub fn during<T>(&mut self, f: impl FnOnce() -> T) -> T {
        let scope = Scope(ACTIVE.replace(Some(std::mem::take(self))));
        let result = f();
        *self = ACTIVE.take().unwrap();
        drop(scope);
        result
    }

    /// Return the operation, public context string (if any), and count.
    pub fn entries(&self) -> impl Iterator<Item = (Name, Name, u64)> + '_ {
        self.0.iter().map(|(&(op, ctx), &n)| (op, ctx, n))
    }
}

/// Exclude work done by the guide itself, such as decoding a row for display.
pub fn pause<T>(f: impl FnOnce() -> T) -> T {
    let _scope = Scope(ACTIVE.take());
    f()
}

// Restore the previous counters even when unwinding.
struct Scope(Option<Counts>);
impl Drop for Scope {
    fn drop(&mut self) {
        ACTIVE.set(self.0.take());
    }
}

pub(crate) fn count(op: Name, context: Name) {
    ACTIVE.with_borrow_mut(|current| {
        let Some(counts) = current else { return };
        // Contexts supplied by an application might contain other data.
        // Only emit public strings from the protocol registry.
        let purpose = if context.is_empty() || crate::ctx::ALL.contains(&context) {
            context
        } else {
            "other"
        };
        *counts.0.entry((op, purpose)).or_default() += 1;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ctx, hash};

    #[test]
    fn key_generation_counts_both_derivations_with_public_labels() {
        let mut scope = Counts::default();
        let seed = crate::secret::KeySeed::from_bytes([7; 32]);
        let pair = scope.during(|| crate::kem::KemKeyPair::from_seed(&seed));
        assert_eq!(
            pair.public_key().as_bytes(),
            crate::kem::KemKeyPair::from_seed(&seed)
                .public_key()
                .as_bytes()
        );
        assert_eq!(
            scope.entries().collect::<Vec<_>>(),
            [
                ("derive", ctx::KEM_KEYGEN_MLKEM, 1),
                ("derive", ctx::KEM_KEYGEN_P384, 1)
            ]
        );
    }

    #[test]
    fn counters_are_scoped_and_never_include_caller_labels() {
        let mut app = Counts::default();
        let mut server = Counts::default();
        let digest = || hash::hash(ctx::SPACE_ID, &[b"example"]);
        let expected = digest();
        app.during(|| {
            assert_eq!(digest(), expected);
            server.during(|| {
                hash::mac(&[0; 32], "private caller label", &[]);
                pause(digest);
            });
            assert_eq!(digest(), expected);
        });
        digest();
        app.during(digest);
        assert_eq!(
            app.entries().collect::<Vec<_>>(),
            [("hash", ctx::SPACE_ID, 3)]
        );
        assert_eq!(server.entries().collect::<Vec<_>>(), [("mac", "other", 1)]);
    }
}
