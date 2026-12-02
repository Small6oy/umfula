//! Restart delay for the connector programs (umfula-matter, umfula-conv): it
//! doubles while a program keeps failing and starts over once a run has
//! lasted a while, so one exit after a long healthy run is restarted quickly
//! instead of waiting the delay a crash loop days ago left behind.

use std::time::Duration;

/// A run at least this long counts as healthy: the next restart waits the
/// shortest delay again.
pub const HEALTHY_RUN: Duration = Duration::from_secs(300);

pub struct Backoff {
    min: Duration,
    max: Duration,
    next: Duration,
}

impl Backoff {
    pub fn new(min: Duration, max: Duration) -> Self {
        Self { min, max, next: min }
    }

    /// The delay before the next start, given how long the last run lasted.
    pub fn after_run(&mut self, ran: Duration) -> Duration {
        if ran >= HEALTHY_RUN {
            self.next = self.min;
        }
        let wait = self.next;
        self.next = (self.next * 2).min(self.max);
        wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubles_while_failing_and_resets_after_a_healthy_run() {
        let s = Duration::from_secs;
        let mut b = Backoff::new(s(2), s(60));
        let quick = s(1);
        let waits: Vec<u64> = (0..7).map(|_| b.after_run(quick).as_secs()).collect();
        assert_eq!(waits, [2, 4, 8, 16, 32, 60, 60]);
        // A long run, then an exit: back to the shortest delay, and doubling from there.
        assert_eq!(b.after_run(HEALTHY_RUN), s(2));
        assert_eq!(b.after_run(quick), s(4));
        assert_eq!(b.after_run(s(3600)), s(2));
    }
}
