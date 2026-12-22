//! Renderer for the harness activity report hook, and the facts it forwards.
//!
//! Both supported harnesses run hook commands with a JSON description of the
//! event on stdin, so one script shape serves both. The script forwards the
//! hook's own fields as [`HookFacts`]. What they mean is decided in agentd, by
//! the adapter's mapping to [`Evidence`]. The adapter also owns which hooks to
//! register and which reports are worth retrying. This module knows only the
//! wire contract with the Platform API.

use serde::Deserialize;

use crate::sessions::Evidence;

/// What a harness hook, or the platform's extension in a harness, said about one event: its own
/// fields, forwarded as they are.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct HookFacts {
    /// The hook or extension event, such as `Stop`.
    pub name: String,
    /// Why the harness started, for a start event.
    #[serde(default)]
    pub source: Option<String>,
    /// The kind of a notification.
    #[serde(default)]
    pub notification_type: Option<String>,
    /// Claude Code's ID of the prompt whose turn the event belongs to.
    #[serde(default)]
    pub prompt_id: Option<String>,
    /// Codex's ID of the turn the event belongs to.
    #[serde(default)]
    pub turn_id: Option<String>,
    /// The tool a permission request is for.
    #[serde(default)]
    pub tool_name: Option<String>,
    /// The harness's ID of the tool call a permission request is for.
    #[serde(default)]
    pub tool_use_id: Option<String>,
    /// The error a turn failed on.
    #[serde(default)]
    pub error: Option<String>,
    /// Whether the operator interrupted the run that settled.
    #[serde(default)]
    pub aborted: Option<bool>,
}

impl HookFacts {
    /// Bytes allowed in `name`.
    pub const MAX_NAME_BYTES: usize = 64;
    /// Bytes allowed in an ID, a source, a notification type or a tool name.
    pub const MAX_FIELD_BYTES: usize = 256;
    /// Bytes allowed in an error. The script cuts a longer one to this.
    pub const MAX_ERROR_BYTES: usize = 512;

    /// Whether every field fits its limit.
    #[must_use]
    pub fn within_limits(&self) -> bool {
        let fields = [
            &self.source,
            &self.notification_type,
            &self.prompt_id,
            &self.turn_id,
            &self.tool_name,
            &self.tool_use_id,
        ];
        !self.name.is_empty()
            && self.name.len() <= Self::MAX_NAME_BYTES
            && fields
                .iter()
                .all(|field| field.as_ref().is_none_or(|value| value.len() <= Self::MAX_FIELD_BYTES))
            && self
                .error
                .as_ref()
                .is_none_or(|error| error.len() <= Self::MAX_ERROR_BYTES)
    }
}

/// The conversation a start event names, which only the start of a harness carries.
#[derive(Clone, Copy, Debug)]
pub struct Conversation<'a> {
    /// The harness's own ID of the conversation.
    pub id: &'a str,
    /// Where the harness writes it, when it says.
    pub transcript: Option<&'a str>,
}

impl Conversation<'_> {
    /// The start of a harness that named this conversation.
    pub(super) fn started(self) -> Evidence {
        Evidence::Started {
            conversation: self.id.to_owned(),
            transcript: self.transcript.map(str::to_owned),
        }
    }
}

/// One harness hook the adapter registers.
pub(super) struct Hook<'a> {
    /// The harness's name of the hook event.
    pub(super) name: &'a str,
    /// Whether a lost report would leave a caller waiting, so the script retries it within a
    /// strict budget. Other reports get one short attempt, so they never slow the harness.
    pub(super) retry: bool,
}

/// The hooks an activity hook script is rendered for.
pub(super) struct HookScript<'a> {
    /// Every hook the adapter registers, which is every hook the script forwards.
    pub(super) hooks: &'a [Hook<'a>],
}

/// The report half shared by hook scripts and in-process harness extensions: the
/// Platform API endpoint, the session identity and the retrying POST.
const REPORTER: &str = r#"// agentd's port changes when it restarts, so the endpoint is read on every report.
function platformUrl() {
  try {
    const base = readFileSync(__PLATFORM_API_URL_FILE__, "utf8").trim();
    return base === "" ? "" : base + __SESSION_HOOKS_PATH__;
  } catch {
    return "";
  }
}

const token = process.env.AGENT_SESSION_TOKEN;
const sessionId = process.env.AGENT_SESSION_ID;

// `node:http` rather than `fetch`: a harness that installs a proxy-aware global dispatcher, as Pi
// does for HTTP(S)_PROXY, would otherwise send the Platform API report through the proxy.
function post(url, body, timeout) {
  return new Promise((resolve) => {
    try {
      const target = new URL(url);
      const request = (target.protocol === "https:" ? https : http).request(
        target,
        {
          method: "POST",
          headers: {
            "content-type": "application/json",
            "content-length": Buffer.byteLength(body),
            authorization: `Bearer ${token}`,
          },
          timeout,
        },
        (response) => {
          response.resume();
          response.on("end", () => resolve(response.statusCode >= 200 && response.statusCode < 300));
          response.on("error", () => resolve(false));
        },
      );
      request.on("timeout", () => request.destroy());
      request.on("error", () => resolve(false));
      request.end(body);
    } catch {
      resolve(false);
    }
  });
}

// Sends one report. One a caller waits for retries within a strict budget, and the payload keeps
// the same event ID across retries, including a lost response. Other reports use one short
// best-effort attempt.
async function report(fields, retry) {
  const url = platformUrl();
  if (!url || !token || !sessionId) return;
  const payload = JSON.stringify({ sessionId, eventId: randomUUID(), ...fields });
  const attempts = retry ? 3 : 1;
  const budget = retry ? 1500 : 300;
  const perAttempt = retry ? 450 : 250;
  const deadline = Date.now() + budget;
  for (let attempt = 0; attempt < attempts; attempt += 1) {
    const remaining = deadline - Date.now();
    if (remaining <= 0) break;
    if (await post(url, payload, Math.min(perAttempt, remaining))) break;
    if (attempt < attempts - 1) {
      const pause = Math.min(75, deadline - Date.now());
      if (pause > 0) await new Promise((resolve) => setTimeout(resolve, pause));
    }
  }
}

// A string field as the Platform API accepts it: an ID that does not fit is left out rather than
// cut, since a cut ID names nothing. Other text is cut to fit.
function field(value, limit, cut) {
  if (typeof value !== "string" || value === "") return undefined;
  if (Buffer.byteLength(value) <= limit) return value;
  if (!cut) return undefined;
  let text = value.slice(0, limit);
  while (Buffer.byteLength(text) > limit) text = text.slice(0, -1);
  // A cut between the two halves of a character would leave half of it, which no JSON reader takes.
  return /[\uD800-\uDBFF]$/.test(text) ? text.slice(0, -1) : text;
}
"#;

const TEMPLATE: &str = r#"import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import http from "node:http";
import https from "node:https";

__REPORTER__
// Harness hook event -> whether its report is retried. Rendered from the adapter's table. Events
// not listed are not forwarded.
const HOOKS = __HOOKS__;

function read(stream) {
  // Codex 0.156 keeps stdin open while waiting for the hook to exit.
  // Resolve on a complete object without waiting for EOF or stream cleanup.
  return new Promise((resolve) => {
    let data = "";
    const finish = (value) => {
      stream.off("data", onData);
      stream.off("end", onEnd);
      stream.off("error", onEnd);
      resolve(value);
    };
    const parse = () => {
      try {
        const value = JSON.parse(data);
        return value !== null && typeof value === "object" && !Array.isArray(value) ? value : null;
      } catch {
        return null;
      }
    };
    const onData = (chunk) => {
      data += chunk;
      if (data.length > 1048576) {
        finish(null);
      } else {
        const value = parse();
        if (value !== null) finish(value);
      }
    };
    const onEnd = () => finish(parse());
    stream.setEncoding("utf8");
    stream.on("data", onData);
    stream.on("end", onEnd);
    stream.on("error", onEnd);
  });
}

const input = await read(process.stdin);
if (!platformUrl() || !token || !sessionId || input === null) process.exit(0);
const name = input.hook_event_name;
if (typeof name !== "string" || !Object.hasOwn(HOOKS, name)) process.exit(0);
// A nested Agent's own reports carry an agent_id; never forward those.
if (input.agent_id) process.exit(0);

// The hook's own fields. agentd decides what they mean.
const hook = {
  name,
  source: field(input.source, __MAX_FIELD_BYTES__, true),
  notificationType: field(input.notification_type, __MAX_FIELD_BYTES__, false),
  promptId: field(input.prompt_id, __MAX_FIELD_BYTES__, false),
  turnId: field(input.turn_id, __MAX_FIELD_BYTES__, false),
  toolName: field(input.tool_name, __MAX_FIELD_BYTES__, false),
  toolUseId: field(input.tool_use_id, __MAX_FIELD_BYTES__, false),
  error: field(input.error, __MAX_ERROR_BYTES__, true),
};
const fields = { hook };
if (name === "SessionStart") {
  if (typeof input.session_id !== "string" || input.session_id === "") process.exit(0);
  fields.nativeSessionId = input.session_id;
  if (typeof input.transcript_path === "string" && input.transcript_path !== "") {
    fields.transcriptPath = input.transcript_path;
  }
}
await report(fields, HOOKS[name]);
process.exit(0);
"#;

/// Renders the report code, which needs `randomUUID` from `node:crypto`, `readFileSync` from
/// `node:fs` and the default exports of `node:http` and `node:https` in scope.
///
/// # Errors
///
/// Returns an error when the endpoint locations cannot be encoded as JSON.
pub(super) fn reporter() -> Result<String, serde_json::Error> {
    Ok(REPORTER
        .replace(
            "__PLATFORM_API_URL_FILE__",
            &serde_json::to_string(crate::sandbox::platform::PLATFORM_API_URL_FILE)?,
        )
        .replace(
            "__SESSION_HOOKS_PATH__",
            &serde_json::to_string(crate::platform_api::SESSION_HOOKS_PATH)?,
        ))
}

impl HookScript<'_> {
    /// Renders the hook script with the adapter's table embedded.
    ///
    /// # Errors
    ///
    /// Returns an error when the table cannot be encoded as JSON.
    pub(super) fn render(&self) -> Result<String, serde_json::Error> {
        let hooks = self
            .hooks
            .iter()
            .map(|hook| (hook.name.to_owned(), serde_json::Value::Bool(hook.retry)))
            .collect::<serde_json::Map<_, _>>();
        Ok(TEMPLATE
            .replace("__REPORTER__", &reporter()?)
            .replace("__HOOKS__", &serde_json::to_string(&serde_json::Value::Object(hooks))?)
            .replace("__MAX_FIELD_BYTES__", &HookFacts::MAX_FIELD_BYTES.to_string())
            .replace("__MAX_ERROR_BYTES__", &HookFacts::MAX_ERROR_BYTES.to_string()))
    }

    /// Hook event names the adapter registers: exactly the table's names.
    pub(super) fn event_names(&self) -> impl Iterator<Item = &str> {
        self.hooks.iter().map(|hook| hook.name)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::{Hook, HookScript};

    #[tokio::test]
    async fn hook_exits_after_complete_json_even_when_stdin_remains_open() {
        use tokio::io::AsyncWriteExt as _;

        let script = HookScript {
            hooks: &[Hook {
                name: "SessionStart",
                retry: true,
            }],
        }
        .render()
        .expect("script");
        let mut child = start_hook(&script, None).await;
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(br#"{"hook_event_name":"SessionStart"}"#)
            .await
            .expect("write hook payload");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if let Some(status) = child.try_wait().expect("hook status") {
                assert!(status.success());
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "hook waited for stdin EOF");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// A harness that outlives an `agentd` restart keeps its launch environment and its hook
    /// script, so the hook must reach whichever endpoint the URL file names when it runs.
    #[tokio::test]
    async fn the_same_hook_follows_the_platform_api_url_file_to_a_new_port() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let url_file = directory.path().join("platform-api-url");
        let script = HookScript {
            hooks: &[Hook {
                name: "SessionStart",
                retry: true,
            }],
        }
        .render()
        .expect("script")
        // The guest path is not writable here; point the script at a file the test owns.
        .replacen(
            &serde_json::to_string(crate::sandbox::platform::PLATFORM_API_URL_FILE).expect("path"),
            &serde_json::to_string(&url_file).expect("path"),
            1,
        );

        // Both stay bound, so the restarted daemon's port differs from the first.
        let first = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.expect("listener");
        let restarted = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.expect("listener");
        for listener in [&first, &restarted] {
            let port = listener.local_addr().expect("address").port();
            std::fs::write(&url_file, format!("http://127.0.0.1:{port}\n")).expect("URL file");
            assert_eq!(
                report_request_line(&script, listener).await,
                "POST /v1/session/hooks HTTP/1.1"
            );
        }
    }

    /// Waits for Node startup separately from the hook behavior under test. Hosted Windows
    /// ARM64 runners can take more than ten seconds to start Node under parallel test load.
    async fn start_hook(script: &str, identity: Option<(&str, &str)>) -> tokio::process::Child {
        use tokio::io::AsyncReadExt as _;

        let script = script.replacen(
            "const input = await read(process.stdin);",
            "process.stdout.write('ready\\n');\nconst input = await read(process.stdin);",
            1,
        );
        let mut command = tokio::process::Command::new("node");
        command
            .arg("--input-type=module")
            .arg("-e")
            .arg(script)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .env_remove("AGENT_SESSION_TOKEN")
            .env_remove("AGENT_SESSION_ID")
            .kill_on_drop(true);
        if let Some((token, session)) = identity {
            command
                .env("AGENT_SESSION_TOKEN", token)
                .env("AGENT_SESSION_ID", session);
        }
        let mut child = command
            .spawn()
            .expect("Node.js runs the hook script, as it does in every sandbox and CI host");
        let mut ready = [0; 6];
        tokio::time::timeout(
            std::time::Duration::from_mins(1),
            child.stdout.as_mut().expect("stdout").read_exact(&mut ready),
        )
        .await
        .expect("Node started")
        .expect("Node reported readiness");
        assert_eq!(&ready, b"ready\n");
        child
    }

    /// Runs the hook for one `SessionStart` and returns the request line it sends to `listener`.
    ///
    /// An attempt that times out after its connection is accepted but before it sends a request
    /// leaves a connection with no request line, and the hook retries on a new one, so connections
    /// that close without a request are skipped.
    async fn report_request_line(script: &str, listener: &tokio::net::TcpListener) -> String {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let mut child = start_hook(script, Some(("token", "session"))).await;
        let mut stdin = child.stdin.take().expect("stdin");
        stdin
            .write_all(br#"{"hook_event_name":"SessionStart","session_id":"native"}"#)
            .await
            .expect("write hook payload");
        drop(stdin);
        let line = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let (stream, _) = listener.accept().await.expect("accept");
                let mut line = String::new();
                let read = tokio::io::BufReader::new(stream).read_line(&mut line).await;
                // A connection reset before its request carries no request line either.
                if read.is_ok() && !line.trim_end().is_empty() {
                    return line.trim_end().to_owned();
                }
            }
        })
        .await
        .expect("hook sent a request");
        child.kill().await.expect("stop hook");
        line
    }

    /// Runs `script` for one harness hook `payload` and returns the report it sends to the
    /// Platform API, as JSON, or `None` when the hook exits without sending one.
    pub(in crate::harness) async fn report(script: &str, payload: &serde_json::Value) -> Option<serde_json::Value> {
        use tokio::io::AsyncWriteExt as _;

        let directory = tempfile::TempDir::new().expect("temporary directory");
        let url_file = directory.path().join("platform-api-url");
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.expect("listener");
        let port = listener.local_addr().expect("address").port();
        std::fs::write(&url_file, format!("http://127.0.0.1:{port}\n")).expect("URL file");
        let script = script.replacen(
            &serde_json::to_string(crate::sandbox::platform::PLATFORM_API_URL_FILE).expect("path"),
            &serde_json::to_string(&url_file).expect("path"),
            1,
        );
        let mut child = start_hook(&script, Some(("token", "session"))).await;
        let mut stdin = child.stdin.take().expect("stdin");
        stdin
            .write_all(payload.to_string().as_bytes())
            .await
            .expect("write hook payload");
        drop(stdin);
        let body = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                // A connection the hook made before it exited is still queued, so accepting first
                // never misses a report.
                tokio::select! {
                    biased;
                    accepted = listener.accept() => {
                        let (stream, _) = accepted.expect("accept");
                        // An attempt that timed out before its request is retried on a new
                        // connection.
                        if let Some(body) = request_body(stream).await {
                            return Some(body);
                        }
                    }
                    _ = child.wait() => return None,
                }
            }
        })
        .await
        .expect("hook reported or exited");
        child.kill().await.expect("stop hook");
        Some(serde_json::from_slice(&body?).expect("report JSON"))
    }

    /// Reads the body of the HTTP request on `stream`, or `None` when it closes before one.
    async fn request_body(stream: tokio::net::TcpStream) -> Option<Vec<u8>> {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _};

        let mut reader = tokio::io::BufReader::new(stream);
        let mut length = None;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.ok()?;
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("content-length: ") {
                length = Some(value.parse().expect("content length"));
            }
        }
        let mut body = vec![0; length?];
        reader.read_exact(&mut body).await.ok()?;
        Some(body)
    }
}
