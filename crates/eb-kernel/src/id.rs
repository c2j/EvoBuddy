//! Stable identities for the kernel's four object kinds plus sessions and
//! approvals (FEAT#55 §3).
//!
//! Ids are generated once, at the moment the object is persisted, and never
//! regenerated: a `DispatchId` names exactly one execution attempt, so a retry
//! always gets a fresh id and late events from an old attempt cannot settle
//! the new one.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// splitmix64 finalizer over (pid, time, counter); enough entropy for a
/// collision-resistant suffix without a rand dependency.
fn rand16() -> u64 {
    let tick = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut x = (std::process::id() as u64)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ now_ms().wrapping_mul(0xBF58_476D_1CE4_E5B9)
        ^ tick.wrapping_mul(0x94D0_49BB_1331_11EB);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

pub(crate) fn rand_pub() -> u64 {
    rand16()
}

macro_rules! id_type {
    ($name:ident, $prefix:literal) => {
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            /// Generate a fresh id. Public so harnesses/tests can seed state;
            /// production ids come from the kernel itself.
            pub fn new() -> Self {
                Self(format!(
                    "{}_{:x}{:x}{:04x}",
                    $prefix,
                    now_ms(),
                    COUNTER.fetch_add(1, Ordering::Relaxed),
                    rand16() & 0xffff
                ))
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl std::str::FromStr for $name {
            type Err = ();
            fn from_str(s: &str) -> Result<Self, ()> {
                if s.starts_with(concat!($prefix, "_")) && s.len() > $prefix.len() + 1 {
                    Ok(Self(s.to_string()))
                } else {
                    Err(())
                }
            }
        }
    };
}

id_type!(RunId, "run");
id_type!(TaskId, "task");
id_type!(DispatchId, "disp");
id_type!(WorkerId, "wrk");
id_type!(SessionId, "sess");
id_type!(ApprovalId, "appr");
id_type!(LegacyGrantId, "grant");
id_type!(MessageId, "msg");
id_type!(QuestionId, "qst");
id_type!(WorktreeId, "wt");

/// Caller-supplied dedup key for create/dispatch/approval requests. The kernel
/// stores `key -> entity` so a retried request replays the original result
/// instead of causing a second side effect (P0.2).
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct IdempotencyKey(pub String);

impl IdempotencyKey {
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }
    /// Derive a key from request content when the caller supplies none.
    pub fn derive(parts: &[&str]) -> Self {
        // FNV-1a over the joined parts; collisions only cost a replay check,
        // and the stored target id disambiguates on lookup.
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for part in parts {
            for b in part.bytes() {
                hash ^= b as u64;
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            hash ^= 0xff;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Self(format!("auto_{hash:016x}"))
    }
}

impl fmt::Display for IdempotencyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_prefixed() {
        let a = RunId::new();
        let b = RunId::new();
        assert_ne!(a, b);
        assert!(a.as_str().starts_with("run_"));
        let parsed: RunId = a.as_str().parse().unwrap();
        assert_eq!(parsed, a);
        assert!("task_1".parse::<RunId>().is_err());
    }

    #[test]
    fn idempotency_derive_is_stable() {
        assert_eq!(
            IdempotencyKey::derive(&["run", "goal"]),
            IdempotencyKey::derive(&["run", "goal"])
        );
        assert_ne!(
            IdempotencyKey::derive(&["a"]),
            IdempotencyKey::derive(&["b"])
        );
    }
}
