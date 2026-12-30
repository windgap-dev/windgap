//! Gives memory back to the system after the cluster got smaller.
//!
//! The allocator of the C library keeps the memory of what was freed, for
//! the next use. A controller that once held thousands of routes would keep
//! that size for as long as it runs.

use std::time::{Duration, Instant};

/// Passes that free memory come in bursts. The memory goes back when a burst
/// has been over for this long.
const QUIET: Duration = Duration::from_secs(2);
/// In a burst without an end the memory goes back this often.
const LONGEST: Duration = Duration::from_secs(10);

/// Whether freed memory is still to go back, and since when.
#[derive(Default)]
pub struct Freed {
    /// The first and the last pass that freed memory since it last went back.
    owed: Option<(Instant, Instant)>,
}

impl Freed {
    /// A pass may have freed memory.
    pub fn owe(&mut self) {
        self.owe_at(Instant::now());
    }

    fn owe_at(&mut self, now: Instant) {
        let first = self.owed.map_or(now, |(first, _)| first);
        self.owed = Some((first, now));
    }

    fn at(&self) -> Option<Instant> {
        self.owed.map(|(first, last)| (last + QUIET).min(first + LONGEST))
    }

    /// Waits until the memory is to go back: for ever when none is owed.
    pub async fn due(&self) {
        match self.at() {
            Some(at) => tokio::time::sleep_until(at.into()).await,
            None => std::future::pending().await,
        }
    }

    pub fn give_back(&mut self) {
        self.owed = None;
        release();
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn release() {
    // SAFETY: the call takes no pointer, and the allocator takes its own locks for it.
    unsafe { libc::malloc_trim(0) };
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn release() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_goes_back_when_nothing_was_freed() {
        assert_eq!(Freed::default().at(), None);
    }

    #[test]
    fn memory_goes_back_when_a_burst_is_over() {
        let start = Instant::now();
        let mut freed = Freed::default();
        freed.owe_at(start);
        assert_eq!(freed.at(), Some(start + QUIET));
        freed.owe_at(start + Duration::from_secs(1));
        assert_eq!(freed.at(), Some(start + Duration::from_secs(1) + QUIET));
    }

    #[test]
    fn a_burst_without_an_end_does_not_keep_the_memory() {
        let start = Instant::now();
        let mut freed = Freed::default();
        for second in 0..60 {
            freed.owe_at(start + Duration::from_secs(second));
        }
        assert_eq!(freed.at(), Some(start + LONGEST));
    }

    #[test]
    fn after_memory_went_back_nothing_is_owed() {
        let mut freed = Freed::default();
        freed.owe();
        freed.give_back();
        assert_eq!(freed.at(), None);
    }
}
