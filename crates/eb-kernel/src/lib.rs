//! EvoBuddy's GTK-independent agent execution kernel (FEAT#55, phase 1).
//!
//! One [`Kernel`] owns a data directory: it is the single state owner
//! (`owner.lock`), persists dispatch intents before executing, keeps
//! approvals durable, and streams events from an append-only log. GTK, CLI
//! and MCP clients attach as [`SessionHandle`]s — control sessions own runs
//! and cancel them on exit; observer sessions never do.
//!
//! No GTK/glib/rutis dependencies; everything here runs headless.

pub mod acp;
pub mod agent;
pub mod approvals;
pub mod events;
pub mod id;
pub mod kernel;
pub mod mailbox;
pub mod owner;
pub mod queue;
pub mod questions;
pub mod sessions;
pub mod states;
pub mod store;
pub mod workdir;
pub mod worktree;

pub use acp::{AcpConfig, AcpFactory};
pub use agent::*;
pub use approvals::*;
pub use events::*;
pub use id::*;
pub use kernel::{Kernel, KernelConfig, KernelError, SessionHandle};
pub use mailbox::*;
pub use queue::*;
// `check_answer` exists in both `approvals` and `questions`; the approvals
// one stays the crate-root name (phase 1 API), the question variant is
// reached as `questions::check_answer`.
pub use questions::{
    cap_text as cap_question_text, expire as expire_questions,
    invalidate as invalidate_questions, QuestionError, QuestionRecord, QuestionStatus,
    QUESTION_TEXT_CAP,
};
pub use owner::{AcquireError, OwnerGuard, OwnerInfo};
pub use sessions::{SessionKind, SessionState};
pub use states::*;
pub use store::*;
pub use workdir::*;
pub use worktree::*;

/// On-disk/protocol schema version recorded in `owner.lock` and `state.json`.
pub const PROTOCOL_VERSION: u32 = 1;
