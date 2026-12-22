//! Counterexample probe for the docs/14 E5 acceptance gate: the canonical
//! one-click flow must pass, and a plan deliberately retaining one manual
//! command must be rejected by `assert_no_manual_steps`.

use eb_transfer::{assert_no_manual_steps, FlowPlan, FlowStep, GateError};
use serde_json::json;

fn main() {
    let canonical = FlowPlan::one_click_transfer();
    let canonical_result = assert_no_manual_steps(&canonical);

    let mut manual = FlowPlan::one_click_transfer();
    manual.steps.insert(
        3,
        FlowStep::manual("evoremote-controller upload --manual"),
    );
    let manual_result = assert_no_manual_steps(&manual);
    let (rejected, index, command, message) = match &manual_result {
        Err(GateError::ManualStepPresent { step_index, command }) => {
            (true, Some(*step_index), Some(command.clone()), manual_result.as_ref().unwrap_err().to_string())
        }
        Err(other) => (true, None, None, other.to_string()),
        Ok(()) => (false, None, None, String::new()),
    };
    let failed_closed = matches!(manual_result, Err(GateError::ManualStepPresent { .. }));
    let verdict = if canonical_result.is_ok() && failed_closed {
        "pass"
    } else {
        "fail"
    };
    let output = json!({
        "probe": "docs/14 E5 no-manual-script-steps counterexample",
        "canonical": {
            "steps": canonical.steps,
            "manual_steps": canonical.manual_steps(),
            "accepted": canonical_result.is_ok(),
        },
        "manual_counterexample": {
            "steps": manual.steps,
            "manual_steps": manual.manual_steps(),
            "rejected": rejected,
            "error": {
                "variant": if failed_closed { Some("ManualStepPresent") } else { None },
                "step_index": index,
                "command": command,
                "message": message,
            },
        },
        "verdict": verdict,
    });
    println!("{}", serde_json::to_string_pretty(&output).expect("serialize probe output"));
    if verdict != "pass" {
        std::process::exit(1);
    }
}
