//! Pure approval fingerprint/state evaluation (Spec#2 §6.4–§6.5).

use std::time::{SystemTime, UNIX_EPOCH};

use crate::manifest::Manifest;
use crate::state::{ApprovalRecord, RejectionRecord};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Approved,
    Pending,
    Revoked,
    Invalid,
    Unavailable,
}

impl Verdict {
    pub(crate) fn state_str(self) -> &'static str {
        match self {
            Verdict::Approved => "approved",
            Verdict::Pending => "pending",
            Verdict::Revoked => "revoked",
            Verdict::Invalid => "invalid",
            Verdict::Unavailable => "unavailable",
        }
    }

    pub(crate) fn rejection_reason(self) -> Option<&'static str> {
        match self {
            Verdict::Approved => None,
            Verdict::Pending => Some("not_approved"),
            Verdict::Revoked => Some("revoked"),
            Verdict::Invalid => Some("fingerprint_changed"),
            Verdict::Unavailable => Some("integrity_unavailable"),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Evaluation {
    pub verdict: Verdict,
    pub capabilities: Vec<String>,
    pub execution: String,
    pub content_hash: Option<String>,
    pub integrity_error: Option<String>,
    pub approved_at: Option<String>,
    pub approved_capabilities: Option<Vec<String>>,
    pub approved_execution: Option<String>,
    pub approved_content_hash: Option<String>,
    pub changed: bool,
    pub last_rejection: Option<RejectionRecord>,
}

impl Evaluation {
    pub(crate) fn state(&self) -> &'static str {
        self.verdict.state_str()
    }
}

pub(crate) fn evaluate(
    manifest: &Manifest,
    content_hash: Result<String, String>,
    record: Option<&ApprovalRecord>,
    last_rejection: Option<&RejectionRecord>,
) -> Evaluation {
    let capabilities = manifest.capabilities.clone();
    let execution = manifest.execution.as_str().to_string();
    let (current_hash, mut integrity_error) = match content_hash {
        Ok(hash) => (Some(hash), None),
        Err(error) => (None, Some(error)),
    };

    let verdict = if integrity_error.is_some() {
        Verdict::Unavailable
    } else {
        match record {
            None => Verdict::Pending,
            Some(record) => {
                if record.state == "revoked" {
                    Verdict::Revoked
                } else if record.content_hash.is_none() {
                    if integrity_error.is_none() {
                        integrity_error = Some("批准记录缺少 content_hash".to_string());
                    }
                    Verdict::Unavailable
                } else if record.state != "approved" {
                    Verdict::Pending
                } else if record.capabilities != capabilities
                    || record.execution != execution
                    || record.content_hash != current_hash
                {
                    Verdict::Invalid
                } else {
                    Verdict::Approved
                }
            }
        }
    };

    let changed = record.is_some_and(|record| {
        record.capabilities != capabilities
            || record.execution != execution
            || record.content_hash != current_hash
    });

    Evaluation {
        verdict,
        capabilities,
        execution,
        content_hash: current_hash,
        integrity_error,
        approved_at: record
            .map(|record| record.approved_at.clone())
            .filter(|value| !value.is_empty()),
        approved_capabilities: record.map(|record| record.capabilities.clone()),
        approved_execution: record.map(|record| record.execution.clone()),
        approved_content_hash: record.and_then(|record| record.content_hash.clone()),
        changed,
        last_rejection: last_rejection.cloned(),
    }
}

/// Current UTC timestamp in RFC 3339 seconds precision (`YYYY-MM-DDTHH:MM:SSZ`).
/// Implemented directly to avoid a timezone dependency in a security path.
pub(crate) fn utc_timestamp_now() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    format_utc(seconds)
}

pub(crate) fn format_utc(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rem = seconds % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = year + if month <= 2 { 1 } else { 0 };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::ExecutionTier;

    fn manifest(capabilities: &[&str], execution: ExecutionTier) -> Manifest {
        Manifest {
            id: "p".to_string(),
            version: "1.0.0".to_string(),
            nav_glyph: String::new(),
            nav_label: String::new(),
            nav_badge: String::new(),
            capabilities: capabilities.iter().map(|s| s.to_string()).collect(),
            execution,
            workbench: None,
            backend: None,
        }
    }

    fn record(capabilities: &[&str], execution: &str, hash: Option<&str>, state: &str) -> ApprovalRecord {
        ApprovalRecord {
            capabilities: capabilities.iter().map(|s| s.to_string()).collect(),
            execution: execution.to_string(),
            content_hash: hash.map(str::to_string),
            approved_at: "2026-01-01T00:00:00Z".to_string(),
            state: state.to_string(),
        }
    }

    #[test]
    fn approval_requires_matching_fingerprint() {
        let m = manifest(&["a.b"], ExecutionTier::Backend);
        let hash = Ok("sha256:abc".to_string());
        let matching = record(&["a.b"], "backend", Some("sha256:abc"), "approved");
        assert_eq!(evaluate(&m, hash.clone(), Some(&matching), None).verdict, Verdict::Approved);
        assert_eq!(evaluate(&m, hash, None, None).verdict, Verdict::Pending);
        let changed = record(&["a.c"], "backend", Some("sha256:abc"), "approved");
        assert_eq!(evaluate(&m, Ok("sha256:abc".to_string()), Some(&changed), None).verdict, Verdict::Invalid);
        let tier = record(&["a.b"], "declarative", Some("sha256:abc"), "approved");
        assert_eq!(evaluate(&m, Ok("sha256:abc".to_string()), Some(&tier), None).verdict, Verdict::Invalid);
        let content = record(&["a.b"], "backend", Some("sha256:def"), "approved");
        assert_eq!(evaluate(&m, Ok("sha256:abc".to_string()), Some(&content), None).verdict, Verdict::Invalid);
        let revoked = record(&["a.b"], "backend", Some("sha256:abc"), "revoked");
        assert_eq!(evaluate(&m, Ok("sha256:abc".to_string()), Some(&revoked), None).verdict, Verdict::Revoked);
        let old = record(&["a.b"], "backend", None, "approved");
        assert_eq!(evaluate(&m, Ok("sha256:abc".to_string()), Some(&old), None).verdict, Verdict::Unavailable);
        let old_revoked = record(&["a.b"], "backend", None, "revoked");
        assert_eq!(evaluate(&m, Ok("sha256:abc".to_string()), Some(&old_revoked), None).verdict, Verdict::Revoked);
        assert_eq!(evaluate(&m, Err("boom".to_string()), Some(&matching), None).verdict, Verdict::Unavailable);
        assert_eq!(Verdict::Unavailable.rejection_reason(), Some("integrity_unavailable"));
    }

    #[test]
    fn utc_format_matches_known_epochs() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(format_utc(1_709_164_800), "2024-02-29T00:00:00Z");
    }
}
