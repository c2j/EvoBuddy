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

/// SplitMix64 finalizer over explicit entropy and a per-process counter.
/// It deliberately takes no process id: the same seed and counter derive the
/// same suffix in every process.
fn rand_suffix(entropy: u64, tick: u64) -> u64 {
    let mut x = entropy ^ tick.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Random suffix for ids, sourced from the system CSPRNG with a non-pid
/// fallback so ids stay collision-resistant across processes.
fn rand16() -> u64 {
    let tick = COUNTER.fetch_add(1, Ordering::Relaxed);
    let entropy = entropy_source();
    rand_suffix(entropy, tick)
}

fn entropy_source() -> u64 {
    #[cfg(test)]
    if std::env::var_os("EB_KERNEL_RAND_TEST_FALLBACK").is_some() {
        return fallback_entropy();
    }
    random_u64().unwrap_or_else(fallback_entropy)
}

#[cfg(unix)]
fn random_u64() -> Option<u64> {
    use std::io::Read;
    let mut bytes = [0u8; 8];
    std::fs::File::open("/dev/urandom")
        .ok()?
        .read_exact(&mut bytes)
        .ok()?;
    Some(u64::from_le_bytes(bytes))
}

#[cfg(windows)]
fn random_u64() -> Option<u64> {
    let mut bytes = [0u8; 8];
    extern "system" {
        fn SystemFunction036(buf: *mut u8, len: u32) -> u8;
    }
    let ok = unsafe { SystemFunction036(bytes.as_mut_ptr(), bytes.len() as u32) };
    (ok != 0).then(|| u64::from_le_bytes(bytes))
}

#[cfg(not(any(unix, windows)))]
fn random_u64() -> Option<u64> {
    None
}

/// Fallback entropy when no CSPRNG can be read: clock, stack address and the
/// caller's counter. Process id stays out so a seeded derivation is stable
/// across processes.
fn fallback_entropy() -> u64 {
    let nanos = fallback_nanos();
    let stack = fallback_stack_address();
    (nanos as u64)
        ^ ((nanos >> 64) as u64).rotate_left(29)
        ^ stack.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

fn fallback_nanos() -> u128 {
    #[cfg(test)]
    if let Some(nanos) = std::env::var("EB_KERNEL_RAND_TEST_NANOS")
        .ok()
        .and_then(|value| value.parse::<u128>().ok())
    {
        return nanos;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn fallback_stack_address() -> u64 {
    #[cfg(test)]
    if let Some(stack) = std::env::var("EB_KERNEL_RAND_TEST_STACK")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        return stack;
    }
    let probe = 0u8;
    std::hint::black_box(&probe) as *const u8 as u64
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

    /// The production random entry must carry no process id. Two child
    /// processes run the real `rand16` -> `fallback_entropy` path with the
    /// same clock/stack inputs; if either production function mixes in the
    /// pid, their outputs diverge.
    #[test]
    fn random_suffix_carries_no_process_id() {
        const TEST: &str = "id::tests::random_suffix_carries_no_process_id";
        const NANOS: &str = "1700000000123456789";
        const STACK: &str = "123456789";
        if std::env::var_os("EB_KERNEL_RAND_TEST_FALLBACK").is_some() {
            println!("RAND_PID={}", std::process::id());
            println!("RAND_SUFFIX={:016x}", rand16());
            return;
        }

        let exe = std::env::current_exe().expect("the test binary");
        let mut seen: Vec<(u32, String)> = Vec::new();
        for _ in 0..6 {
            let out = std::process::Command::new(&exe)
                .args(["--exact", TEST, "--nocapture"])
                .env("EB_KERNEL_RAND_TEST_FALLBACK", "1")
                .env("EB_KERNEL_RAND_TEST_NANOS", NANOS)
                .env("EB_KERNEL_RAND_TEST_STACK", STACK)
                .output()
                .expect("the child test binary runs");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = String::from_utf8_lossy(&out.stdout);
            let field = |key: &str| {
                text.lines()
                    .find_map(|line| line.strip_prefix(key))
                    .unwrap_or_else(|| panic!("the child printed no {key}: {text}"))
                    .to_string()
            };
            seen.push((field("RAND_PID=").parse().unwrap(), field("RAND_SUFFIX=")));
            if seen.iter().any(|(pid, _)| *pid != seen[0].0) {
                break;
            }
        }
        let first = seen[0].clone();
        assert!(
            seen.iter().any(|(pid, _)| *pid != first.0),
            "the probe needs two different processes: {seen:?}"
        );
        for (pid, suffix) in &seen {
            assert_eq!(suffix, &first.1, "pid {pid} derived another suffix: {seen:?}");
        }

        let nanos: u128 = NANOS.parse().unwrap();
        let stack: u64 = STACK.parse().unwrap();
        let entropy = (nanos as u64)
            ^ ((nanos >> 64) as u64).rotate_left(29)
            ^ stack.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        assert_eq!(
            format!("{:016x}", rand_suffix(entropy, 0)),
            first.1,
            "the child must have used the production fallback entropy path"
        );
        assert_ne!(
            rand_suffix(entropy, 1),
            rand_suffix(entropy, 0),
            "the counter must still separate two ids"
        );
        assert_ne!(
            rand_suffix(entropy.wrapping_add(1), 0),
            rand_suffix(entropy, 0),
            "a different seed must derive another suffix"
        );
        // Production ids still differ and stay well-formed.
        let a = RunId::new();
        let b = RunId::new();
        assert_ne!(a, b);
        assert!(a.as_str().starts_with("run_"));
    }
}
