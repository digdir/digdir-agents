//! Codex's hook events and what each one tells the platform.

use crate::{
    harness::hook_script::{Conversation, Hook, HookFacts, HookScript},
    sessions::{BlockerKind, Evidence, Outcome},
};

/// Every Codex hook the platform registers. Codex 0.153 has no `Notification`, and no hook says
/// that a blocked turn went on, so a block lasts until the turn ends.
const HOOKS: &[Hook<'static>] = &[
    Hook {
        name: "SessionStart",
        retry: true,
    },
    Hook {
        name: "UserPromptSubmit",
        retry: false,
    },
    Hook {
        name: "Stop",
        retry: true,
    },
    Hook {
        name: "Interrupt",
        retry: true,
    },
    Hook {
        name: "PermissionRequest",
        retry: true,
    },
];

/// What a Codex hook says about the session, if anything. Stop and Interrupt report a turn
/// ending, not whether the task succeeded.
pub(in crate::harness) fn evidence(facts: &HookFacts, conversation: Conversation<'_>) -> Option<Evidence> {
    let turn = || facts.turn_id.clone();
    Some(match facts.name.as_str() {
        "SessionStart" => conversation.started(),
        "UserPromptSubmit" => Evidence::Working { turn: turn() },
        "Stop" => Evidence::TurnEnded {
            turn: turn(),
            outcome: Outcome::Completed,
        },
        "Interrupt" => Evidence::TurnEnded {
            turn: turn(),
            outcome: Outcome::Interrupted,
        },
        "PermissionRequest" => Evidence::Blocked {
            kind: BlockerKind::Permission,
            request: facts.tool_use_id.clone(),
        },
        _ => return None,
    })
}

/// Seconds Codex waits for the hook before continuing; a slow report must not
/// stall a turn.
const HOOK_TIMEOUT_SECONDS: u32 = 3;

const SCRIPT: HookScript<'static> = HookScript { hooks: HOOKS };

/// Renders Codex's activity hook script.
///
/// # Errors
///
/// Returns an error when the event table cannot be encoded.
pub(super) fn script() -> Result<String, serde_json::Error> {
    SCRIPT.render()
}

/// The contents of Codex's `hooks.json`, registering the script for exactly
/// the events in the table.
pub(super) fn configuration(hook_path: &str) -> serde_json::Value {
    let command = serde_json::json!({
        "type": "command",
        "command": format!("node {hook_path}"),
        "timeout": HOOK_TIMEOUT_SECONDS,
    });
    let hooks = SCRIPT
        .event_names()
        .map(|event| {
            let entry = serde_json::json!({ "hooks": [command] });
            (event.to_owned(), serde_json::Value::Array(vec![entry]))
        })
        .collect::<serde_json::Map<_, _>>();
    serde_json::json!({ "hooks": hooks })
}

#[cfg(test)]
mod tests {
    use super::evidence;
    use crate::{
        harness::hook_script::{Conversation, HookFacts},
        sessions::{BlockerKind, Evidence, Outcome},
    };

    #[test]
    fn hooks_map_to_evidence() {
        let conversation = Conversation {
            id: "native",
            transcript: None,
        };
        let facts = |name: &str| HookFacts {
            name: name.into(),
            turn_id: Some("t1".into()),
            ..HookFacts::default()
        };
        let ended = |outcome| {
            Some(Evidence::TurnEnded {
                turn: Some("t1".into()),
                outcome,
            })
        };
        let cases = [
            (facts("SessionStart"), Some(conversation.started())),
            (
                facts("UserPromptSubmit"),
                Some(Evidence::Working {
                    turn: Some("t1".into()),
                }),
            ),
            (facts("Stop"), ended(Outcome::Completed)),
            (facts("Interrupt"), ended(Outcome::Interrupted)),
            (
                facts("PermissionRequest"),
                Some(Evidence::Blocked {
                    kind: BlockerKind::Permission,
                    request: None,
                }),
            ),
            (facts("PreToolUse"), None),
        ];
        for (facts, expected) in cases {
            assert_eq!(evidence(&facts, conversation), expected, "{facts:?}");
        }
    }
}
