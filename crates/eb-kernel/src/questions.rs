//! Questions and answers (FEAT#55 phase 2, issue §4).
//!
//! A question is a durable request bound to a request id, a Dispatch and a
//! validity state. The answer must carry the current `version`: an invalidated
//! or expired question bumps it, so a late answer is stale and — crucially —
//! can never resume an execution that was cancelled in the meantime.

use crate::id::*;
use serde::{Deserialize, Serialize};

/// Cap on the question text kept in the durable snapshot.
pub const QUESTION_TEXT_CAP: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionStatus {
    /// Waiting for an answer. Only this state may be answered.
    Open,
    /// Answered while still valid.
    Answered,
    /// The dispatch/run it belongs to can no longer act on an answer.
    Invalidated,
    /// Nobody answered within `expires_at_ms`.
    Expired,
}

impl QuestionStatus {
    pub fn is_open(self) -> bool {
        self == QuestionStatus::Open
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuestionRecord {
    pub id: QuestionId,
    pub run: RunId,
    #[serde(default)]
    pub task: Option<TaskId>,
    /// The execution attempt this question belongs to. An answer is only
    /// deliverable while that attempt is still executable.
    #[serde(default)]
    pub dispatch: Option<DispatchId>,
    pub question: String,
    pub status: QuestionStatus,
    /// Incremented on every invalidation/expiry so a late answer is stale.
    pub version: u64,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    #[serde(default)]
    pub answer: Option<String>,
    #[serde(default)]
    pub answered_at_ms: Option<u64>,
    /// Session that asked (a worker's question inherits its run's session).
    #[serde(default)]
    pub requester_session: Option<SessionId>,
}

#[derive(Debug)]
pub enum QuestionError {
    NotFound(QuestionId),
    /// Already answered, invalidated or expired: an answer now changes nothing.
    NotOpen(QuestionId),
    Stale { question: QuestionId, expected: u64, got: u64 },
    Expired(QuestionId),
}

impl std::fmt::Display for QuestionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QuestionError::NotFound(id) => write!(f, "question {id} not found"),
            QuestionError::NotOpen(id) => write!(f, "question {id} is not open"),
            QuestionError::Stale { question, expected, got } => write!(
                f,
                "question {question} version mismatch: have {got}, current {expected}"
            ),
            QuestionError::Expired(id) => write!(f, "question {id} expired"),
        }
    }
}
impl std::error::Error for QuestionError {}

/// Validate an answer against the persisted record. Pure — the kernel applies
/// the transition after this passes. Expiry is checked before the version so a
/// timed-out question reports the reason a caller can act on.
pub fn check_answer(record: &QuestionRecord, version: u64, now_ms: u64) -> Result<(), QuestionError> {
    if record.status != QuestionStatus::Open {
        return Err(QuestionError::NotOpen(record.id.clone()));
    }
    if now_ms > record.expires_at_ms {
        return Err(QuestionError::Expired(record.id.clone()));
    }
    if version != record.version {
        return Err(QuestionError::Stale {
            question: record.id.clone(),
            expected: record.version,
            got: version,
        });
    }
    Ok(())
}

/// Invalidate every open question matching `predicate`. Bumps `version`, so an
/// answer already in flight is stale on arrival.
pub fn invalidate(
    questions: &mut [QuestionRecord],
    predicate: impl Fn(&QuestionRecord) -> bool,
) -> Vec<QuestionId> {
    let mut out = Vec::new();
    for q in questions.iter_mut() {
        if q.status == QuestionStatus::Open && predicate(q) {
            q.status = QuestionStatus::Invalidated;
            q.version += 1;
            out.push(q.id.clone());
        }
    }
    out
}

/// Expire every open question past its deadline. Bumps `version` as well.
pub fn expire(questions: &mut [QuestionRecord], now_ms: u64) -> Vec<QuestionId> {
    let mut out = Vec::new();
    for q in questions.iter_mut() {
        if q.status == QuestionStatus::Open && now_ms > q.expires_at_ms {
            q.status = QuestionStatus::Expired;
            q.version += 1;
            out.push(q.id.clone());
        }
    }
    out
}

pub fn cap_text(text: String) -> String {
    if text.len() <= QUESTION_TEXT_CAP {
        return text;
    }
    let mut end = QUESTION_TEXT_CAP;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].to_string();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> QuestionRecord {
        QuestionRecord {
            id: QuestionId::new(),
            run: RunId::new(),
            task: None,
            dispatch: Some(DispatchId::new()),
            question: "which file?".into(),
            status: QuestionStatus::Open,
            version: 2,
            created_at_ms: 0,
            expires_at_ms: 1_000,
            answer: None,
            answered_at_ms: None,
            requester_session: None,
        }
    }

    #[test]
    fn only_a_current_open_unexpired_question_is_answerable() {
        let r = record();
        assert!(check_answer(&r, 2, 10).is_ok());
        assert!(matches!(
            check_answer(&r, 1, 10),
            Err(QuestionError::Stale { .. })
        ));
        assert!(matches!(
            check_answer(&r, 2, 2_000),
            Err(QuestionError::Expired(_))
        ));
    }

    #[test]
    fn invalidation_and_expiry_bump_the_version() {
        let mut qs = vec![record(), record()];
        qs[1].expires_at_ms = 5;
        let first = qs[0].id.clone();
        let ids = invalidate(&mut qs, |q| q.id == first);
        assert_eq!(ids.len(), 1);
        assert_eq!(qs[0].status, QuestionStatus::Invalidated);
        assert_eq!(qs[0].version, 3);
        // A late answer carrying the pre-invalidation version is refused.
        assert!(matches!(
            check_answer(&qs[0], 2, 10),
            Err(QuestionError::NotOpen(_))
        ));

        let expired = expire(&mut qs, 10);
        assert_eq!(expired, vec![qs[1].id.clone()]);
        assert_eq!(qs[1].status, QuestionStatus::Expired);
        assert_eq!(qs[1].version, 3);
    }
}
