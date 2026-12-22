//! The docs/14 E5 acceptance gate: after the single one-click trigger, every
//! remaining step must be automatic. Any manual step in the plan fails the
//! gate; this is the counterexample probe the deliverable requires.

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStage {
    Quiesce,
    Pack,
    Fence,
    Transfer,
    ControllerConfirm,
}

impl TransferStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quiesce => "quiesce",
            Self::Pack => "pack",
            Self::Fence => "fence",
            Self::Transfer => "transfer",
            Self::ControllerConfirm => "controller_confirm",
        }
    }
}

impl fmt::Display for TransferStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub const AUTO_STAGES: [TransferStage; 5] = [
    TransferStage::Quiesce,
    TransferStage::Pack,
    TransferStage::Fence,
    TransferStage::Transfer,
    TransferStage::ControllerConfirm,
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FlowStep {
    Trigger,
    Automatic { stage: TransferStage },
    Manual { command: String },
}

impl FlowStep {
    pub fn trigger() -> Self {
        Self::Trigger
    }

    pub fn automatic(stage: TransferStage) -> Self {
        Self::Automatic { stage }
    }

    pub fn manual(command: impl Into<String>) -> Self {
        Self::Manual {
            command: command.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlowPlan {
    pub steps: Vec<FlowStep>,
}

impl FlowPlan {
    pub fn one_click_transfer() -> Self {
        let mut steps = Vec::with_capacity(AUTO_STAGES.len() + 1);
        steps.push(FlowStep::Trigger);
        for stage in AUTO_STAGES {
            steps.push(FlowStep::Automatic { stage });
        }
        Self { steps }
    }

    pub fn manual_steps(&self) -> Vec<&str> {
        self.steps
            .iter()
            .filter_map(|step| match step {
                FlowStep::Manual { command } => Some(command.as_str()),
                _ => None,
            })
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateError {
    EmptyPlan,
    MissingTrigger,
    DuplicateTrigger,
    TriggerNotFirst { index: usize },
    ManualStepPresent { step_index: usize, command: String },
    DuplicateStage { stage: TransferStage },
    StageOutOfOrder { expected: TransferStage, actual: TransferStage },
    StageMissing { stage: TransferStage },
    UnexpectedAfterStages,
}

impl fmt::Display for GateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPlan => f.write_str("transfer flow plan is empty"),
            Self::MissingTrigger => f.write_str("transfer flow plan has no one-click trigger"),
            Self::DuplicateTrigger => f.write_str("transfer flow plan has more than one trigger"),
            Self::TriggerNotFirst { index } => {
                write!(f, "trigger must be step 0, found at step {index}")
            }
            Self::ManualStepPresent { step_index, command } => write!(
                f,
                "manual step at flow index {step_index} violates the no-manual-script-steps gate: {command}"
            ),
            Self::DuplicateStage { stage } => {
                write!(f, "stage {stage} appears more than once in the flow plan")
            }
            Self::StageOutOfOrder { expected, actual } => write!(
                f,
                "stage order violation: expected {expected}, got {actual}"
            ),
            Self::StageMissing { stage } => write!(f, "flow plan is missing stage {stage}"),
            Self::UnexpectedAfterStages => {
                f.write_str("flow plan has steps after the automatic stages")
            }
        }
    }
}

impl std::error::Error for GateError {}

/// Enforce the docs/14 gate: exactly one trigger first, then each automatic
/// stage once in canonical order, and zero manual steps/commands.
pub fn assert_no_manual_steps(plan: &FlowPlan) -> std::result::Result<(), GateError> {
    if plan.steps.is_empty() {
        return Err(GateError::EmptyPlan);
    }
    let trigger_count = plan
        .steps
        .iter()
        .filter(|step| matches!(step, FlowStep::Trigger))
        .count();
    if trigger_count == 0 {
        return Err(GateError::MissingTrigger);
    }
    if trigger_count > 1 {
        return Err(GateError::DuplicateTrigger);
    }
    if !matches!(plan.steps.first(), Some(FlowStep::Trigger)) {
        let index = plan
            .steps
            .iter()
            .position(|step| matches!(step, FlowStep::Trigger))
            .unwrap_or(0);
        return Err(GateError::TriggerNotFirst { index });
    }
    if let Some((step_index, command)) = plan.steps.iter().enumerate().find_map(|(index, step)| {
        if let FlowStep::Manual { command } = step {
            Some((index, command.clone()))
        } else {
            None
        }
    }) {
        return Err(GateError::ManualStepPresent {
            step_index,
            command,
        });
    }
    let mut next_stage = 0usize;
    let mut seen: Vec<TransferStage> = Vec::new();
    for step in plan.steps.iter().skip(1) {
        let FlowStep::Automatic { stage } = step else {
            return Err(GateError::UnexpectedAfterStages);
        };
        if seen.contains(stage) {
            return Err(GateError::DuplicateStage { stage: *stage });
        }
        let Some(expected) = AUTO_STAGES.get(next_stage) else {
            return Err(GateError::UnexpectedAfterStages);
        };
        if stage != expected {
            // Report a missing earlier stage if the step jumps ahead.
            if AUTO_STAGES[next_stage..].contains(stage) {
                return Err(GateError::StageMissing {
                    stage: *expected,
                });
            }
            return Err(GateError::StageOutOfOrder {
                expected: *expected,
                actual: *stage,
            });
        }
        seen.push(*stage);
        next_stage += 1;
    }
    if next_stage < AUTO_STAGES.len() {
        return Err(GateError::StageMissing {
            stage: AUTO_STAGES[next_stage],
        });
    }
    Ok(())
}
