//! Parsing the Codex rollout JSONL into runtime-neutral turns.
//!
//! A rollout records `event_msg` lines that delimit turns (`task_started`,
//! `task_complete`, `turn_aborted`) and `response_item` lines with the model
//! conversation. Codex also writes text of its own as `user`-role messages, such
//! as AGENTS.md and environment context ahead of the prompt, or a note after an
//! interruption, so a user message is never a turn boundary here: the turn
//! markers are. See [`UserContent`] for how operator input is told apart.

use std::collections::HashMap;

use serde_json::Value;

use crate::{
    Error,
    sessions::{Message, Part, Role, Turn, TurnSignals},
};

/// Codex prefixes a bundled context-and-request user message with this marker.
const REQUEST_MARKER: &str = "## My request for Codex:";

/// A `user`-role message, by who wrote it.
///
/// Codex 0.162 and later label each content item with where it came from, in
/// `content_item_kinds`: a `user.` kind for what the operator sent,
/// `shell.user_command` for a shell command they ran with `!`, and kinds such
/// as `agents_md.instructions` or `generic.turn_aborted` for what Codex wrote.
/// What Codex writes without a kind of its own, such as the results of a
/// review, it labels `unknown`. Rollouts from older Codex have no labels, so
/// their operator input is told apart by position: within a turn, the last
/// user message before the model's first output is the prompt, and earlier ones
/// are context.
enum UserContent {
    /// Labelled operator input.
    Operator(String),
    /// Labelled text that Codex wrote itself.
    Inserted,
    /// A message without labels.
    Unlabelled(String),
}

impl UserContent {
    fn of(payload: &Value) -> Self {
        let parts = content(payload);
        let Some(kinds) = payload
            .pointer("/internal_chat_message_metadata_passthrough/content_item_kinds")
            .and_then(Value::as_array)
        else {
            return Self::Unlabelled(text(parts.iter()));
        };
        let operator = parts
            .iter()
            .zip(kinds)
            .filter(|(_, kind)| kind.as_str().is_some_and(is_operator_kind))
            .map(|(part, _)| part)
            .collect::<Vec<_>>();
        if operator.is_empty() {
            Self::Inserted
        } else {
            Self::Operator(text(operator.into_iter()))
        }
    }
}

/// Whether a content item kind marks what the operator sent or ran.
fn is_operator_kind(kind: &str) -> bool {
    kind.starts_with("user.") || kind == "shell.user_command"
}

fn content(message: &Value) -> &[Value] {
    message
        .get("content")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn text<'a>(parts: impl Iterator<Item = &'a Value>) -> String {
    parts
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect()
}

// Codex 0.153 keeps success as internal metadata. Command results persist their
// exit code in the tool's output header instead (core/src/tools/{mod,context}.rs).
// Inspect only recognized command headers, never arbitrary command stdout.
fn command_failed(name: &str, output: Option<&Value>) -> bool {
    let Some(output) = output.and_then(|output| {
        output
            .as_str()
            .or_else(|| output.as_array()?.first()?.get("text")?.as_str())
    }) else {
        return false;
    };
    let prefix = match name {
        "shell" | "shell_command" => "Exit code: ",
        "exec_command" | "write_stdin" => "Process exited with code ",
        _ => return false,
    };
    output
        .lines()
        .take_while(|line| *line != "Output:")
        .filter_map(|line| line.strip_prefix(prefix))
        .filter_map(|code| code.parse::<i32>().ok())
        .any(|code| code != 0)
}

fn is_command_tool(name: &str) -> bool {
    matches!(
        name,
        "exec" | "exec_command" | "shell" | "shell_command" | "write_stdin"
    )
}

/// Parses Codex rollout JSONL into ordered turns.
///
/// # Errors
///
/// Returns an error when the transcript is not UTF-8. Lines that are not JSON
/// objects are skipped, so a partially written trailing line never fails a read.
pub(crate) fn parse(bytes: &[u8]) -> Result<Vec<Turn>, Error> {
    let text =
        std::str::from_utf8(bytes).map_err(|error| Error::Session(format!("transcript is not UTF-8: {error}")))?;
    let mut builder = Builder::default();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Ok(entry) = serde_json::from_str::<Value>(line) {
            builder.push(&entry);
        }
    }
    Ok(builder.finish())
}

/// Follows a rollout as it grows, for the turn endings Codex fires no hook for.
///
/// Codex ends a turn that fails, such as on a model error, with the `task_complete` event that
/// ends any turn, carrying the error. It runs neither `Stop` nor `Interrupt` for it.
#[derive(Debug, Default)]
pub(crate) struct TurnTracker {
    failed: bool,
}

impl TurnTracker {
    /// Folds complete rollout lines. Lines that are not JSON objects are skipped.
    pub(crate) fn push(&mut self, lines: &[u8]) {
        for line in lines.split(|byte| *byte == b'\n') {
            if let Ok(entry) = serde_json::from_slice::<Value>(line)
                && ends_turn_on_error(&entry)
            {
                self.failed = true;
            }
        }
    }

    pub(crate) const fn signals(&self) -> TurnSignals {
        TurnSignals {
            interrupted: false,
            failed: self.failed,
            pending: false,
        }
    }
}

/// Whether `entry` is the event that ends a turn, carrying the error the turn ended on.
fn ends_turn_on_error(entry: &Value) -> bool {
    entry.get("type").and_then(Value::as_str) == Some("event_msg")
        && matches!(
            entry.pointer("/payload/type").and_then(Value::as_str),
            Some("task_complete" | "turn_complete")
        )
        && entry.pointer("/payload/error").is_some_and(|error| !error.is_null())
}

/// Drops records before the first turn boundary in a bounded rollout suffix.
pub(crate) fn trim_partial(bytes: &[u8]) -> &[u8] {
    let mut offset = 0;
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        if serde_json::from_slice::<Value>(line).is_ok_and(|entry| {
            entry.get("type").and_then(Value::as_str) == Some("event_msg")
                && matches!(
                    entry.pointer("/payload/type").and_then(Value::as_str),
                    Some("task_started" | "turn_started")
                )
        }) {
            return &bytes[offset..];
        }
        offset += line.len();
    }
    &bytes[bytes.len()..]
}

#[derive(Default)]
struct Builder {
    turns: Vec<Turn>,
    /// The operator's prompts in the current turn, until the model's first output.
    pending_prompts: Vec<String>,
    /// Whether the current turn has recorded model output yet.
    answered: bool,
    /// Location of each recorded tool call by `call_id`.
    tool_calls: HashMap<String, (usize, usize, usize)>,
    /// Failure observed in nested code-mode `CommandExecution` records since
    /// the last outer `exec` output. Codex assigns nested calls an `exec-*` ID,
    /// distinct from the outer custom tool call's `call_id`.
    pending_nested_command_failed: Option<bool>,
}

impl Builder {
    fn push(&mut self, entry: &Value) {
        let Some(payload) = entry.get("payload") else {
            return;
        };
        match entry.get("type").and_then(Value::as_str) {
            Some("event_msg") => match payload.get("type").and_then(Value::as_str) {
                Some("task_started" | "turn_started") => self.start_turn(),
                Some("task_complete" | "turn_complete" | "turn_aborted") => self.flush_prompt(),
                Some("patch_apply_end") => {
                    if payload.get("success").and_then(Value::as_bool) == Some(false) {
                        self.mark_tool_failed(payload);
                    }
                }
                Some("mcp_tool_call_end")
                    if payload.pointer("/result/Err").is_some()
                        || payload.pointer("/result/Ok/isError").and_then(Value::as_bool) == Some(true) =>
                {
                    self.mark_tool_failed(payload);
                }
                Some("item_completed")
                    if payload.pointer("/item/type").and_then(Value::as_str) == Some("CommandExecution") =>
                {
                    self.record_command_result(&payload["item"]);
                }
                _ => {}
            },
            Some("response_item") => self.push_item(payload),
            _ => {}
        }
    }

    fn start_turn(&mut self) {
        self.flush_prompt();
        if self.turns.last().is_none_or(|turn| !turn.messages.is_empty()) {
            self.turns.push(Turn::default());
        }
        self.answered = false;
        self.pending_nested_command_failed = None;
    }

    fn push_item(&mut self, payload: &Value) {
        match payload.get("type").and_then(Value::as_str) {
            Some("message") => match payload.get("role").and_then(Value::as_str) {
                Some("user") => self.push_user(UserContent::of(payload)),
                Some("assistant") => {
                    let text = text(content(payload).iter());
                    if !text.is_empty() {
                        self.push_output(Message {
                            role: Role::Assistant,
                            parts: vec![Part::Text { text }],
                        });
                    }
                }
                // Developer and system messages are harness context, not conversation.
                _ => {}
            },
            Some("function_call" | "custom_tool_call") => {
                let Some(name) = payload.get("name").and_then(Value::as_str) else {
                    return;
                };
                let location = self.push_output(Message {
                    role: Role::Assistant,
                    parts: vec![Part::ToolCall {
                        name: name.to_owned(),
                        failed: false,
                        questions: Vec::new(),
                    }],
                });
                if let Some(call_id) = payload.get("call_id").and_then(Value::as_str) {
                    self.tool_calls.insert(call_id.to_owned(), location);
                }
            }
            Some("function_call_output" | "custom_tool_call_output") => {
                let nested_failed = self.pending_nested_command_failed.unwrap_or(false);
                let mut consumed_nested_result = false;
                if let Some(Part::ToolCall { name, failed, .. }) = self.tool_part(payload) {
                    *failed |= command_failed(name, payload.get("output"));
                    if name == "exec" {
                        *failed |= nested_failed;
                        consumed_nested_result = true;
                    }
                }
                if consumed_nested_result {
                    self.pending_nested_command_failed = None;
                }
            }
            _ => {}
        }
    }

    fn tool_part(&mut self, payload: &Value) -> Option<&mut Part> {
        let call_id = payload.get("call_id")?.as_str()?;
        self.tool_part_by_call_id(call_id)
    }

    fn tool_part_by_call_id(&mut self, call_id: &str) -> Option<&mut Part> {
        let &(turn, message, part) = self.tool_calls.get(call_id)?;
        self.turns.get_mut(turn)?.messages.get_mut(message)?.parts.get_mut(part)
    }

    fn record_command_result(&mut self, item: &Value) {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            return;
        };
        let failed = matches!(item.get("status").and_then(Value::as_str), Some("failed" | "declined"));
        if let Some(Part::ToolCall {
            name,
            failed: tool_failed,
            ..
        }) = self.tool_part_by_call_id(id)
        {
            if is_command_tool(name) {
                *tool_failed |= failed;
            }
        } else if id.starts_with("exec-") {
            self.pending_nested_command_failed = Some(self.pending_nested_command_failed.unwrap_or(false) || failed);
        }
    }

    fn mark_tool_failed(&mut self, payload: &Value) {
        if let Some(Part::ToolCall { failed, .. }) = self.tool_part(payload) {
            *failed = true;
        }
    }

    fn push_user(&mut self, content: UserContent) {
        let text = match content {
            UserContent::Operator(text) => text,
            UserContent::Inserted => return,
            UserContent::Unlabelled(text) => {
                let request = text
                    .strip_prefix("<environment_context>")
                    .and_then(|context| context.split_once("</environment_context>"))
                    .and_then(|(_, suffix)| suffix.trim_start().strip_prefix(REQUEST_MARKER))
                    .map(|request| request.trim().to_owned());
                let text = request.unwrap_or(text);
                if !self.answered {
                    // Without labels, only the last message before output is the prompt.
                    self.pending_prompts.clear();
                }
                text
            }
        };
        if self.answered {
            // Operator input injected mid-turn (steering) is conversation.
            self.current_turn().messages.push(Message {
                role: Role::User,
                parts: vec![Part::Text { text }],
            });
        } else {
            self.pending_prompts.push(text);
        }
    }

    fn push_output(&mut self, message: Message) -> (usize, usize, usize) {
        self.flush_prompt();
        self.answered = true;
        let turn_index = self.turns.len().saturating_sub(1);
        let turn = self.current_turn();
        turn.messages.push(message);
        let message_index = turn.messages.len() - 1;
        (turn_index, message_index, turn.messages[message_index].parts.len() - 1)
    }

    /// Commits the pending prompts as the turn's operator messages.
    fn flush_prompt(&mut self) {
        if self.pending_prompts.is_empty() {
            return;
        }
        let prompts = std::mem::take(&mut self.pending_prompts);
        self.current_turn()
            .messages
            .extend(prompts.into_iter().map(|text| Message {
                role: Role::User,
                parts: vec![Part::Text { text }],
            }));
    }

    fn current_turn(&mut self) -> &mut Turn {
        if self.turns.is_empty() {
            self.turns.push(Turn::default());
        }
        let last = self.turns.len() - 1;
        &mut self.turns[last]
    }

    fn finish(mut self) -> Vec<Turn> {
        self.flush_prompt();
        self.turns.retain(|turn| !turn.messages.is_empty());
        self.turns
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../../tests/fixtures/codex-rollout.jsonl");
    /// Cut from rollouts that Codex 0.167.0 recorded, whose messages say where each
    /// content item came from. Its turns come from more than one rollout.
    const LABELLED_FIXTURE: &str = include_str!("../../../tests/fixtures/codex-0.167-rollout.jsonl");

    #[test]
    fn a_bounded_suffix_discards_a_partial_turn() {
        let suffix = concat!(
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"text":"partial"}]}}"#,
            "\n",
            r#"{"type":"event_msg","payload":{"type":"task_started"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"text":"complete"}]}}"#,
            "\n",
        );

        let turns = parse(trim_partial(suffix.as_bytes())).expect("suffix");

        assert!(matches!(turns[0].messages[0].parts[0], Part::Text { ref text } if text == "complete"));
    }

    fn prompts(turns: &[Turn]) -> Vec<&str> {
        turns
            .iter()
            .map(|turn| match &turn.messages[0].parts[0] {
                Part::Text { text } => text.as_str(),
                Part::ToolCall { .. } => panic!("a turn starts with the prompt"),
            })
            .collect()
    }

    #[test]
    fn recorded_rollout_yields_operator_turns_and_drops_injected_context() {
        let turns = parse(FIXTURE.as_bytes()).expect("parse");
        assert_eq!(
            prompts(&turns),
            ["Measure the desk and draw it.", "Make the top bar slimmer."]
        );
        assert!(
            turns
                .iter()
                .flat_map(|turn| &turn.messages)
                .flat_map(|message| &message.parts)
                .all(|part| !matches!(part, Part::Text { text } if text.contains("AGENTS.md"))),
            "AGENTS.md context is not conversation"
        );
    }

    fn user_messages(turn: &Turn) -> Vec<&str> {
        turn.messages
            .iter()
            .filter(|message| message.role == Role::User)
            .flat_map(|message| &message.parts)
            .map(|part| match part {
                Part::Text { text } => text.as_str(),
                Part::ToolCall { .. } => panic!("a user message holds text"),
            })
            .collect()
    }

    #[test]
    fn labelled_rollout_shows_every_operator_prompt_and_nothing_codex_inserts() {
        let turns = parse(LABELLED_FIXTURE.as_bytes()).expect("parse");
        assert_eq!(
            turns.iter().map(user_messages).collect::<Vec<_>>(),
            [
                // Both prompts were sent before the model's first output.
                vec![
                    "Write a story about a lighthouse keeper.",
                    "Then add one final line: THE-END"
                ],
                // Interrupted: Codex adds a `<turn_aborted>` note as a user message.
                vec!["Run the LONG job."],
                // The second prompt was steered in after the model's first output.
                vec!["Run the LONG job again.", "Also say bye."],
                // A shell command the operator ran with `!` is a turn of its own.
                vec![
                    "<user_shell_command>\n<command>\necho bee180-shell\n</command>\n<result>\nExit code: 0\nDuration: \
                     0.0880 seconds\nOutput:\nbee180-shell\n\n</result>\n</user_shell_command>"
                ],
            ]
        );
    }

    #[test]
    fn compaction_neither_adds_a_turn_nor_replays_the_retained_history() {
        // Abridged from the turns on either side of /compact, including the retained prompt.
        let rollout = include_bytes!("../../../tests/fixtures/codex-0.179-compaction.jsonl");
        let turns = parse(rollout).expect("parse");
        assert_eq!(
            turns.iter().map(user_messages).collect::<Vec<_>>(),
            [
                vec!["Reply only AGAIN without tools."],
                vec!["Without tools reply only COMPACTED."]
            ]
        );
        for (turn, answer) in turns.iter().zip(["AGAIN", "COMPACTED"]) {
            assert!(matches!(
                turn.messages.last().and_then(|message| message.parts.last()),
                Some(Part::Text { text }) if text == answer
            ));
        }
    }

    #[test]
    fn text_codex_puts_into_an_operator_message_is_dropped() {
        // Codex 0.167 puts this text in place of an image it can't process
        // (core/src/image_preparation.rs).
        let rollout = concat!(
            r#"{"type":"event_msg","payload":{"type":"task_started"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":["#,
            r#"{"type":"input_text","text":"What is in this picture?"},"#,
            r#"{"type":"input_text","text":"image content omitted because it could not be processed"}],"#,
            r#""internal_chat_message_metadata_passthrough":{"content_item_kinds":["user.text","images.preparation_error"]}}}"#,
            "\n",
        );
        let turns = parse(rollout.as_bytes()).expect("parse");
        assert_eq!(
            turns.iter().map(user_messages).collect::<Vec<_>>(),
            [vec!["What is in this picture?"]]
        );
    }

    #[test]
    fn review_results_codex_writes_are_dropped() {
        // As Codex 0.167 writes them after `/review`, abridged.
        let rollout = concat!(
            r#"{"type":"event_msg","payload":{"type":"task_started"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":["#,
            r#"{"type":"input_text","text":"<user_action>\n  <context>User initiated a review task.</context>\n  <action>review</action>\n</user_action>"}],"#,
            r#""internal_chat_message_metadata_passthrough":{"content_item_kinds":["unknown"]}}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"No findings."}]}}"#,
            "\n",
            r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#,
            "\n",
        );
        let turns = parse(rollout.as_bytes()).expect("parse");
        assert_eq!(
            turns.iter().map(user_messages).collect::<Vec<_>>(),
            [Vec::<&str>::new()]
        );
        assert_eq!(turns[0].messages.len(), 1, "the review's answer stays");
    }

    #[test]
    fn tool_calls_failures_and_final_message_are_recorded() {
        let turns = parse(FIXTURE.as_bytes()).expect("parse");
        let first = &turns[0];
        let tools = first
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                Part::ToolCall { name, failed, .. } => Some((name.as_str(), *failed)),
                Part::Text { .. } => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(tools, [("exec_command", false), ("shell", true)]);
        assert!(
            matches!(first.messages.last().and_then(|message| message.parts.last()), Some(Part::Text { text }) if text == "Drawn to scale.")
        );
    }

    #[test]
    fn failures_use_command_headers_and_native_patch_and_mcp_results() {
        for (name, output, event, expected) in [
            (
                "exec_command",
                "Chunk ID: abc\nWall time: 0.1 seconds\nProcess exited with code 2\nOutput:\nmissing file",
                serde_json::Value::Null,
                true,
            ),
            (
                "exec_command",
                "Chunk ID: abc\nWall time: 0.1 seconds\nProcess exited with code 0\nOutput:\nProcess exited with code 2",
                serde_json::Value::Null,
                false,
            ),
            (
                "exec_command",
                "Chunk ID: abc\nWall time: 0.1 seconds\nProcess running with session ID 123\nOutput:\n",
                serde_json::Value::Null,
                false,
            ),
            (
                "apply_patch",
                "",
                serde_json::json!({"type":"patch_apply_end", "call_id":"c", "success":false, "status":"failed"}),
                true,
            ),
            (
                "mcp__example__read",
                "",
                serde_json::json!({"type":"mcp_tool_call_end", "call_id":"c", "result":{"Err":"connection closed"}}),
                true,
            ),
            (
                "mcp__example__read",
                "",
                serde_json::json!({"type":"mcp_tool_call_end", "call_id":"c", "result":{"Ok":{"content":[], "isError":true}}}),
                true,
            ),
        ] {
            let lines = [
                serde_json::json!({"type":"response_item", "payload":{"type":"function_call", "call_id":"c", "name":name}}),
                serde_json::json!({"type":"response_item", "payload":{"type":"function_call_output", "call_id":"c", "output":output}}),
                serde_json::json!({"type":"event_msg", "payload":event}),
            ];
            let transcript = lines.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");
            let turns = parse(transcript.as_bytes()).expect("parse");
            assert!(
                matches!(&turns[0].messages[0].parts[0], Part::ToolCall { failed, .. } if *failed == expected),
                "{name}: {transcript}"
            );
        }
    }

    #[test]
    fn direct_command_results_match_call_ids_out_of_order() {
        let lines = [
            serde_json::json!({"type":"response_item", "payload":{"type":"function_call", "call_id":"a", "name":"exec_command"}}),
            serde_json::json!({"type":"response_item", "payload":{"type":"function_call", "call_id":"b", "name":"write_stdin"}}),
            serde_json::json!({"type":"event_msg", "payload":{"type":"item_completed", "item":{"type":"CommandExecution", "id":"b", "status":"failed", "exit_code":1}}}),
            serde_json::json!({"type":"event_msg", "payload":{"type":"item_completed", "item":{"type":"CommandExecution", "id":"a", "status":"completed", "exit_code":0}}}),
            serde_json::json!({"type":"response_item", "payload":{"type":"function_call_output", "call_id":"a", "output":[]}}),
            serde_json::json!({"type":"response_item", "payload":{"type":"function_call_output", "call_id":"b", "output":[]}}),
            serde_json::json!({"type":"response_item", "payload":{"type":"function_call", "call_id":"c", "name":"exec_command"}}),
            serde_json::json!({"type":"event_msg", "payload":{"type":"item_completed", "item":{"type":"CommandExecution", "id":"c", "status":"declined", "exit_code":-1}}}),
            serde_json::json!({"type":"response_item", "payload":{"type":"function_call_output", "call_id":"c", "output":[]}}),
            serde_json::json!({"type":"response_item", "payload":{"type":"function_call", "call_id":"d", "name":"exec_command"}}),
            serde_json::json!({"type":"event_msg", "payload":{"type":"item_completed", "item":{"type":"CommandExecution", "id":"missing", "status":"failed", "exit_code":1}}}),
            serde_json::json!({"type":"event_msg", "payload":{"type":"item_completed", "item":{"type":"CommandExecution", "id":"d", "status":"completed", "exit_code":0}}}),
            serde_json::json!({"type":"response_item", "payload":{"type":"function_call_output", "call_id":"d", "output":[]}}),
        ];
        let transcript = lines.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");

        let turns = parse(transcript.as_bytes()).expect("parse");
        let tools = turns[0]
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                Part::ToolCall { name, failed, .. } => Some((name.as_str(), *failed)),
                Part::Text { .. } => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(
            tools,
            [
                ("exec_command", false),
                ("write_stdin", true),
                ("exec_command", true),
                ("exec_command", false),
            ]
        );
    }

    #[test]
    fn nested_code_mode_results_are_aggregated_for_the_outer_exec() {
        let lines = [
            serde_json::json!({"type":"response_item", "payload":{"type":"custom_tool_call", "call_id":"outer-a", "name":"exec"}}),
            serde_json::json!({"type":"event_msg", "payload":{"type":"item_completed", "item":{"type":"CommandExecution", "id":"exec-child-a1", "status":"completed", "exit_code":0}}}),
            serde_json::json!({"type":"event_msg", "payload":{"type":"item_completed", "item":{"type":"CommandExecution", "id":"exec-child-a2", "status":"failed", "exit_code":7}}}),
            serde_json::json!({"type":"response_item", "payload":{"type":"function_call", "call_id":"direct", "name":"exec_command"}}),
            serde_json::json!({"type":"response_item", "payload":{"type":"function_call_output", "call_id":"direct", "output":[]}}),
            serde_json::json!({"type":"response_item", "payload":{"type":"custom_tool_call_output", "call_id":"outer-a", "output":[]}}),
            serde_json::json!({"type":"response_item", "payload":{"type":"custom_tool_call", "call_id":"outer-b", "name":"exec"}}),
            serde_json::json!({"type":"event_msg", "payload":{"type":"item_completed", "item":{"type":"CommandExecution", "id":"exec-child-b", "status":"completed", "exit_code":0}}}),
            serde_json::json!({"type":"response_item", "payload":{"type":"custom_tool_call_output", "call_id":"outer-b", "output":[]}}),
        ];
        let transcript = lines.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");

        let turns = parse(transcript.as_bytes()).expect("parse");
        let tools = turns[0]
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                Part::ToolCall { name, failed, .. } => Some((name.as_str(), *failed)),
                Part::Text { .. } => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(tools, [("exec", true), ("exec_command", false), ("exec", false)]);
    }

    #[test]
    fn a_bundled_request_keeps_only_the_operator_text() {
        let jsonl = concat!(
            r#"{"type":"event_msg","payload":{"type":"task_started"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>x</environment_context>\n\n## My request for Codex:\nhello"}]}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}}"#,
            "\n",
            r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#,
            "\n",
        );
        let turns = parse(jsonl.as_bytes()).expect("parse");
        assert_eq!(prompts(&turns), ["hello"]);
        assert!(
            matches!(turns[0].messages.last().and_then(|message| message.parts.last()), Some(Part::Text { text }) if text == "hi")
        );
    }

    #[test]
    fn an_aborted_turn_closes_and_the_next_prompt_starts_a_new_one() {
        let jsonl = concat!(
            r#"{"type":"event_msg","payload":{"type":"task_started"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"first"}]}}"#,
            "\n",
            r#"{"type":"event_msg","payload":{"type":"turn_aborted"}}"#,
            "\n",
            r#"{"type":"event_msg","payload":{"type":"task_started"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"second"}]}}"#,
            "\n",
        );
        let turns = parse(jsonl.as_bytes()).expect("parse");
        assert_eq!(prompts(&turns), ["first", "second"]);
    }

    /// A rollout Codex 0.167.0 recorded against a model server that answered its first prompt
    /// with `400`, the second with an answer and the fourth with `response.failed` part-way
    /// through the answer. The third was interrupted with Esc while the answer streamed. Its
    /// `session_meta` is cut to the fields that say where it came from.
    const FAILED_FIXTURE: &str = include_str!("../../../tests/fixtures/codex-0.167-failed-turns.jsonl");

    fn signals(lines: &str) -> TurnSignals {
        let mut tracker = TurnTracker::default();
        tracker.push(lines.as_bytes());
        tracker.signals()
    }

    #[test]
    fn a_turn_that_ended_on_an_error_has_failed() {
        // Each prompt's wait reads from its own mark, taken before the prompt's turn starts.
        let mut turns = Vec::<String>::new();
        for line in FAILED_FIXTURE.lines() {
            if line.contains(r#""type":"task_started""#) || turns.is_empty() {
                turns.push(String::new());
            }
            if let Some(turn) = turns.last_mut() {
                turn.push_str(line);
                turn.push('\n');
            }
        }
        let failed = turns.iter().map(|turn| signals(turn).failed).collect::<Vec<_>>();
        assert_eq!(
            failed,
            [false, true, false, false, true],
            "session start, the model's 400, an answer, an interruption, and a failure mid-answer"
        );
        assert_eq!(
            signals(FAILED_FIXTURE),
            TurnSignals {
                interrupted: false,
                failed: true,
                pending: false
            }
        );
    }

    #[test]
    fn only_codexs_own_turn_end_with_an_error_has_failed() {
        for entry in [
            serde_json::json!({"type": "event_msg", "payload": {"type": "task_complete", "last_agent_message": "pong"}}),
            serde_json::json!({"type": "event_msg", "payload": {"type": "task_complete", "error": null}}),
            serde_json::json!({"type": "event_msg", "payload": {"type": "turn_aborted", "reason": "interrupted"}}),
            serde_json::json!({"type": "response_item", "payload": {"type": "task_complete", "error": {"message": "quoted"}}}),
            serde_json::json!({"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": r#"{"type":"task_complete","error":{"message":"x"}}"#}]}}),
        ] {
            assert!(!signals(&entry.to_string()).failed, "{entry}");
        }
        for kind in ["task_complete", "turn_complete"] {
            let entry = serde_json::json!({"type": "event_msg", "payload": {"type": kind, "error": {"message": "The model is not supported.", "codex_error_info": "other"}}});
            assert!(signals(&entry.to_string()).failed, "{entry}");
        }
    }
}

#[cfg(test)]
mod input_preservation_tests {
    #[test]
    fn a_literal_request_heading_does_not_truncate_operator_input() {
        let prompt = "Explain this heading: ## My request for Codex: keep all of this";
        let record = serde_json::json!({"type":"response_item", "payload":{"type":"message", "role":"user", "content":[{"type":"input_text", "text":prompt}]}});
        let turns = super::parse(record.to_string().as_bytes()).expect("parse");
        assert_eq!(
            turns[0].messages[0].parts[0],
            crate::sessions::Part::Text { text: prompt.into() }
        );
    }
}
