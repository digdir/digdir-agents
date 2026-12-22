//! Sandbox-facing Platform API endpoint.
//!
//! Harness processes inside a sandbox reach the host through the mediated
//! Network Backend's host alias, which rewrites to host loopback. This module
//! owns the loopback listener and its session-report route: per-launch reports
//! carrying the harness-native conversation ID and transcript location (on
//! start) and activity signals folded into session status. The same listener
//! is the growth point for later platform tools (MCP), so nothing here assumes
//! the report route is the only one.
//!
//! Requests originate inside sandboxes and are untrusted: parsing is bounded,
//! authentication is a per-launch bearer token, and failures return nothing
//! but a status code.

use std::rc::Rc;

use futures_util::{FutureExt as _, StreamExt as _, stream::FuturesUnordered};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
};

use crate::{Error, sessions};

/// Upper bound for the request line and headers.
const MAX_HEAD_BYTES: usize = 8_192;

/// Upper bound for a request body.
const MAX_BODY_BYTES: usize = 4_096;

/// Time budget for one connection, request and response included.
const CONNECTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const MAX_CONCURRENT_CONNECTIONS: usize = 64;
const MAX_NATIVE_SESSION_ID_BYTES: usize = 1_024;
const MAX_TRANSCRIPT_PATH_BYTES: usize = 4_096;
type ConnectionFuture = futures_util::future::LocalBoxFuture<'static, ()>;

/// Route harness hooks report session activity to.
pub const SESSION_HOOKS_PATH: &str = "/v1/session/hooks";

/// Binds the Platform API listener on a loopback port the operating system selects.
///
/// The port is not stable across daemon starts: sandboxes read the current
/// endpoint from a file agent setup rewrites on every pass, so a port reserved
/// or taken while `agentd` was down never prevents startup.
///
/// # Errors
///
/// Returns an error when no loopback port can be bound.
pub async fn bind() -> Result<TcpListener, Error> {
    Ok(TcpListener::bind(("127.0.0.1", 0)).await?)
}

/// Serves Platform API requests from sandboxes until the listener fails.
pub struct Server {
    sessions: Rc<dyn sessions::SessionReports>,
    on_error: Rc<dyn Fn(&Error)>,
}

impl Server {
    /// Creates a Platform API server that records what harnesses report; it
    /// holds no other session capability.
    #[must_use]
    pub fn new(sessions: Rc<dyn sessions::SessionReports>, on_error: Rc<dyn Fn(&Error)>) -> Self {
        Self { sessions, on_error }
    }

    /// Accepts and handles connections until the listener fails.
    ///
    /// # Errors
    ///
    /// Returns an error when accepting connections fails permanently.
    pub async fn serve(self: Rc<Self>, listener: TcpListener) -> Result<(), Error> {
        let mut connections = FuturesUnordered::<ConnectionFuture>::new();
        loop {
            tokio::select! {
                accepted = listener.accept(), if connections.len() < MAX_CONCURRENT_CONNECTIONS => {
                    let (stream, _) = accepted?;
                    let server = self.clone();
                    connections.push(async move {
                        let outcome = tokio::time::timeout(CONNECTION_TIMEOUT, server.handle(stream)).await;
                        match outcome {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => (server.on_error)(&error),
                            Err(_) => {
                                (server.on_error)(&Error::Session("Platform API connection timed out".into()));
                            }
                        }
                    }.boxed_local());
                }
                Some(()) = connections.next(), if !connections.is_empty() => {}
            }
        }
    }

    async fn handle(&self, mut stream: TcpStream) -> Result<(), Error> {
        let request = match read_request(&mut stream).await {
            Ok(request) => request,
            Err(status) => return respond(&mut stream, status).await,
        };
        let status = self.dispatch(&request).await;
        respond(&mut stream, status).await
    }

    async fn dispatch(&self, request: &Request) -> u16 {
        if request.method != "POST" {
            return 405;
        }
        if request.target != SESSION_HOOKS_PATH {
            return 404;
        }
        let Some(token) = request.bearer_token() else {
            return 401;
        };
        let Ok(token) = token.parse::<sessions::LaunchToken>() else {
            return 401;
        };
        let Ok(report) = serde_json::from_slice::<SessionReport>(&request.body) else {
            return 400;
        };
        self.accept_report(&token, &report).await
    }

    /// Applies one authenticated session report: it maps what the harness reported to evidence
    /// and applies it to the session, recording the native session ID and transcript location
    /// when the harness started.
    ///
    /// The per-launch token rejects reports from earlier harness incarnations.
    /// Sessions in one agent share a Unix identity and are not mutually
    /// isolated security principals. A stale token on a start report is rejected,
    /// so the ID is never attributed to the wrong launch. On any other report it
    /// is a silent no-op, so the hook does not retry a report it can never land.
    async fn accept_report(&self, token: &sessions::LaunchToken, report: &SessionReport) -> u16 {
        let at = time::OffsetDateTime::now_utc();
        let conversation = crate::harness::Conversation {
            id: &report.native_session_id,
            transcript: report.transcript_path.as_deref().filter(|path| !path.is_empty()),
        };
        // A start names its conversation, and a stale launch's start is refused before it is mapped.
        let stale = if report.native_session_id.is_empty() { 204 } else { 401 };
        let evidence = match (&report.hook, report.event) {
            (Some(facts), None) => {
                if !facts.within_limits() {
                    return 400;
                }
                let harness = match self.sessions.launch_harness(report.session_id, token).await {
                    Ok(harness) => harness,
                    Err(Error::NotFound) => return stale,
                    Err(error) => {
                        (self.on_error)(&error);
                        return 500;
                    }
                };
                match crate::harness::evidence(harness, facts, conversation) {
                    Some(evidence) => evidence,
                    None => return 204,
                }
            }
            (None, Some(event)) => event.evidence(&report.source, conversation.id, conversation.transcript),
            _ => return 400,
        };
        if let sessions::Evidence::Started {
            conversation,
            transcript,
        } = &evidence
        {
            if conversation.is_empty() || conversation.len() > MAX_NATIVE_SESSION_ID_BYTES {
                return 400;
            }
            // A transcript is read inside the reporting sandbox and must be an absolute path.
            if transcript
                .as_deref()
                .is_some_and(|path| !path.starts_with('/') || path.len() > MAX_TRANSCRIPT_PATH_BYTES)
            {
                return 400;
            }
        }
        let started = matches!(evidence, sessions::Evidence::Started { .. });
        match self
            .sessions
            .apply_reported_evidence(report.session_id, token, report.event_id, evidence, at)
            .await
        {
            Ok(_) => 204,
            Err(Error::NotFound) => {
                if started {
                    401
                } else {
                    204
                }
            }
            Err(error) => {
                (self.on_error)(&error);
                500
            }
        }
    }
}

/// One per-launch session report from a harness hook or extension.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SessionReport {
    session_id: sessions::SessionId,
    event_id: uuid::Uuid,
    /// The hook's own fields, which agentd maps to evidence for the session's harness.
    #[serde(default)]
    hook: Option<crate::harness::HookFacts>,
    /// The signal hook scripts sent before they forwarded `hook`, still sent by a Pi extension
    /// loaded before an upgrade.
    #[serde(default)]
    event: Option<ActivityEvent>,
    /// The conversation a harness start names.
    #[serde(default)]
    native_session_id: String,
    #[serde(default)]
    transcript_path: Option<String>,
    /// What `event` came from. Sent beside `event` only.
    #[serde(default)]
    source: String,
}

struct Request {
    method: String,
    target: String,
    authorization: Option<String>,
    body: Vec<u8>,
}

impl Request {
    fn bearer_token(&self) -> Option<&str> {
        let value = self.authorization.as_deref()?;
        let token = value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))?;
        (!token.is_empty() && token.len() <= 128).then_some(token)
    }
}

/// Reads one bounded HTTP/1.x request; the error is the response status code.
async fn read_request(stream: &mut TcpStream) -> Result<Request, u16> {
    let mut buffer = Vec::with_capacity(1_024);
    let head_end = loop {
        if let Some(position) = find_head_end(&buffer) {
            break position;
        }
        if buffer.len() >= MAX_HEAD_BYTES {
            return Err(431);
        }
        let mut chunk = [0_u8; 1_024];
        let read = stream.read(&mut chunk).await.map_err(|_| 400_u16)?;
        if read == 0 {
            return Err(400);
        }
        buffer.extend_from_slice(&chunk[..read]);
    };

    let head = std::str::from_utf8(&buffer[..head_end]).map_err(|_| 400_u16)?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().ok_or(400_u16)?;
    let mut parts = request_line.split(' ');
    let method = parts.next().ok_or(400_u16)?.to_owned();
    let target = parts.next().ok_or(400_u16)?.to_owned();

    let mut authorization = None;
    let mut content_length = 0_usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("authorization") {
            authorization = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse().map_err(|_| 400_u16)?;
        }
    }
    if content_length > MAX_BODY_BYTES {
        return Err(413);
    }

    let mut body = buffer[head_end + 4..].to_vec();
    if body.len() > content_length {
        return Err(400);
    }
    while body.len() < content_length {
        let mut chunk = vec![0_u8; content_length - body.len()];
        let read = stream.read(&mut chunk).await.map_err(|_| 400_u16)?;
        if read == 0 {
            return Err(400);
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Ok(Request {
        method,
        target,
        authorization,
        body,
    })
}

fn find_head_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn respond(stream: &mut TcpStream, status: u16) -> Result<(), Error> {
    let reason = match status {
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Content Too Large",
        431 => "Request Header Fields Too Large",
        _ => "Internal Server Error",
    };
    let response = format!("HTTP/1.1 {status} {reason}\r\nconnection: close\r\ncontent-length: 0\r\n\r\n");
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await?;
    Ok(())
}

/// One activity signal in the report shape hook scripts sent before they forwarded their hook's
/// own fields. Pi's extension keeps sending it until its harness is launched again. Remove this
/// with that shape.
#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
enum ActivityEvent {
    /// The harness process started (also carries the native session ID).
    SessionStart,
    /// The harness is working on a turn.
    TurnStarted,
    /// The harness ended a turn.
    TurnCompleted,
    /// The harness finished a turn or is blocked on the operator.
    WaitingForInput,
}

impl ActivityEvent {
    /// The evidence the signal carried, read as the activity model before evidence read it.
    #[must_use]
    fn evidence(self, source: &str, conversation: &str, transcript: Option<&str>) -> sessions::Evidence {
        match self {
            Self::SessionStart => sessions::Evidence::Started {
                conversation: conversation.to_owned(),
                transcript: transcript.map(str::to_owned),
            },
            Self::TurnStarted => sessions::Evidence::Working { turn: None },
            Self::TurnCompleted => sessions::Evidence::TurnEnded {
                turn: None,
                // Pi's extension named a run the operator interrupted this way.
                outcome: if source == "aborted" {
                    sessions::Outcome::Interrupted
                } else {
                    sessions::Outcome::Completed
                },
            },
            Self::WaitingForInput => sessions::Evidence::Waiting,
        }
    }
}
