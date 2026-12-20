use std::time::{Duration, Instant};

/// The default of [`crate::Options::drain_limit`].
pub(crate) const DRAIN_LIMIT: Duration = Duration::from_secs(5);

/// A limit kept in a tree as nanoseconds, in 8 bytes instead of a
/// `Duration`'s 16: a tree and a `Child` together then stay within 128
/// bytes, which the compiler moves without a call to `memcpy`. A limit
/// beyond `u64::MAX` nanoseconds, about 584 years, means no limit.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limit(u64);

impl Limit {
    pub(crate) fn new(limit: Duration) -> Self {
        Self(u64::try_from(limit.as_nanos()).unwrap_or(u64::MAX))
    }

    pub(crate) fn get(self) -> Duration {
        if self.0 == u64::MAX {
            Duration::MAX
        } else {
            Duration::from_nanos(self.0)
        }
    }
}

/// Waits between emptiness checks: short at first, since a killed tree
/// usually empties within a millisecond, then doubling up to 10 ms.
pub(crate) struct Poll(Duration);

impl Poll {
    const FIRST: Duration = Duration::from_micros(50);
    const MAX: Duration = Duration::from_millis(10);

    pub(crate) fn new() -> Self {
        Self(Self::FIRST)
    }

    fn next(&mut self) -> Duration {
        let wait = self.0;
        self.0 = (self.0 * 2).min(Self::MAX);
        wait
    }
}

/// A deadline `limit` from the first time it is asked for. Callers that
/// finish without asking for the deadline never read the clock. A limit
/// too long to add to the clock is no deadline.
pub(crate) struct Deadline {
    limit: Duration,
    at: Option<Option<Instant>>,
}

impl Deadline {
    pub(crate) fn after(limit: Duration) -> Self {
        Self { limit, at: None }
    }

    pub(crate) fn get(&mut self) -> Option<Instant> {
        *self
            .at
            .get_or_insert_with(|| Instant::now().checked_add(self.limit))
    }
}

/// The next wait of `poll`, cut to what is left before `deadline`; `None`
/// once the deadline has passed. No deadline means no limit.
pub(crate) fn pause(poll: &mut Poll, deadline: Option<Instant>) -> Option<Duration> {
    let wait = poll.next();
    match deadline {
        None => Some(wait),
        Some(deadline) => {
            let left = deadline.checked_duration_since(Instant::now())?;
            (!left.is_zero()).then(|| wait.min(left))
        }
    }
}

#[cfg(feature = "tokio")]
pub(crate) const TOKIO_RECHECK: Duration = Duration::from_millis(100);

pub(crate) fn remaining(deadline: Option<Instant>, unbounded: Duration) -> Duration {
    deadline.map_or(unbounded, |at| at.saturating_duration_since(Instant::now()))
}

/// Spaces out the scans for zombies, which read every process on Linux:
/// counting the calls that would scan, it scans on the 1st, 2nd, 4th and
/// 8th, then on every 16th. A count, not a clock, keeps the tree small and
/// reads no time; with the waits' backoff the 16th call comes after about
/// 160 ms at most.
#[cfg(unix)]
#[derive(Debug)]
pub(crate) struct Scan(u32);

#[cfg(unix)]
impl Scan {
    const EARLY_LAST: u32 = 8;
    const INTERVAL: u32 = 16;

    pub(crate) fn new() -> Self {
        Self(0)
    }

    pub(crate) fn due(&mut self) -> bool {
        self.0 = self.0.saturating_add(1);
        self.0.is_power_of_two() && self.0 <= Self::EARLY_LAST
            || self.0.is_multiple_of(Self::INTERVAL)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::Scan;

    #[test]
    fn scan_checks_powers_of_two_then_every_sixteenth_call() {
        let mut scan = Scan::new();
        let due: Vec<_> = (1..=32).filter(|_| scan.due()).collect();
        assert_eq!(due, [1, 2, 4, 8, 16, 32]);
    }
}
