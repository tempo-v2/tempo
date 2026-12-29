//! A proof may stop early, but a partial search must never certify a claim.
use std::{
    cell::Cell,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

pub(crate) trait Limit: Copy {
    fn visit(self) -> bool;
}

impl Limit for Instant {
    fn visit(self) -> bool {
        Instant::now() < self
    }
}

pub(crate) struct ProofBudget<'a> {
    end: Instant,
    cancelled: &'a AtomicBool,
    remaining: Cell<usize>,
}

impl<'a> ProofBudget<'a> {
    pub(crate) fn new(end: Instant, cancelled: &'a AtomicBool) -> Self {
        Self {
            end,
            cancelled,
            remaining: Cell::new(50_000),
        }
    }
}

impl Limit for &ProofBudget<'_> {
    fn visit(self) -> bool {
        let Some(left) = self.remaining.get().checked_sub(1) else {
            return false;
        };
        self.remaining.set(left);
        !self.cancelled.load(Ordering::Relaxed) && Instant::now() < self.end
    }
}
