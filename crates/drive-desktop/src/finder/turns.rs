//! Changes to the same item or name run one at a time, in the order they
//! arrived. A repeated request then sees what the first one did.
use super::*;
use std::{cell::RefCell, collections::HashMap, sync::Arc};
use tokio::sync::OwnedMutexGuard;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Target {
    Item(NodeId),
    /// A parent and the name as Finder compares it.
    Name(NodeId, String),
}

#[derive(Clone, Default)]
pub(super) struct Turns(Rc<RefCell<HashMap<Target, Arc<Mutex<()>>>>>);

/// Held for one request, from before it looks up the item until its reply.
pub(super) struct Turn {
    turns: Turns,
    target: Target,
    lock: Arc<Mutex<()>>,
    held: Option<OwnedMutexGuard<()>>,
}

impl Turns {
    pub async fn take(&self, target: Target) -> Turn {
        let lock = self
            .0
            .borrow_mut()
            .entry(target.clone())
            .or_default()
            .clone();
        // Build this first, so that giving up while waiting cleans up too.
        let mut turn = Turn {
            turns: self.clone(),
            target,
            lock,
            held: None,
        };
        turn.held = Some(turn.lock.clone().lock_owned().await);
        turn
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.0.borrow().len()
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.held = None;
        // Only the map and this turn are left, so nobody waits for it.
        if Arc::strong_count(&self.lock) == 2 {
            self.turns.0.borrow_mut().remove(&self.target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{FutureExt, poll};

    #[tokio::test]
    async fn turns_follow_arrival_and_leave_nothing_behind() {
        let turns = Turns::default();
        let item = Target::Item(NodeId::from_bytes(&[7; 16]).unwrap());
        let first = turns.take(item.clone()).await;
        let other = turns.take(Target::Name(ROOT, "plan.md".into())).await;
        assert_eq!(turns.len(), 2);
        drop(other);
        assert_eq!(turns.len(), 1);
        let mut second = turns.take(item.clone()).boxed_local();
        let mut third = turns.take(item.clone()).boxed_local();
        let mut fourth = turns.take(item).boxed_local();
        assert!(poll!(&mut second).is_pending());
        assert!(poll!(&mut third).is_pending());
        assert!(poll!(&mut fourth).is_pending());
        // Giving up neither blocks nor releases the others.
        drop(third);
        assert!(poll!(&mut second).is_pending());
        drop(first);
        assert!(poll!(&mut fourth).is_pending());
        let second = second.await;
        assert_eq!(turns.len(), 1);
        assert!(poll!(&mut fourth).is_pending());
        drop(second);
        drop(fourth.await);
        assert_eq!(turns.len(), 0);
    }
}
