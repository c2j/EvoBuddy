//! Control vs observer sessions and the exit→cancel contract (FEAT#55 §2,
//! P0.1).
//!
//! A `Control` session owns the runs it creates; closing it (explicitly or by
//! drop) requests cancellation of every run it owns. An `Observer` session —
//! queries, watching, approval answers, short-lived CLI/MCP calls — owns
//! nothing and its exit cancels nothing. Heartbeat staleness is a pure
//! function here so the detection window is testable without real time.

use crate::id::SessionId;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    /// Launch/control entry (desktop main process, long-lived CLI, coordinator
    /// host). Exit → cancel owned runs.
    Control,
    /// Query/watch/answer-only client. Exit cancels nothing.
    Observer,
}

impl SessionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionKind::Control => "control",
            SessionKind::Observer => "observer",
        }
    }
}

/// Runtime session state. Not persisted: after an owner crash every session
/// is gone anyway, and runs are frozen by reconcile instead.
#[derive(Debug)]
pub struct SessionState {
    pub id: SessionId,
    pub kind: SessionKind,
    pub last_seen_ms: u64,
    /// Consecutive missed heartbeats (control sessions only are reaped).
    pub missed: u32,
}

/// Default liveness policy (design doc §2.2): heartbeat ~2s, three misses
/// ≈6s detection window, then the normal cancel path with its own grace.
pub const HEARTBEAT_INTERVAL_MS: u64 = 2_000;
pub const MISSED_LIMIT: u32 = 3;

/// Pure reaper: mark sessions stale and return the ids that crossed the
/// missed-heartbeat limit. `now_ms` is injected for tests.
pub fn reap_stale(
    sessions: &mut std::collections::HashMap<SessionId, SessionState>,
    now_ms: u64,
    heartbeat_interval_ms: u64,
    missed_limit: u32,
) -> Vec<SessionId> {
    let mut reaped = Vec::new();
    for (id, s) in sessions.iter_mut() {
        if now_ms.saturating_sub(s.last_seen_ms) > heartbeat_interval_ms {
            s.missed += 1;
        } else {
            s.missed = 0;
        }
        if s.kind == SessionKind::Control && s.missed >= missed_limit {
            reaped.push(id.clone());
        }
    }
    reaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::now_ms;

    fn sess(kind: SessionKind) -> (SessionId, SessionState) {
        let id = SessionId::new();
        (
            id.clone(),
            SessionState { id, kind, last_seen_ms: 0, missed: 0 },
        )
    }

    #[test]
    fn control_session_reaped_after_missed_window_observer_never() {
        let mut map = std::collections::HashMap::new();
        let (cid, cs) = sess(SessionKind::Control);
        let (oid, os) = sess(SessionKind::Observer);
        map.insert(cid.clone(), cs);
        map.insert(oid.clone(), os);

        // Within the window: nothing reaped.
        let t0 = now_ms();
        for s in map.values_mut() {
            s.last_seen_ms = t0;
        }
        assert!(reap_stale(&mut map, t0 + HEARTBEAT_INTERVAL_MS, HEARTBEAT_INTERVAL_MS, MISSED_LIMIT).is_empty());
        // Each reap_stale call is one heartbeat-window check; three consecutive
        // misses (no heartbeat in between) reaps only the control session.
        let t1 = t0 + HEARTBEAT_INTERVAL_MS * (MISSED_LIMIT as u64 + 1);
        for _ in 0..MISSED_LIMIT {
            let reaped = reap_stale(&mut map, t1, HEARTBEAT_INTERVAL_MS, MISSED_LIMIT);
            if !reaped.is_empty() {
                assert_eq!(reaped, vec![cid.clone()]);
                break;
            }
        }
        assert_eq!(map[&cid].missed, MISSED_LIMIT);
        assert!(map.contains_key(&oid));
    }

    #[test]
    fn heartbeat_resets_missed_count() {
        let mut map = std::collections::HashMap::new();
        let (cid, mut cs) = sess(SessionKind::Control);
        cs.missed = 2;
        cs.last_seen_ms = 100;
        map.insert(cid.clone(), cs);
        let reaped = reap_stale(&mut map, 100 + HEARTBEAT_INTERVAL_MS, HEARTBEAT_INTERVAL_MS, MISSED_LIMIT);
        assert!(reaped.is_empty());
        assert_eq!(map[&cid].missed, 0);
    }
}
