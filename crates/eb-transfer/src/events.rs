//! Real task transcript -> E1 `EventsSegment` derivation. Events are emitted
//! only for transcript content that actually exists; an empty transcript is a
//! hard error (the E2 Controller rejects explicit-empty segments, so the
//! bridge must never fabricate an interval).

use crate::{Result, TransferError};
use eb_handoff::{
    validate_events_segment, EventCoverage, EventRecord, EventsSegment, PACKAGE_SCHEMA_VERSION,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnRole {
    User,
    Agent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptTurn {
    pub role: TurnRole,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub blocks: Vec<BlockSnapshot>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BlockSnapshot {
    Text { text: String },
    Thought { text: String },
    Tool { status: String, primary: String, detail: String },
    Diff { path: String },
    Exec { command: String, output: String, exit_code: Option<i32> },
    Group { title: String, blocks: Vec<BlockSnapshot> },
    Plan { items: Vec<String> },
    Table { rows: usize },
    Other { label: String },
}

fn nonempty_clean(value: &str) -> bool {
    !value.trim().is_empty() && !value.chars().any(char::is_control)
}

fn sanitize_clean(value: &str, fallback: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn emit_block_events(block: &BlockSnapshot, events: &mut Vec<EventRecord>) -> Result<()> {
    match block {
        BlockSnapshot::Text { text } => {
            if !text.trim().is_empty() {
                events.push(plain_event(events.len(), "agent_message"));
            }
        }
        BlockSnapshot::Thought { text } => {
            if !text.trim().is_empty() {
                events.push(plain_event(events.len(), "agent_thought"));
            }
        }
        BlockSnapshot::Tool {
            status,
            primary,
            detail,
        } => {
            if nonempty_clean(status) || !primary.trim().is_empty() || !detail.trim().is_empty() {
                events.push(plain_event(events.len(), "tool_status"));
            }
        }
        BlockSnapshot::Diff { path } => {
            if nonempty_clean(path) || !path.trim().is_empty() {
                events.push(plain_event(events.len(), "file_diff"));
            }
        }
        BlockSnapshot::Exec {
            command,
            output,
            exit_code,
        } => {
            if command.trim().is_empty() && output.trim().is_empty() && exit_code.is_none() {
                return Err(TransferError::Events(
                    "exec block has no command, output or exit status; refusing to fabricate a tool_call"
                        .into(),
                ));
            }
            let seq = events.len() as u64;
            let id = format!("exec-{seq}");
            if !crate::is_valid_wire_id(&id) {
                return Err(TransferError::Events(
                    "derived tool_call_id is not a valid wire id".into(),
                ));
            }
            let exit_status = match exit_code {
                Some(code) => code.to_string(),
                None => "unknown".to_string(),
            };
            events.push(EventRecord {
                seq,
                kind: "tool_call".into(),
                tool_call_id: Some(id),
                tool_class: Some("terminal".into()),
                exit_status: Some(exit_status),
                effect_confirmed: Some(exit_code.is_some()),
                retry_allowed: Some(false),
            });
        }
        BlockSnapshot::Group { title, blocks } => {
            let _ = title;
            for child in blocks {
                emit_block_events(child, events)?;
            }
        }
        BlockSnapshot::Plan { items } => {
            if !items.is_empty() {
                events.push(plain_event(events.len(), "agent_plan"));
            }
        }
        BlockSnapshot::Table { rows } => {
            if *rows > 0 {
                events.push(plain_event(events.len(), "agent_table"));
            }
        }
        BlockSnapshot::Other { label } => {
            if !label.trim().is_empty() || !label.is_empty() {
                events.push(plain_event(events.len(), "agent_block"));
            }
        }
    }
    Ok(())
}

fn plain_event(seq: usize, kind: &str) -> EventRecord {
    EventRecord {
        seq: seq as u64,
        kind: kind.to_string(),
        tool_call_id: None,
        tool_class: None,
        exit_status: None,
        effect_confirmed: None,
        retry_allowed: None,
    }
}

/// Derive an E1 event segment from visible transcript turns. Empty transcripts
/// return `TransferError::Events` rather than an invalid placeholder.
pub fn task_events_segment(turns: &[TranscriptTurn]) -> Result<EventsSegment> {
    let mut events: Vec<EventRecord> = Vec::new();
    for turn in turns {
        match turn.role {
            TurnRole::User => {
                if !turn.text.trim().is_empty() || !turn.blocks.is_empty() {
                    events.push(plain_event(events.len(), "user_message"));
                }
            }
            TurnRole::Agent => {
                let before = events.len();
                for block in &turn.blocks {
                    emit_block_events(block, &mut events)?;
                }
                let had_block_event = events.len() > before;
                if !had_block_event && !turn.text.trim().is_empty() {
                    events.push(plain_event(events.len(), "agent_message"));
                }
            }
        }
    }
    if events.is_empty() {
        return Err(TransferError::Events(
            "task transcript produced no events; refusing to fabricate an explicit-empty segment"
                .into(),
        ));
    }
    let to = events.len() as u64;
    let segment = EventsSegment {
        schema_version: PACKAGE_SCHEMA_VERSION,
        coverage: EventCoverage { from: 0, to },
        explicit_empty: false,
        events,
    };
    validate_events_segment(&segment, None)
        .map_err(|error| TransferError::Events(error.to_string()))?;
    Ok(segment)
}

/// Convert an E1 tool_call exit status to E2's optional integer wire form.
pub(crate) fn exit_status_to_wire(value: &str) -> Result<Option<i32>> {
    if value == "unknown" {
        return Ok(None);
    }
    value.parse::<i32>().map(Some).map_err(|_| {
        TransferError::Events(format!(
            "tool_call exit_status {value:?} is not an integer or \"unknown\""
        ))
    })
}

#[allow(dead_code)]
fn _sanitize_reference(value: &str) -> String {
    sanitize_clean(value, "unknown")
}
