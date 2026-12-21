//! The Pi extension that reports activity to the platform, and what its reports mean.
//!
//! Pi has no hook commands; it loads TypeScript extensions in process. The extension subscribes
//! to the lifecycle events that carry the same signals the other harnesses' hooks do, and reports
//! them, by the Pi event's name, with the code shared with the hook scripts.

use crate::{
    harness::hook_script::{self, Conversation, HookFacts},
    sessions::{BlockerKind, Evidence, Outcome},
};

const TEMPLATE: &str = include_str!("activity_extension.ts");

/// Renders the activity extension, which the launch loads with `pi -e`.
///
/// # Errors
///
/// Returns an error when the endpoint locations cannot be encoded.
pub(super) fn script() -> Result<String, serde_json::Error> {
    Ok(TEMPLATE.replace("__REPORTER__", &hook_script::reporter()?))
}

/// What a report of the extension says about the session, if anything.
pub(in crate::harness) fn evidence(facts: &HookFacts, conversation: Conversation<'_>) -> Option<Evidence> {
    Some(match facts.name.as_str() {
        "session_start" => conversation.started(),
        // Sent after the start when no prompt started a run.
        "input_ready" => Evidence::InputReady,
        // Sent only for an operator's message.
        "before_agent_start" => Evidence::Working { turn: None },
        // Sent only when an operator's run settles.
        "agent_settled" => Evidence::TurnEnded {
            turn: None,
            outcome: if facts.aborted == Some(true) {
                Outcome::Interrupted
            } else {
                Outcome::Completed
            },
        },
        "ui_prompt_start" => Evidence::Blocked {
            kind: BlockerKind::Question,
            request: None,
        },
        "ui_prompt_end" => Evidence::Unblocked,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read as _, Write as _},
        net::TcpListener,
        process::Command,
    };

    use serde_json::{Value, json};

    use crate::{
        harness::hook_script::{Conversation, HookFacts},
        sessions::{BlockerKind, Evidence, Outcome},
    };

    #[test]
    fn the_rendered_extension_has_no_placeholders_left() {
        let script = super::script().expect("script");
        assert!(!script.contains("__"), "{script}");
        assert!(script.contains("/etc/agent-platform-api-url"));
        assert!(script.contains("/v1/session/hooks"));
    }

    /// Reads one request and answers it with `status`, returning its body.
    fn serve_one(stream: &mut std::net::TcpStream, status: &str) -> Option<String> {
        let mut received = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let read = stream.read(&mut buffer).ok()?;
            if read == 0 {
                return None;
            }
            received.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&received).into_owned();
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                continue;
            };
            let length = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse::<usize>())
                })
                .and_then(Result::ok)
                .unwrap_or(0);
            if body.len() < length {
                continue;
            }
            stream
                .write_all(format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").as_bytes())
                .ok()?;
            return Some(body.to_owned());
        }
    }

    /// Drives the rendered extension under Node with a fake `pi` and returns the reports that
    /// reached a stand-in Platform API, in order.
    fn run(driver: &str) -> Vec<Value> {
        run_rejecting(driver, None)
    }

    /// As [`run`]; the stand-in rejects the report at index `rejected`, if any, which is then not
    /// counted as reached.
    fn run_rejecting(driver: &str, rejected: Option<usize>) -> Vec<Value> {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("listener");
        let port = listener.local_addr().expect("address").port();
        let url_file = directory.path().join("platform-api-url");
        std::fs::write(&url_file, format!("http://127.0.0.1:{port}\n")).expect("URL file");
        // The guest path is not readable here; point the script at a file the test owns.
        let script = super::script().expect("script").replacen(
            &serde_json::to_string(crate::sandbox::platform::PLATFORM_API_URL_FILE).expect("path"),
            &serde_json::to_string(&url_file).expect("path"),
            1,
        );
        std::fs::write(directory.path().join("activity.ts"), script).expect("extension");
        let driver_path = directory.path().join("driver.mjs");
        std::fs::write(
            &driver_path,
            format!(
                r#"import extension from "./activity.ts";
const handlers = {{}};
extension({{ on: (name, handler) => {{ handlers[name] = handler; }} }});
const ctx = {{ sessionManager: {{ getSessionId: () => "native-1", getSessionFile: () => "/sessions/native-1.jsonl" }} }};
{driver}
"#
            ),
        )
        .expect("driver");
        #[allow(
            clippy::disallowed_methods,
            reason = "serves the reports while the test runs the extension"
        )]
        let reports = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            // The driver exits after its last report; the listener then sees no more connections.
            listener.set_nonblocking(false).expect("blocking");
            let mut index = 0;
            while let Ok((mut stream, _)) = listener.accept() {
                let reject = rejected == Some(index);
                index += 1;
                let status = if reject { "503 Service Unavailable" } else { "200 OK" };
                let Some(body) = serve_one(&mut stream, status) else {
                    break;
                };
                if body == "stop" {
                    break;
                }
                if reject {
                    continue;
                }
                bodies.push(serde_json::from_str::<Value>(&body).expect("JSON report"));
            }
            bodies
        });
        let status = Command::new("node")
            .arg("--experimental-strip-types")
            .arg(&driver_path)
            .env("AGENT_SESSION_TOKEN", "token")
            .env("AGENT_SESSION_ID", "session-1")
            .output()
            .expect("Node.js runs the extension, as it does in every sandbox and CI host");
        assert!(status.status.success(), "{}", String::from_utf8_lossy(&status.stderr));
        // Unblock the accept loop.
        let mut stop = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stop.write_all(b"POST / HTTP/1.1\r\ncontent-length: 4\r\n\r\nstop")
            .expect("stop");
        reports.join().expect("reports")
    }

    /// The reports as the Pi event each names, with what it adds.
    fn summary(reports: &[Value]) -> Vec<String> {
        reports
            .iter()
            .map(|report| {
                let hook = &report["hook"];
                let name = hook["name"].as_str().expect("event name");
                match (hook.get("source"), hook.get("aborted")) {
                    (Some(source), _) => format!("{name} {}", source.as_str().expect("source")),
                    (_, Some(aborted)) => format!("{name} aborted={aborted}"),
                    _ => name.to_owned(),
                }
            })
            .collect()
    }

    /// The evidence agentd reads from the reports.
    fn evidence(reports: &[Value]) -> Vec<Option<Evidence>> {
        let conversation = Conversation {
            id: "native-1",
            transcript: None,
        };
        reports
            .iter()
            .map(|report| {
                let facts: HookFacts = serde_json::from_value(report["hook"].clone()).expect("agentd reads the report");
                super::evidence(&facts, conversation)
            })
            .collect()
    }

    #[test]
    fn session_start_reports_the_native_conversation_and_its_transcript() {
        let reports = run(r#"await handlers.session_start({ reason: "resume" }, ctx);"#);

        assert_eq!(summary(&reports), ["session_start resume", "input_ready"]);
        assert_eq!(reports[0]["nativeSessionId"], "native-1");
        assert_eq!(reports[0]["transcriptPath"], "/sessions/native-1.jsonl");
        assert_eq!(reports[0]["sessionId"], "session-1");
        // Pi waits for input until a prompt starts a run, so a session nobody prompts is ready.
        assert_eq!(
            evidence(&reports),
            [
                Some(Evidence::Started {
                    conversation: "native-1".into(),
                    transcript: None,
                }),
                Some(Evidence::InputReady),
            ]
        );
    }

    #[test]
    fn a_first_prompt_runs_after_the_session_reads_as_ready() {
        let reports = run(r#"
await handlers.session_start({ reason: "startup" }, ctx);
await handlers.before_agent_start({ messageType: "user" });
"#);

        assert_eq!(
            summary(&reports),
            ["session_start startup", "input_ready", "before_agent_start"]
        );
    }

    #[test]
    fn reports_reach_the_platform_in_order_even_when_one_is_retried() {
        // Pi does not wait for dialog handlers; the dialog's report is rejected once and retried.
        let reports = run_rejecting(
            r#"
await handlers.before_agent_start({ messageType: "user" });
const blocked = handlers.ui_prompt_start({});
const answered = handlers.ui_prompt_end({});
await Promise.all([blocked, answered]);
"#,
            Some(1),
        );

        assert_eq!(
            summary(&reports),
            ["before_agent_start", "ui_prompt_start", "ui_prompt_end"]
        );
    }

    #[test]
    fn only_operator_runs_report_turns_and_an_extension_run_does_not_advance_them() {
        let reports = run(r#"
await handlers.before_agent_start({ messageType: "custom" });
await handlers.agent_settled({ aborted: false });
await handlers.before_agent_start({ messageType: "user" });
await handlers.agent_settled({ aborted: false });
await handlers.agent_settled({ aborted: false });
"#);

        assert_eq!(summary(&reports), ["before_agent_start", "agent_settled aborted=false"]);
        assert_eq!(
            evidence(&reports)[1],
            Some(Evidence::TurnEnded {
                turn: None,
                outcome: Outcome::Completed,
            })
        );
    }

    #[test]
    fn escape_reports_an_interrupted_turn() {
        let reports = run(r#"
await handlers.before_agent_start({ messageType: "user" });
await handlers.agent_settled({ aborted: true });
"#);

        assert_eq!(
            evidence(&reports)[1],
            Some(Evidence::TurnEnded {
                turn: None,
                outcome: Outcome::Interrupted,
            })
        );
    }

    #[test]
    fn a_dialog_blocks_the_session_until_it_is_answered_in_or_out_of_a_run() {
        let reports = run(r#"
await handlers.ui_prompt_start({});
await handlers.ui_prompt_end({});
await handlers.before_agent_start({ messageType: "user" });
await handlers.ui_prompt_start({});
await handlers.ui_prompt_end({});
"#);

        let blocked = Some(Evidence::Blocked {
            kind: BlockerKind::Question,
            request: None,
        });
        assert_eq!(
            evidence(&reports),
            [
                blocked.clone(),
                Some(Evidence::Unblocked),
                Some(Evidence::Working { turn: None }),
                blocked,
                Some(Evidence::Unblocked),
            ]
        );
        assert!(
            reports
                .iter()
                .all(|report| report["eventId"].is_string() && report["sessionId"] == json!("session-1"))
        );
    }
}
