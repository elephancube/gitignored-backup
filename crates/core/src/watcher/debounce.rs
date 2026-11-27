//! The debounce rule of file change watching (11.11) as a pure state machine.

use std::time::{Duration, Instant};

/// "Runs when `wait` has passed since the last change." Every relevant
/// change moves the deadline, so a burst (or a long build) yields one run
/// after it calmed down.
///
/// The OS layer feeds it with [`on_change`](Self::on_change) /
/// [`on_overflow`](Self::on_overflow); the app polls with
/// [`poll`](Self::poll). Time is a parameter: tests need no OS and no sleeping.
#[derive(Debug, Clone)]
pub struct Debouncer {
    wait: Duration,
    last_change: Option<Instant>,
    rescan_needed: bool,
}

impl Debouncer {
    pub fn new(wait: Duration) -> Self {
        Self {
            wait,
            last_change: None,
            rescan_needed: false,
        }
    }

    pub fn wait(&self) -> Duration {
        self.wait
    }

    /// A relevant change happened at `now`.
    pub fn on_change(&mut self, now: Instant) {
        // Keep the latest instant even if the caller's clock jitters.
        self.last_change = Some(self.last_change.map_or(now, |t| t.max(now)));
    }

    /// The OS lost events (buffer overflow, `Rescan` notice) or the watcher
    /// failed. Treated as a change; flagged so the caller may log it. (A run
    /// always rescans the whole folder, so nothing more is needed.)
    pub fn on_overflow(&mut self, now: Instant) {
        self.rescan_needed = true;
        self.on_change(now);
    }

    /// True once when a run is due: a change is pending and `wait` has
    /// passed since the last one. Consumes the pending state.
    pub fn poll(&mut self, now: Instant) -> bool {
        match self.last_change {
            Some(t) if now.saturating_duration_since(t) >= self.wait => {
                self.last_change = None;
                true
            }
            _ => false,
        }
    }

    /// A change is waiting for its quiet period.
    pub fn is_pending(&self) -> bool {
        self.last_change.is_some()
    }

    /// When [`poll`](Self::poll) will turn true if nothing else happens (for
    /// timers).
    pub fn deadline(&self) -> Option<Instant> {
        self.last_change.map(|t| t + self.wait)
    }

    /// Whether an overflow / error happened since the last call; resets.
    pub fn take_rescan_needed(&mut self) -> bool {
        std::mem::take(&mut self.rescan_needed)
    }
}
