//! Keeps the subagents of this process from starting turns for each other without end.
//!
//! The bus limits only what other nodes start here. Two subagents that thank each other would go on
//! while nobody is there who stops them.

use std::{
    cmp::Ordering,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

/// Most turns that all subagents together start for each other. Then `main` or `operator` has to
/// write to one of them.
pub(super) const MAX_RELAYED_TURNS: usize = 50;

/// Whether a turn may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Permit {
    Granted,
    /// This is the first turn beyond the limit, so the user has to know.
    JustUsedUp,
    UsedUp,
}

/// The turns that subagents have started for each other since `main` or `operator` wrote to one.
#[derive(Debug, Default)]
pub(super) struct RelayedTurns(AtomicUsize);

impl RelayedTurns {
    pub(super) fn reset(&self) {
        self.0.store(0, Relaxed);
    }

    /// Ask for one more turn.
    pub(super) fn request(&self) -> Permit {
        match self.0.fetch_add(1, Relaxed).cmp(&MAX_RELAYED_TURNS) {
            Ordering::Less => Permit::Granted,
            Ordering::Equal => Permit::JustUsedUp,
            Ordering::Greater => Permit::UsedUp,
        }
    }
}
