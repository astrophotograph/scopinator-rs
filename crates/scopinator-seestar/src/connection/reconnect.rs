use std::time::Duration;

use tracing::debug;

/// Reconnection state with exponential backoff.
pub struct ReconnectPolicy {
    /// Current backoff duration.
    backoff: Duration,
    /// Minimum backoff.
    min_backoff: Duration,
    /// Maximum backoff.
    max_backoff: Duration,
    /// Number of consecutive failures.
    failures: u32,
    /// Upper bound of the random delay added to every wait, so that several
    /// clients that lost the same device do not reconnect in step.
    jitter: Duration,
}

/// Default upper bound of the random delay added to each reconnect wait
/// (pyscopinator adds `uniform(0, 1)` seconds).
pub const DEFAULT_JITTER: Duration = Duration::from_secs(1);

/// A uniformly distributed duration in `[0, max]`, from the standard
/// library's randomly seeded hasher (no dependency on a random-number crate).
fn random_up_to(max: Duration) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    if max.is_zero() {
        return Duration::ZERO;
    }
    let random = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    max.mul_f64((random >> 11) as f64 / (1u64 << 53) as f64)
}

impl ReconnectPolicy {
    /// The deterministic schedule: 1, 2, 4, ... 60 seconds, no jitter.
    pub fn new() -> Self {
        Self {
            backoff: Duration::from_secs(1),
            min_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(60),
            failures: 0,
            jitter: Duration::ZERO,
        }
    }

    /// The same schedule with up to `jitter` of random delay added to each wait.
    pub fn with_jitter(jitter: Duration) -> Self {
        Self {
            jitter,
            ..Self::new()
        }
    }

    /// Record a failure and return the duration to wait before retrying.
    pub fn next_backoff(&mut self) -> Duration {
        self.failures += 1;
        let wait = self.backoff + random_up_to(self.jitter);

        // Double the backoff, capped at max
        self.backoff = (self.backoff * 2).min(self.max_backoff);

        debug!(
            failures = self.failures,
            wait_secs = wait.as_secs_f32(),
            "reconnect backoff"
        );
        wait
    }

    /// Record a successful connection, resetting the backoff.
    pub fn reset(&mut self) {
        self.backoff = self.min_backoff;
        self.failures = 0;
    }

    /// Number of consecutive failures.
    pub fn failures(&self) -> u32 {
        self.failures
    }
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self::new()
    }
}

/// Wait until the client has been told to shut down (or has been dropped).
pub(crate) async fn stopped(shutdown: &mut tokio::sync::watch::Receiver<bool>) {
    // An error means the sender is gone, which is the same thing.
    let _ = shutdown.wait_for(|stop| *stop).await;
}

/// Run `work` unless the client is told to shut down first. `None` means
/// it was, and `work` was dropped where it stood.
pub(crate) async fn unless_stopped<T>(
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        () = stopped(shutdown) => None,
        value = work => Some(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const MIN_BACKOFF: Duration = Duration::from_secs(1);
    const MAX_BACKOFF: Duration = Duration::from_secs(60);

    #[test]
    fn jitter_adds_a_bounded_random_delay() {
        let jitter = Duration::from_millis(500);
        let mut waits = Vec::new();
        for _ in 0..50 {
            let mut p = ReconnectPolicy::with_jitter(jitter);
            let first = p.next_backoff();
            assert!(
                first >= MIN_BACKOFF && first <= MIN_BACKOFF + jitter,
                "{first:?}"
            );
            let second = p.next_backoff();
            let base = Duration::from_secs(2);
            assert!(second >= base && second <= base + jitter, "{second:?}");
            waits.push(first);
        }
        // Not all the same: the delay really is random.
        assert!(waits.iter().any(|w| *w != waits[0]));
        // Without jitter the schedule is exact.
        assert_eq!(ReconnectPolicy::new().next_backoff(), MIN_BACKOFF);
    }

    #[test]
    fn first_backoff_is_min() {
        let mut p = ReconnectPolicy::new();
        assert_eq!(p.next_backoff(), MIN_BACKOFF);
    }

    #[test]
    fn backoff_doubles_each_failure() {
        let mut p = ReconnectPolicy::new();
        assert_eq!(p.next_backoff(), Duration::from_secs(1));
        assert_eq!(p.next_backoff(), Duration::from_secs(2));
        assert_eq!(p.next_backoff(), Duration::from_secs(4));
        assert_eq!(p.next_backoff(), Duration::from_secs(8));
        assert_eq!(p.next_backoff(), Duration::from_secs(16));
        assert_eq!(p.next_backoff(), Duration::from_secs(32));
        // 64 capped at 60
        assert_eq!(p.next_backoff(), MAX_BACKOFF);
        assert_eq!(p.next_backoff(), MAX_BACKOFF);
    }

    #[test]
    fn reset_returns_to_initial_state() {
        let mut p = ReconnectPolicy::new();
        for _ in 0..10 {
            p.next_backoff();
        }
        p.reset();
        assert_eq!(p.failures(), 0);
        assert_eq!(p.next_backoff(), MIN_BACKOFF);
    }

    /// Parity spec (Forge task "Add ReconnectPolicy parity spec test").
    ///
    /// Literal expected schedule, deliberately not derived from the code
    /// under test: 1,2,4,8,16,32,60,60,... seconds, reset-on-success.
    /// Python oracle: `pyscopinator/src/scopinator/seestar/connection.py`
    /// (`_do_reconnect_with_backoff`): `min(1.0 * 2**min(n-1, 6), 60.0)`,
    /// reset on success — the same deterministic series. Python adds 0–1 s
    /// of jitter and has a separate reboot-detected schedule (5 s → 40 s);
    /// both are documented, not pinned, in docs/bugs/reconnect-backoff-parity.md.
    #[test]
    fn reconnect_backoff_matches_python_schedule_spec() {
        let expected_secs: [u64; 10] = [1, 2, 4, 8, 16, 32, 60, 60, 60, 60];
        let mut p = ReconnectPolicy::new();
        for (i, secs) in expected_secs.iter().enumerate() {
            assert_eq!(
                p.next_backoff(),
                Duration::from_secs(*secs),
                "failure #{}",
                i + 1
            );
            assert_eq!(p.failures(), i as u32 + 1);
        }

        // Reset-on-success: schedule restarts from the beginning, twice over.
        for _ in 0..2 {
            p.reset();
            assert_eq!(p.failures(), 0);
            for secs in &expected_secs[..8] {
                assert_eq!(p.next_backoff(), Duration::from_secs(*secs));
            }
        }

        // Reset mid-ramp (after 3 failures) also restarts at 1s.
        let mut q = ReconnectPolicy::default();
        for _ in 0..3 {
            q.next_backoff();
        }
        q.reset();
        assert_eq!(q.next_backoff(), Duration::from_secs(1));
        assert_eq!(q.next_backoff(), Duration::from_secs(2));
    }

    proptest! {
        #[test]
        fn backoff_never_exceeds_max(failures in 0u32..256) {
            let mut p = ReconnectPolicy::new();
            for _ in 0..failures {
                let wait = p.next_backoff();
                prop_assert!(wait <= MAX_BACKOFF, "exceeded max: {wait:?}");
            }
        }

        #[test]
        fn backoff_never_below_min(failures in 1u32..256) {
            let mut p = ReconnectPolicy::new();
            for _ in 0..failures {
                let wait = p.next_backoff();
                prop_assert!(wait >= MIN_BACKOFF, "below min: {wait:?}");
            }
        }

        #[test]
        fn backoff_monotonic_until_cap(failures in 1u32..32) {
            let mut p = ReconnectPolicy::new();
            let mut prev = Duration::ZERO;
            for _ in 0..failures {
                let cur = p.next_backoff();
                // Either non-decreasing, or already at the cap.
                prop_assert!(
                    cur >= prev || cur == MAX_BACKOFF,
                    "non-monotonic: {prev:?} -> {cur:?}"
                );
                prev = cur;
            }
        }

        #[test]
        fn failure_count_matches_call_count(calls in 0u32..64) {
            let mut p = ReconnectPolicy::new();
            for _ in 0..calls {
                p.next_backoff();
            }
            prop_assert_eq!(p.failures(), calls);
        }

        #[test]
        fn reset_then_retry_starts_fresh(prefix in 0u32..32, suffix in 1u32..16) {
            let mut p = ReconnectPolicy::new();
            for _ in 0..prefix {
                p.next_backoff();
            }
            p.reset();
            prop_assert_eq!(p.failures(), 0);
            // First backoff after reset is always min.
            prop_assert_eq!(p.next_backoff(), MIN_BACKOFF);
            // Subsequent backoffs follow the same doubling pattern.
            let mut expected = MIN_BACKOFF;
            for _ in 1..suffix {
                expected = (expected * 2).min(MAX_BACKOFF);
                prop_assert_eq!(p.next_backoff(), expected);
            }
        }
    }
}
