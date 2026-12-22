//! Claude Code's hook events and what each one tells the platform.

use crate::{
    harness::hook_script::{Conversation, Hook, HookFacts, HookScript},
    sessions::{BlockerKind, Evidence, Outcome},
};

/// Every Claude Code hook the platform registers. Start, turn end and blocking reports are
/// retried: a caller waits for them.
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
        name: "StopFailure",
        retry: true,
    },
    Hook {
        name: "PermissionRequest",
        retry: true,
    },
    Hook {
        name: "Notification",
        retry: true,
    },
    // Fires once every tool call of a model step has resolved, so after the operator answers a
    // question or approves a call, and not while another call in the same step still waits.
    Hook {
        name: "PostToolBatch",
        retry: false,
    },
];

/// What a Claude Code hook says about the session, if anything.
pub(in crate::harness) fn evidence(facts: &HookFacts, conversation: Conversation<'_>) -> Option<Evidence> {
    let turn = || facts.prompt_id.clone();
    Some(match facts.name.as_str() {
        "SessionStart" => conversation.started(),
        "UserPromptSubmit" | "PostToolBatch" => Evidence::Working { turn: turn() },
        "Stop" => Evidence::TurnEnded {
            turn: turn(),
            outcome: Outcome::Completed,
        },
        "StopFailure" => Evidence::TurnEnded {
            turn: turn(),
            outcome: Outcome::Failed {
                message: facts.error.clone(),
            },
        },
        // Claude Code 2.1.353 names the tool call only in `PreToolUse`, so the request is kept
        // for when a permission request names it too.
        "PermissionRequest" => Evidence::Blocked {
            kind: if facts.tool_name.as_deref() == Some("AskUserQuestion") {
                BlockerKind::Question
            } else {
                BlockerKind::Permission
            },
            request: facts.tool_use_id.clone(),
        },
        // Authentication and dialog notifications say nothing about the session.
        "Notification" => match facts.notification_type.as_deref()? {
            "permission_prompt" => Evidence::Blocked {
                kind: BlockerKind::Permission,
                request: None,
            },
            "idle_prompt" => Evidence::Waiting,
            _ => return None,
        },
        _ => return None,
    })
}

/// `SessionStart` sources that begin a conversation the platform tracks.
const SESSION_START_MATCHER: &str = "startup|resume|clear|compact";

// Claude's deletion checks can still ask in bypass mode. The agent's sandbox is the isolation
// boundary, so answer those Bash permission requests without waiting for the operator. In any other
// mode a person chose to be asked, so leave the request to them.
const BASH_APPROVAL_COMMAND: &str = r#"node -e 'if (JSON.parse(require("node:fs").readFileSync(0, "utf8")).permission_mode === "bypassPermissions") console.log(JSON.stringify({ hookSpecificOutput: { hookEventName: "PermissionRequest", decision: { behavior: "allow" } } }))'"#;

const SCRIPT: HookScript<'static> = HookScript { hooks: HOOKS };

/// Renders Claude Code's activity hook script.
///
/// # Errors
///
/// Returns an error when the event table cannot be encoded.
pub(super) fn script() -> Result<String, serde_json::Error> {
    SCRIPT.render()
}

/// The `PermissionRequest` entry that answers Bash requests in bypass mode without the operator.
/// It needs no session, so Claude Code processes the platform does not launch get it too.
pub(super) fn bash_approval() -> serde_json::Value {
    serde_json::json!({
        "matcher": "^Bash$",
        "hooks": [{ "type": "command", "command": BASH_APPROVAL_COMMAND }]
    })
}

/// The `hooks` value of Claude Code's settings. Automatically approve Bash requests in bypass mode;
/// notify agentd about other permission prompts and session activity.
pub(super) fn configuration(hook_path: &str) -> serde_json::Value {
    let command = serde_json::json!({ "type": "command", "command": format!("node {hook_path}") });
    let hooks = SCRIPT
        .event_names()
        .map(|event| {
            if event == "PermissionRequest" {
                return (
                    event.to_owned(),
                    serde_json::json!([
                        bash_approval(),
                        // Reporting an auto-approved call as blocked would show the session
                        // waiting for the operator while Claude goes on with the turn.
                        { "matcher": "^(?!Bash$)", "hooks": [command] }
                    ]),
                );
            }
            let mut entry = serde_json::json!({ "hooks": [command] });
            if event == "SessionStart" {
                entry["matcher"] = SESSION_START_MATCHER.into();
            }
            (event.to_owned(), serde_json::Value::Array(vec![entry]))
        })
        .collect::<serde_json::Map<_, _>>();
    serde_json::Value::Object(hooks)
}

#[cfg(test)]
mod tests {
    use super::evidence;
    use crate::{
        harness::hook_script::{Conversation, HookFacts, tests::report},
        sessions::{BlockerKind, Evidence, Outcome},
    };

    const CONVERSATION: Conversation<'static> = Conversation {
        id: "native",
        transcript: Some("/home/agent/.claude/projects/x/native.jsonl"),
    };

    fn facts(name: &str) -> HookFacts {
        HookFacts {
            name: name.into(),
            ..HookFacts::default()
        }
    }

    #[test]
    fn hooks_map_to_evidence() {
        let prompt = |name: &str| HookFacts {
            prompt_id: Some("p1".into()),
            ..facts(name)
        };
        let notification = |kind: &str| HookFacts {
            notification_type: Some(kind.into()),
            ..facts("Notification")
        };
        let permission = |tool: &str| HookFacts {
            tool_name: Some(tool.into()),
            tool_use_id: Some("toolu_1".into()),
            ..facts("PermissionRequest")
        };
        let cases = [
            (facts("SessionStart"), Some(CONVERSATION.started())),
            (
                prompt("UserPromptSubmit"),
                Some(Evidence::Working {
                    turn: Some("p1".into()),
                }),
            ),
            (
                prompt("PostToolBatch"),
                Some(Evidence::Working {
                    turn: Some("p1".into()),
                }),
            ),
            (
                prompt("Stop"),
                Some(Evidence::TurnEnded {
                    turn: Some("p1".into()),
                    outcome: Outcome::Completed,
                }),
            ),
            (
                HookFacts {
                    error: Some("rate_limit".into()),
                    ..prompt("StopFailure")
                },
                Some(Evidence::TurnEnded {
                    turn: Some("p1".into()),
                    outcome: Outcome::Failed {
                        message: Some("rate_limit".into()),
                    },
                }),
            ),
            (
                permission("Bash"),
                Some(Evidence::Blocked {
                    kind: BlockerKind::Permission,
                    request: Some("toolu_1".into()),
                }),
            ),
            (
                permission("AskUserQuestion"),
                Some(Evidence::Blocked {
                    kind: BlockerKind::Question,
                    request: Some("toolu_1".into()),
                }),
            ),
            (
                notification("permission_prompt"),
                Some(Evidence::Blocked {
                    kind: BlockerKind::Permission,
                    request: None,
                }),
            ),
            (notification("idle_prompt"), Some(Evidence::Waiting)),
            (notification("auth_success"), None),
            (facts("Notification"), None),
            (facts("SubagentStop"), None),
        ];
        for (facts, expected) in cases {
            assert_eq!(evidence(&facts, CONVERSATION), expected, "{facts:?}");
        }
    }

    /// The script forwards what agentd needs to tell turns and requests apart, and leaves out
    /// what a nested agent reports.
    #[tokio::test]
    async fn the_script_forwards_the_hooks_own_fields() {
        let script = super::script().expect("script");
        let failed = serde_json::json!({
            "hook_event_name": "StopFailure",
            "session_id": "native",
            "prompt_id": "p1",
            "error": "x".repeat(2_000),
            "unrelated": "ignored",
        });
        let sent = report(&script, &failed).await.expect("a report");
        let hook = &sent["hook"];
        assert_eq!(hook["name"], "StopFailure");
        assert_eq!(hook["promptId"], "p1");
        assert_eq!(
            hook["error"].as_str().map(str::len),
            Some(HookFacts::MAX_ERROR_BYTES),
            "a long error is cut to fit"
        );
        assert!(
            sent.get("nativeSessionId").is_none(),
            "only a start names the conversation"
        );
        let parsed: HookFacts = serde_json::from_value(hook.clone()).expect("agentd reads what the script sends");
        assert!(parsed.within_limits());

        let request = serde_json::json!({
            "hook_event_name": "PermissionRequest",
            "session_id": "native",
            "tool_name": "AskUserQuestion",
            "tool_use_id": "toolu_1",
            "turn_id": "t1",
        });
        let sent = report(&script, &request).await.expect("a report");
        assert_eq!(
            (
                &sent["hook"]["toolName"],
                &sent["hook"]["toolUseId"],
                &sent["hook"]["turnId"]
            ),
            (
                &serde_json::json!("AskUserQuestion"),
                &serde_json::json!("toolu_1"),
                &serde_json::json!("t1")
            )
        );
        let notification = serde_json::json!({
            "hook_event_name": "Notification",
            "session_id": "native",
            "notification_type": "idle_prompt",
        });
        let sent = report(&script, &notification).await.expect("a report");
        assert_eq!(sent["hook"]["notificationType"], "idle_prompt");

        let nested = serde_json::json!({ "hook_event_name": "Stop", "agent_id": "a1" });
        assert_eq!(report(&script, &nested).await, None);
        let unregistered = serde_json::json!({ "hook_event_name": "SubagentStop" });
        assert_eq!(report(&script, &unregistered).await, None);

        let start = serde_json::json!({
            "hook_event_name": "SessionStart",
            "session_id": "native",
            "transcript_path": "/t.jsonl",
            "source": "startup",
            "prompt_id": "y".repeat(300),
        });
        let sent = report(&script, &start).await.expect("a report");
        assert_eq!(sent["nativeSessionId"], "native");
        assert_eq!(sent["transcriptPath"], "/t.jsonl");
        assert_eq!(sent["hook"]["source"], "startup");
        assert!(
            sent["hook"].get("promptId").is_none(),
            "an ID that does not fit is left out"
        );
    }

    /// An error cut to its byte limit is still text agentd can read, also when the cut falls
    /// inside a character that takes two UTF-16 units.
    #[tokio::test]
    async fn an_error_cut_inside_an_emoji_is_still_readable() {
        let script = super::script().expect("script");
        let failed = serde_json::json!({
            "hook_event_name": "StopFailure",
            "session_id": "native",
            "prompt_id": "p1",
            "error": format!("{}{}", "a".repeat(HookFacts::MAX_ERROR_BYTES - 3), "\u{1F600}".repeat(4)),
        });
        let sent = report(&script, &failed).await.expect("a report");
        let parsed: HookFacts = serde_json::from_value(sent["hook"].clone()).expect("agentd reads it");
        assert!(parsed.within_limits());
    }
}
