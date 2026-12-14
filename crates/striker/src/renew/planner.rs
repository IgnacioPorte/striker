//! When to renew which offer coin, after Ark Labs' Executor planner
//! (`internal/core/domain/execution/plan.go`), cut down to Striker's case: one coin per offer, one
//! intent per coin, every coin offchain.
//!
//! - A coin is **eligible** from `expiry − window` (the offer's `renewWindow`: arkd's script
//!   refuses earlier) and **due** by its **deadline**, `expiry − reserve`.
//! - Eligible coins start in deadline order, earliest first, at most `max_concurrent` intents in
//!   flight (they share batches; arkd caps a batch's intents itself).
//! - A coin past its deadline is **late**: reported, and still renewed while it lives (the head
//!   always rides, as in the Executor). A coin past its expiry is **expired**: arkd sweeps it.
//! - A coin is not renewed when a renewal would not move its expiry out by `min_gain`: a fresh
//!   batch lives `lifetime` seconds, so renewing a coin that expires after `now + lifetime −
//!   min_gain` gains less. This keeps a window longer than arkd's VTXO lifetime from renewing a
//!   coin in every batch. The lifetime is learned from the first renewal.
//! - A coin that is busy (in a round, or reserved by an RFQ quote) waits.

use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub window: Duration,
    pub reserve: Duration,
    pub min_gain: Duration,
    pub max_concurrent: usize,
}

/// One offer's coin as the planner sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate<K> {
    pub key: K,
    /// The coin's expiry, unix seconds.
    pub expires_at: u64,
    /// In a round or reserved: not now.
    pub busy: bool,
    /// After a failed attempt, not before this (unix seconds).
    pub retry_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan<K> {
    /// Renew these now, in this order.
    pub start: Vec<K>,
    /// Past their deadline, not yet expired.
    pub late: Vec<K>,
    /// Past their expiry.
    pub expired: Vec<K>,
}

impl<K> Candidate<K> {
    pub fn eligible_at(&self, p: &Policy) -> u64 {
        self.expires_at.saturating_sub(p.window.as_secs())
    }

    pub fn deadline(&self, p: &Policy) -> u64 {
        self.expires_at.saturating_sub(p.reserve.as_secs())
    }
}

/// Plans at `now` (unix seconds) with `active` renewals already in flight and `lifetime` the VTXO
/// lifetime of a fresh batch, if known.
pub fn plan<K: Clone + Ord>(
    candidates: &[Candidate<K>],
    active: usize,
    lifetime: Option<Duration>,
    policy: &Policy,
    now: u64,
) -> Plan<K> {
    let mut eligible: Vec<&Candidate<K>> = vec![];
    let mut late = vec![];
    let mut expired = vec![];
    for c in candidates {
        if c.expires_at <= now {
            expired.push(c.key.clone());
            continue;
        }
        if now < c.eligible_at(policy) {
            continue;
        }
        if let Some(l) = lifetime {
            let fresh = now.saturating_add(l.as_secs());
            if fresh < c.expires_at.saturating_add(policy.min_gain.as_secs()) {
                continue;
            }
        }
        if now > c.deadline(policy) {
            late.push(c.key.clone());
        }
        if !c.busy && now >= c.retry_at {
            eligible.push(c);
        }
    }
    eligible.sort_by(|a, b| {
        a.deadline(policy)
            .cmp(&b.deadline(policy))
            .then(a.expires_at.cmp(&b.expires_at))
            .then(a.key.cmp(&b.key))
    });
    let slots = policy.max_concurrent.saturating_sub(active);
    Plan {
        start: eligible
            .into_iter()
            .take(slots)
            .map(|c| c.key.clone())
            .collect(),
        late,
        expired,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 3_600;
    const NOW: u64 = 1_000_000;

    fn policy() -> Policy {
        Policy {
            window: Duration::from_secs(12 * HOUR),
            reserve: Duration::from_secs(900),
            min_gain: Duration::from_secs(HOUR),
            max_concurrent: 2,
        }
    }

    fn coin(key: u8, expires_in: i64) -> Candidate<u8> {
        Candidate {
            key,
            expires_at: NOW.saturating_add_signed(expires_in),
            busy: false,
            retry_at: 0,
        }
    }

    #[test]
    fn eligible_only_inside_the_window() {
        let p = policy();
        let window = (12 * HOUR) as i64;
        let out = plan(&[coin(1, window + 1), coin(2, window)], 0, None, &p, NOW);
        assert_eq!(out.start, vec![2]);
        assert!(out.late.is_empty() && out.expired.is_empty());
    }

    #[test]
    fn earliest_deadline_first_within_capacity() {
        let p = policy();
        let cs = [
            coin(1, 5 * HOUR as i64),
            coin(2, HOUR as i64),
            coin(3, 3 * HOUR as i64),
        ];
        assert_eq!(plan(&cs, 0, None, &p, NOW).start, vec![2, 3]);
        // One renewal already in flight leaves one slot.
        assert_eq!(plan(&cs, 1, None, &p, NOW).start, vec![2]);
        assert!(plan(&cs, 2, None, &p, NOW).start.is_empty());
    }

    #[test]
    fn late_coins_are_reported_and_still_renewed_expired_ones_dropped() {
        let p = policy();
        let cs = [
            coin(1, 600),
            coin(2, 0),
            coin(3, -10),
            coin(4, 2 * HOUR as i64),
        ];
        let out = plan(&cs, 0, None, &p, NOW);
        assert_eq!(out.late, vec![1]);
        assert_eq!(out.expired, vec![2, 3]);
        assert_eq!(out.start, vec![1, 4]);
    }

    #[test]
    fn busy_and_backing_off_coins_wait() {
        let p = policy();
        let mut busy = coin(1, HOUR as i64);
        busy.busy = true;
        let mut retry = coin(2, HOUR as i64);
        retry.retry_at = NOW + 1;
        let out = plan(&[busy, retry.clone()], 0, None, &p, NOW);
        assert!(out.start.is_empty());
        assert_eq!(plan(&[retry], 0, None, &p, NOW + 1).start, vec![2]);
    }

    #[test]
    fn no_renewal_that_gains_less_than_min_gain() {
        // A window longer than arkd's VTXO lifetime (a day): a coin renewed a minute ago is in
        // the window again, but renewing it would gain a minute.
        let mut p = policy();
        p.window = Duration::from_secs(7 * 24 * HOUR);
        p.reserve = Duration::from_secs(900);
        let day = Duration::from_secs(24 * HOUR);
        let fresh = coin(1, (24 * HOUR - 60) as i64);
        let older = coin(2, (23 * HOUR - 60) as i64);
        assert_eq!(
            plan(&[fresh.clone(), older], 0, Some(day), &p, NOW).start,
            vec![2]
        );
        // Without a known lifetime (a fresh start), every eligible coin renews.
        assert_eq!(plan(&[fresh], 0, None, &p, NOW).start, vec![1]);
    }
}
