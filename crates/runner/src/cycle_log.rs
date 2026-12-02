//! Log-volume policy for the live loop's per-cycle lines.
//!
//! The runner plans roughly every second, so three lines per cycle
//! (`planned`, `no ideal orders this cycle`, `wave done`) were 99% of the
//! bytes the v8 task group wrote to CloudWatch (2026-11: 17 GB/month, 67% of
//! it the `no ideal orders` payload repeated unchanged every cycle). The two
//! diagnostic properties those lines carried are kept:
//!
//! - an idle cycle must stay diagnosable from the log alone, so the full
//!   `no ideal orders` payload is still written whenever it *changes* (and as
//!   a periodic reminder while it does not);
//! - liveness and loop timing must stay readable, so idle cycles roll up into
//!   a periodic heartbeat carrying the cycle count and the max/mean cycle time.
//!
//! Cycles that did anything (cancel, create, defer, skip, warn, fail) are
//! logged at INFO exactly as before. The policy is pure over an injected
//! clock so it is unit-testable; `main.rs` owns the `tracing` calls.

use std::time::{Duration, Instant};

/// Idle cycles roll up into one heartbeat line per this interval.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);
/// An unchanged `no ideal orders` payload is re-logged in full this often.
pub const IDLE_PAYLOAD_REMINDER: Duration = Duration::from_secs(10 * 60);

/// Rolling heartbeat over the cycles since the last emitted line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heartbeat {
    /// Loop cycles folded into this heartbeat.
    pub cycles: u32,
    /// Of which, cycles that were logged at INFO on their own (had actions).
    pub active: u32,
    pub ms_max: u128,
    pub ms_mean: u128,
}

#[derive(Debug)]
pub struct CyclePolicy {
    hb_since: Option<Instant>,
    hb_cycles: u32,
    hb_active: u32,
    hb_ms_max: u128,
    hb_ms_sum: u128,
    /// `Some` while the previous cycle planned nothing: the payload that was
    /// last written in full, when, and how many empty cycles have run since
    /// the last non-empty one.
    idle: Option<IdleState>,
}

#[derive(Debug)]
struct IdleState {
    payload: String,
    last_full: Instant,
    empty_cycles: u64,
}

/// What `main.rs` should do with this cycle's `no ideal orders` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdleVerdict {
    /// Write the full payload at WARN (first empty cycle, payload changed, or
    /// reminder due).
    Full,
    /// Same payload as the last full line and no reminder due yet.
    Suppressed,
}

impl Default for CyclePolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl CyclePolicy {
    pub fn new() -> Self {
        Self {
            hb_since: None,
            hb_cycles: 0,
            hb_active: 0,
            hb_ms_max: 0,
            hb_ms_sum: 0,
            idle: None,
        }
    }

    /// Record one cycle. Returns the heartbeat to emit if the interval has
    /// elapsed; the caller logs it at INFO and the window restarts.
    pub fn record_cycle(&mut self, now: Instant, ms: u128, active: bool) -> Option<Heartbeat> {
        let since = *self.hb_since.get_or_insert(now);
        self.hb_cycles += 1;
        self.hb_active += u32::from(active);
        self.hb_ms_max = self.hb_ms_max.max(ms);
        self.hb_ms_sum += ms;
        if now.duration_since(since) < HEARTBEAT_INTERVAL {
            return None;
        }
        let hb = Heartbeat {
            cycles: self.hb_cycles,
            active: self.hb_active,
            ms_max: self.hb_ms_max,
            ms_mean: self.hb_ms_sum / u128::from(self.hb_cycles.max(1)),
        };
        self.hb_since = Some(now);
        self.hb_cycles = 0;
        self.hb_active = 0;
        self.hb_ms_max = 0;
        self.hb_ms_sum = 0;
        Some(hb)
    }

    /// A cycle that planned no ideal orders. `payload` is the rendered
    /// diagnostic fields; it is compared as a whole.
    pub fn no_ideal_orders(&mut self, now: Instant, payload: String) -> IdleVerdict {
        match &mut self.idle {
            Some(st) => {
                st.empty_cycles += 1;
                let changed = st.payload != payload;
                if changed || now.duration_since(st.last_full) >= IDLE_PAYLOAD_REMINDER {
                    st.payload = payload;
                    st.last_full = now;
                    IdleVerdict::Full
                } else {
                    IdleVerdict::Suppressed
                }
            }
            None => {
                self.idle = Some(IdleState {
                    payload,
                    last_full: now,
                    empty_cycles: 1,
                });
                IdleVerdict::Full
            }
        }
    }

    /// A cycle that planned at least one ideal order. Returns the number of
    /// empty cycles the idle stretch just ended lasted, if there was one, so
    /// the resumption can be logged once.
    pub fn ideal_orders_resumed(&mut self) -> Option<u64> {
        self.idle.take().map(|st| st.empty_cycles)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Instant {
        Instant::now()
    }

    #[test]
    fn heartbeat_rolls_up_idle_cycles_once_per_interval() {
        let mut p = CyclePolicy::new();
        let start = t0();
        assert_eq!(p.record_cycle(start, 10, false), None);
        assert_eq!(
            p.record_cycle(start + Duration::from_secs(30), 30, true),
            None
        );
        let hb = p
            .record_cycle(start + HEARTBEAT_INTERVAL, 20, false)
            .expect("interval elapsed");
        assert_eq!(
            hb,
            Heartbeat {
                cycles: 3,
                active: 1,
                ms_max: 30,
                ms_mean: 20
            }
        );
        // Window restarts from the emitting cycle.
        assert_eq!(
            p.record_cycle(
                start + HEARTBEAT_INTERVAL + Duration::from_secs(1),
                5,
                false
            ),
            None
        );
        let hb = p
            .record_cycle(start + 2 * HEARTBEAT_INTERVAL, 7, false)
            .unwrap();
        assert_eq!(hb.cycles, 2);
        assert_eq!(hb.ms_max, 7);
        assert_eq!(hb.ms_mean, 6);
    }

    #[test]
    fn idle_payload_logged_on_first_change_and_reminder_only() {
        let mut p = CyclePolicy::new();
        let start = t0();
        let a = "balance=1 states=x".to_string();
        assert_eq!(p.no_ideal_orders(start, a.clone()), IdleVerdict::Full);
        assert_eq!(
            p.no_ideal_orders(start + Duration::from_secs(1), a.clone()),
            IdleVerdict::Suppressed
        );
        // Changed payload: full again, and the reminder clock restarts.
        let b = "balance=2 states=x".to_string();
        let t_b = start + Duration::from_secs(2);
        assert_eq!(p.no_ideal_orders(t_b, b.clone()), IdleVerdict::Full);
        assert_eq!(
            p.no_ideal_orders(
                t_b + IDLE_PAYLOAD_REMINDER - Duration::from_secs(1),
                b.clone()
            ),
            IdleVerdict::Suppressed
        );
        assert_eq!(
            p.no_ideal_orders(t_b + IDLE_PAYLOAD_REMINDER, b.clone()),
            IdleVerdict::Full
        );
        // Resumption reports the whole empty stretch and resets, so the next
        // empty cycle is logged in full even with the old payload.
        assert_eq!(p.ideal_orders_resumed(), Some(5));
        assert_eq!(p.ideal_orders_resumed(), None);
        assert_eq!(p.no_ideal_orders(start, b), IdleVerdict::Full);
    }
}
