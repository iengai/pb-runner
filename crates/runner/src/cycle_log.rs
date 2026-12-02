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
//! The `no ideal orders` de-duplication key ([`idle_key`]) deliberately leaves
//! out the fields that follow the mark price every cycle (`balance_raw`, which
//! carries unrealised PnL, and `effective_min_cost`): with them in, six
//! consecutive lines on 2026-12-02 (stream f36a86e3, 06:21 UTC) all differed
//! in the 4th decimal of `balance_raw` alone and nothing was ever suppressed.
//! The WARN line that is written still carries every field.
//!
//! Cycles that did anything (cancel, create, defer, skip, warn, fail) are
//! logged at INFO exactly as before. The policy is pure over an injected
//! clock so it is unit-testable; `main.rs` owns the `tracing` calls.

use std::fmt::Debug;
use std::time::{Duration, Instant};

/// One symbol of the engine input that carries a position or is untradable:
/// the two states that turn an idle cycle from "nothing to do" into a fault
/// worth looking at. Symbols that are tradable and flat are not listed.
#[derive(Debug, Clone, PartialEq)]
pub struct PositionRow {
    pub idx: f64,
    pub tradable: bool,
    /// Follows the price every cycle: shown, never compared.
    pub min_cost: f64,
    pub long_size: f64,
    pub long_price: f64,
    pub short_size: f64,
    pub short_price: f64,
}

pub fn position_rows(input: &serde_json::Value) -> Vec<PositionRow> {
    let f = |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_f64()).unwrap_or(0.0);
    let mut out = Vec::new();
    for s in input
        .get("symbols")
        .and_then(|s| s.as_array())
        .unwrap_or(&Vec::new())
    {
        let tradable = s.get("tradable").and_then(|t| t.as_bool()).unwrap_or(true);
        let side = |k: &str| {
            s.get(k)
                .and_then(|x| x.get("position"))
                .map(|p| (f(p, "size"), f(p, "price")))
                .unwrap_or((0.0, 0.0))
        };
        let (long_size, long_price) = side("long");
        let (short_size, short_price) = side("short");
        if tradable && long_size == 0.0 && short_size == 0.0 {
            continue;
        }
        out.push(PositionRow {
            idx: f(s, "symbol_idx"),
            tradable,
            min_cost: f(s, "effective_min_cost"),
            long_size,
            long_price,
            short_size,
            short_price,
        });
    }
    out
}

/// `idx:tradable:min_cost:long_size@price/short_size@price` per row, for the
/// log line. `none` when every symbol is tradable and flat.
pub fn positions_summary(rows: &[PositionRow]) -> String {
    if rows.is_empty() {
        return "none".to_string();
    }
    rows.iter()
        .map(|r| {
            format!(
                "{}:tradable={}:min_cost={}:long={}@{}:short={}@{}",
                r.idx,
                r.tradable,
                r.min_cost,
                r.long_size,
                r.long_price,
                r.short_size,
                r.short_price
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// De-duplication key for `no ideal orders this cycle`: `balance` (the wallet
/// balance, not `balance_raw`), each row without `min_cost`, the engine's
/// per-symbol states and loss-gate blocks. Two cycles with the same key are
/// the same situation as far as the log needs to tell them apart.
pub fn idle_key<S: Debug, L: Debug>(
    balance: Option<&serde_json::Value>,
    rows: &[PositionRow],
    states: &S,
    loss_gate_blocks: &L,
) -> String {
    let mut key = format!("{balance:?}|");
    for r in rows {
        key.push_str(&format!(
            "{}:{}:{}@{}/{}@{};",
            r.idx, r.tradable, r.long_size, r.long_price, r.short_size, r.short_price
        ));
    }
    key.push_str(&format!("|{states:?}|{loss_gate_blocks:?}"));
    key
}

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

    fn input(balance_raw: f64, min_cost: f64, long_size: f64) -> serde_json::Value {
        serde_json::json!({
            "balance": 336.29626183,
            "balance_raw": balance_raw,
            "symbols": [
                {"symbol_idx": 3, "tradable": true, "effective_min_cost": min_cost,
                 "long": {"position": {"size": long_size, "price": 1.339}},
                 "short": {"position": {"size": 0.0, "price": 0.0}}},
                {"symbol_idx": 7, "tradable": true, "effective_min_cost": 5.0,
                 "long": {"position": {"size": 0.0, "price": 0.0}},
                 "short": {"position": {"size": 0.0, "price": 0.0}}}
            ]
        })
    }

    fn key(v: &serde_json::Value) -> String {
        idle_key(v.get("balance"), &position_rows(v), &"states", &"blocks")
    }

    #[test]
    fn price_following_fields_do_not_break_idle_dedup() {
        // The 2026-12-02 stream: balance_raw and min_cost move with the price
        // every cycle while nothing about the situation changed.
        let a = input(335.65385021, 0.1477, 80.3);
        let b = input(335.65183382, 0.1478, 80.3);
        assert_eq!(key(&a), key(&b));
        let mut p = CyclePolicy::new();
        let t = t0();
        assert_eq!(p.no_ideal_orders(t, key(&a)), IdleVerdict::Full);
        assert_eq!(
            p.no_ideal_orders(t + Duration::from_secs(1), key(&b)),
            IdleVerdict::Suppressed
        );
        // The displayed summary still carries min_cost, and a position change
        // is a different situation.
        assert!(positions_summary(&position_rows(&b)).contains("min_cost=0.1478"));
        let c = input(335.65183382, 0.1478, 81.7);
        assert_eq!(
            p.no_ideal_orders(t + Duration::from_secs(2), key(&c)),
            IdleVerdict::Full
        );
        // Flat tradable symbols are not part of the key or the summary.
        assert_eq!(position_rows(&b).len(), 1);
        assert_eq!(positions_summary(&[]), "none");
    }
}
