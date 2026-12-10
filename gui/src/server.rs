//! The HTTP API the page uses, a thin layer over [`CoreHandle`].

use std::{convert::Infallible, sync::Arc};

use agent::{
    Harness,
    control_api::Ended,
    gui::{
        AgentAction, CoreHandle, OpenError, TerminalHandle, TerminalInput, TerminalOutput,
        instance::{CONTROL_HANDOFF_PATH, CONTROL_STOP_PATH, STOP_REFUSED},
    },
};
use axum::{
    Json, Router,
    extract::{
        Path, Query, Request, State as Extract,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{delete, get, post, put},
};
use futures_util::{SinkExt as _, StreamExt as _};
use sandbox::terminal::TerminalSize;
use serde::Deserialize;
use tokio::{net::TcpListener, sync::watch};

use crate::{
    assets,
    security::{Guard, HANDOFF_PATH, TERMINAL_PATH, Terminal},
    settings::Settings,
    view::{State, ViewKind},
};

/// How long a GUI asked to stop waits for its answer to go out before it exits.
const STOP_DELAY: std::time::Duration = std::time::Duration::from_millis(200);

/// What every handler shares.
#[derive(Clone, Debug)]
pub(crate) struct App {
    pub(crate) core: CoreHandle,
    pub(crate) guard: Arc<Guard>,
    pub(crate) states: watch::Receiver<State>,
    pub(crate) settings: Arc<Settings>,
}

/// Serves the API and the page on `listener` until the process ends.
pub(crate) async fn serve(listener: TcpListener, app: App) {
    if let Err(error) = axum::serve(listener, router(app)).await {
        eprintln!("agent-gui: the server stopped: {error}");
    }
}

#[allow(
    clippy::literal_string_with_formatting_args,
    reason = "axum names path parameters in braces"
)]
pub(crate) fn router(app: App) -> Router {
    let agent = "/api/v1/agents/{agent}";
    let session = "/api/v1/agents/{agent}/sessions/{session}";
    Router::new()
        .route(HANDOFF_PATH, post(handoff))
        .route(CONTROL_HANDOFF_PATH, post(control_handoff))
        .route(CONTROL_STOP_PATH, post(control_stop))
        .route("/api/v1/events", get(events))
        .route(agent, delete(delete_agent))
        .route(&format!("{agent}/start"), post(start))
        .route(&format!("{agent}/stop"), post(stop))
        .route(&format!("{agent}/restart"), post(restart))
        .route(&format!("{agent}/log"), get(log))
        .route(&format!("{agent}/open"), post(open))
        .route(&format!("{agent}/sessions"), post(create_session))
        .route(session, delete(delete_session))
        .route(&format!("{session}/archive"), post(archive_session))
        .route(&format!("{session}/open-in-terminal"), post(open_in_terminal))
        .route(&format!("{session}/ticket"), post(ticket))
        .route(TERMINAL_PATH, get(terminal))
        .route("/api/v1/forwards/close", post(close_forward))
        .route("/api/v1/ssh-setup", post(ssh_setup))
        .route("/api/v1/settings", get(settings))
        .route("/api/v1/settings/start-at-login", put(start_at_login))
        .route("/api/v1/update", post(update))
        .fallback(|uri: axum::http::Uri| async move { assets::serve(&uri) })
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

/// Refuses what [`Guard::check`] refuses and marks every response as this app's.
async fn guard(Extract(app): Extract<App>, request: Request, next: Next) -> Response {
    let refusal = app
        .guard
        .check(request.method(), request.uri().path(), request.headers())
        .err();
    let api = request.uri().path().starts_with("/api/");
    let mut response = match refusal {
        Some(refusal) => (refusal.status(), refusal.reason()).into_response(),
        None => next.run(request).await,
    };
    let headers = response.headers_mut();
    if let Ok(policy) = HeaderValue::from_str(&app.guard.content_security_policy()) {
        headers.insert(header::CONTENT_SECURITY_POLICY, policy);
    }
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    if api {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

/// Sends the state now and again each time it changes, as Server-Sent Events. The page reads them with `fetch`,
/// since `EventSource` cannot send the secret's header.
async fn events(Extract(app): Extract<App>) -> impl IntoResponse {
    let mut states = app.states;
    states.mark_changed();
    let events = futures_util::stream::unfold(states, |mut states| async move {
        states.changed().await.ok()?;
        let json = serde_json::to_string(&*states.borrow_and_update()).ok()?;
        Some((Ok::<_, Infallible>(Event::default().data(json)), states))
    });
    Sse::new(events).keep_alive(KeepAlive::default())
}

/// Answers 204, or 422 with the reason.
fn done(outcome: Result<(), String>) -> Response {
    match outcome {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => failed(&error, None),
    }
}

/// 422 with the reason, and a code for the page when it offers a way out.
fn failed(error: &str, code: Option<&str>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(serde_json::json!({ "error": error, "code": code })),
    )
        .into_response()
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Start {
    allow_low_disk: bool,
}

async fn start(Extract(app): Extract<App>, Path(agent): Path<String>, Json(body): Json<Start>) -> Response {
    let action = AgentAction::Start {
        allow_low_disk: body.allow_low_disk,
    };
    match app.core.agent(&agent, action).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) if refused_for_low_disk(&error) => failed(&error, Some("lowDisk")),
        Err(error) => failed(&error, None),
    }
}

/// Whether agentd refused to start an agent because the host disk is low. agentd says so only in its message, which
/// names the flag that starts anyway.
pub(crate) fn refused_for_low_disk(error: &str) -> bool {
    error.contains("--allow-low-disk")
}

async fn stop(Extract(app): Extract<App>, Path(agent): Path<String>) -> Response {
    done(app.core.agent(&agent, AgentAction::Stop).await)
}

async fn restart(Extract(app): Extract<App>, Path(agent): Path<String>) -> Response {
    done(app.core.agent(&agent, AgentAction::Restart).await)
}

async fn delete_agent(Extract(app): Extract<App>, Path(agent): Path<String>) -> Response {
    done(app.core.agent(&agent, AgentAction::Delete).await)
}

async fn log(Extract(app): Extract<App>, Path(agent): Path<String>) -> Response {
    match app.core.log(&agent).await {
        Ok(log) => Json(serde_json::json!({
            "problem": log.problem,
            "failure": log.failure,
            "output": log.output,
        }))
        .into_response(),
        Err(error) => failed(&error, None),
    }
}

#[derive(Deserialize)]
struct Open {
    view: ViewKind,
}

async fn open(Extract(app): Extract<App>, Path(agent): Path<String>, Json(body): Json<Open>) -> Response {
    match app.core.open(&agent, body.view.view()).await {
        Ok(opened) => Json(serde_json::json!({ "opened": opened })).into_response(),
        Err(OpenError::SshNotSetUp) => failed(
            &format!(
                "{} reaches agents over SSH, which isn't set up on this machine yet",
                body.view.label()
            ),
            Some("sshNotSetUp"),
        ),
        Err(OpenError::Failed(error)) => failed(&error, None),
    }
}

async fn ssh_setup(Extract(app): Extract<App>) -> Response {
    done(app.settings.agentctl(&["ssh-config", "install"]).await)
}

#[derive(Deserialize)]
struct NewSession {
    name: String,
    harness: Option<Harness>,
    prompt: Option<String>,
}

async fn create_session(
    Extract(app): Extract<App>,
    Path(agent): Path<String>,
    Json(body): Json<NewSession>,
) -> Response {
    let prompt = body.prompt.filter(|prompt| !prompt.trim().is_empty());
    done(app.core.create_session(&agent, &body.name, body.harness, prompt).await)
}

async fn delete_session(Extract(app): Extract<App>, Path((agent, session)): Path<(String, String)>) -> Response {
    done(app.core.delete_session(&agent, &session).await)
}

#[derive(Deserialize)]
struct Archive {
    archived: bool,
}

async fn archive_session(
    Extract(app): Extract<App>,
    Path((agent, session)): Path<(String, String)>,
    Json(body): Json<Archive>,
) -> Response {
    done(app.core.set_session_archived(&agent, &session, body.archived).await)
}

async fn open_in_terminal(Extract(app): Extract<App>, Path((agent, session)): Path<(String, String)>) -> Response {
    done(app.core.open_in_terminal(&agent, &session).await)
}

#[derive(Deserialize)]
struct CloseForward {
    url: String,
}

async fn close_forward(Extract(app): Extract<App>, Json(body): Json<CloseForward>) -> Response {
    done(app.core.close_forward(&body.url).await)
}

async fn settings(Extract(app): Extract<App>) -> Response {
    Json(app.settings.view().await).into_response()
}

#[derive(Deserialize)]
struct StartAtLogin {
    enabled: bool,
}

async fn start_at_login(Extract(app): Extract<App>, Json(body): Json<StartAtLogin>) -> Response {
    done(app.settings.set_start_at_login(body.enabled))
}

#[derive(Deserialize)]
struct Update {
    /// The release the page offered.
    version: String,
}

async fn update(Extract(app): Extract<App>, Json(body): Json<Update>) -> Response {
    done(app.settings.update(&body.version))
}

#[derive(Deserialize)]
struct Handoff {
    handoff: String,
}

/// The secret, for a page the GUI opened with a handoff that has not been used.
async fn handoff(Extract(app): Extract<App>, Json(body): Json<Handoff>) -> Response {
    app.guard.redeem_handoff(&body.handoff).map_or_else(
        || {
            (
                StatusCode::UNAUTHORIZED,
                "This link was used already. Open agentctl again from its icon.",
            )
                .into_response()
        },
        |secret| Json(serde_json::json!({ "secret": secret })).into_response(),
    )
}

/// A handoff for another program of the same person, such as a second `agent-gui`, to open the page with.
async fn control_handoff(Extract(app): Extract<App>) -> Response {
    Json(serde_json::json!({ "handoff": app.guard.handoff() })).into_response()
}

/// Stops this GUI, for an update. The answer goes out first, and the process ends, which lets go of the home.
///
/// The GUI notes first that it stopped for an update, which starts it again, and keeps running if it cannot.
async fn control_stop(Extract(app): Extract<App>) -> Response {
    if let Err(error) = agent::gui::instance::note_restart(app.settings.home()) {
        return failed(
            &format!("agent-gui would not be started again after the update: {error}"),
            Some(STOP_REFUSED),
        );
    }
    tokio::spawn(async {
        tokio::time::sleep(STOP_DELAY).await;
        std::process::exit(0);
    });
    StatusCode::NO_CONTENT.into_response()
}

/// A ticket for the page to open the session's terminal with, since a browser cannot send the secret's header on a
/// WebSocket.
async fn ticket(Extract(app): Extract<App>, Path((agent, session)): Path<(String, String)>) -> Response {
    let ticket = app.guard.issue(Terminal { agent, session });
    Json(serde_json::json!({ "ticket": ticket })).into_response()
}

/// The ticket and the terminal's size when the page opens it.
#[derive(Deserialize)]
struct Opening {
    ticket: String,
    cols: u16,
    rows: u16,
}

async fn terminal(Extract(app): Extract<App>, Query(opening): Query<Opening>, upgrade: WebSocketUpgrade) -> Response {
    let Some(terminal) = app.guard.redeem(&opening.ticket) else {
        return (StatusCode::UNAUTHORIZED, "the ticket is not valid").into_response();
    };
    let size = match TerminalSize::new(opening.rows, opening.cols) {
        Ok(size) => size,
        Err(error) => return (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
    };
    upgrade.on_upgrade(move |socket| relay(socket, app.core, terminal, size))
}

/// What the page sends besides keys: its terminal's new size.
#[derive(Deserialize)]
struct Resize {
    cols: u16,
    rows: u16,
}

/// Carries a session's terminal over the WebSocket. Binary frames are the terminal's bytes both ways. A text frame
/// from the page is a resize. A text frame from the server says how the terminal ended, as `{"ended": …}` with
/// `exited`, `detached` or `error`, and the server closes the socket after it.
///
/// When the page goes away, the input is dropped, which detaches, and the session keeps running.
///
/// Output and input are forwarded apart, as the core's relay does, since a program that is busy drawing may take no
/// input until its output is read.
async fn relay(mut socket: WebSocket, core: CoreHandle, terminal: Terminal, size: TerminalSize) {
    let TerminalHandle { mut output, input, .. } =
        match core.open_terminal(&terminal.agent, &terminal.session, size).await {
            Ok(handle) => handle,
            Err(error) => {
                let _ = socket.send(ended(&Ended::Error(error))).await;
                return;
            }
        };
    let (mut page, mut typed) = socket.split();
    let showing = async move {
        loop {
            let ended_with = match output.recv().await {
                Some(TerminalOutput::Bytes(bytes)) => {
                    if page.send(Message::Binary(bytes)).await.is_err() {
                        return;
                    }
                    continue;
                }
                Some(TerminalOutput::Ended(reason)) => reason,
                None => Ended::Error("the terminal closed".into()),
            };
            let _ = page.send(ended(&ended_with)).await;
            let _ = page.close().await;
            return;
        }
    };
    let typing = async move {
        while let Some(Ok(message)) = typed.next().await {
            let sent = match message {
                Message::Binary(bytes) => input.send(TerminalInput::Bytes(bytes)).await,
                Message::Text(text) => {
                    match serde_json::from_str::<Resize>(&text)
                        .ok()
                        .and_then(|resize| TerminalSize::new(resize.rows, resize.cols).ok())
                    {
                        Some(size) => input.send(TerminalInput::Resize(size)).await,
                        None => Ok(()),
                    }
                }
                Message::Close(_) => return,
                Message::Ping(_) | Message::Pong(_) => Ok(()),
            };
            if sent.is_err() {
                return;
            }
        }
    };
    // Either end finishing ends both: the page went away, which detaches, or the terminal ended.
    tokio::select! {
        () = showing => {}
        () = typing => {}
    }
}

fn ended(reason: &Ended) -> Message {
    let reason = match reason {
        Ended::Exited(code) => serde_json::json!({ "exited": code }),
        Ended::Detached => serde_json::json!({ "detached": true }),
        Ended::Error(message) => serde_json::json!({ "error": message }),
        // Only a sign-in ends this way, and the page attaches to sessions.
        Ended::SignedIn(_) | Ended::NotKept(_) => serde_json::json!({ "error": agent::client::AS_A_SIGN_IN }),
    };
    Message::Text(serde_json::json!({ "ended": reason }).to_string().into())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use agent::gui::instance::CONTROL_HEADER;
    use axum::{
        body::Body,
        http::{Method, Request as HttpRequest},
    };
    use tower::ServiceExt as _;

    use super::*;

    const PORT: u16 = 4321;
    const PAGE: &str = "http://127.0.0.1:4321";
    /// A page another server on this machine serves, which the person's browser may visit.
    const OTHER_PAGE: &str = "http://127.0.0.1:8080";

    struct Server {
        home: tempfile::TempDir,
        guard: Arc<Guard>,
        secret: String,
        router: Router,
    }

    /// A server whose agentd cannot be started, which these requests never need.
    fn server() -> Server {
        let directory = tempfile::TempDir::new().expect("home");
        let home = agent::local::home::ControlPlaneHome::resolve(Some(directory.path())).expect("home");
        let core = agent::gui::start(agent::gui::Options::in_directory(directory.path(), home.clone())).expect("core");
        let guard = Arc::new(Guard::new(PORT, None, "token".into()));
        let secret = guard.secret().to_owned();
        let (_, states) = watch::channel(State::Connecting);
        let app = App {
            core,
            guard: Arc::clone(&guard),
            states,
            settings: Arc::new(Settings::new(home, directory.path().join("agentctl"))),
        };
        Server {
            home: directory,
            guard,
            secret,
            router: router(app),
        }
    }

    async fn send(server: &Server, method: Method, path: &str, headers: &[(&str, &str)]) -> Response {
        send_body(server, method, path, headers, Body::empty()).await
    }

    async fn send_body(server: &Server, method: Method, path: &str, headers: &[(&str, &str)], body: Body) -> Response {
        let mut request = HttpRequest::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:4321");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        server
            .router
            .clone()
            .oneshot(request.body(body).expect("request"))
            .await
            .expect("response")
    }

    async fn body(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.expect("body");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Whether `response` lets a page of another origin read it, or hands the browser something to send back.
    fn shares(response: &Response) -> bool {
        let headers = response.headers();
        headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN) || headers.contains_key(header::SET_COOKIE)
    }

    #[tokio::test]
    async fn the_page_does_not_carry_the_secret_and_cannot_be_framed() {
        let server = server();
        let response = send(&server, Method::GET, "/", &[("sec-fetch-site", "none")]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!shares(&response));
        let policy = response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .expect("policy")
            .to_owned();
        assert!(
            policy.contains("frame-ancestors 'none'") && policy.contains("script-src 'self'"),
            "{policy}"
        );
        assert!(!body(response).await.contains(&server.secret));
    }

    #[tokio::test]
    async fn a_page_on_another_local_port_cannot_read_the_api() {
        let server = server();
        let bearer = format!("Bearer {}", server.secret);
        // What its scripts can send: without the secret, which only this origin's storage holds.
        for headers in [
            vec![("origin", OTHER_PAGE), ("sec-fetch-site", "same-site")],
            vec![("origin", OTHER_PAGE)],
            vec![("cookie", "secret=anything")],
        ] {
            for path in ["/api/v1/events", "/api/v1/settings"] {
                let response = send(&server, Method::GET, path, &headers).await;
                assert!(response.status().is_client_error(), "{path} {headers:?}");
                assert!(!shares(&response), "{path} {headers:?}");
                assert!(!body(response).await.contains(&server.secret));
            }
        }
        // Even with the secret, a request from another local origin is refused, and no preflight lets it through.
        let response = send(
            &server,
            Method::GET,
            "/api/v1/events",
            &[
                ("origin", OTHER_PAGE),
                ("sec-fetch-site", "same-site"),
                ("authorization", &bearer),
            ],
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let preflight = send(
            &server,
            Method::OPTIONS,
            "/api/v1/settings",
            &[
                ("origin", OTHER_PAGE),
                ("access-control-request-method", "GET"),
                ("access-control-request-headers", "authorization"),
            ],
        )
        .await;
        assert!(!shares(&preflight));
        assert!(preflight.status().is_client_error());
        // It cannot get a ticket for a terminal either.
        let ticket = send(
            &server,
            Method::POST,
            "/api/v1/agents/worker/sessions/main/ticket",
            &[("origin", OTHER_PAGE), ("authorization", &bearer)],
        )
        .await;
        assert_eq!(ticket.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_handoff_gets_the_page_the_secret_once() {
        let server = server();
        let redeem = |handoff: &str| {
            send_body(
                &server,
                Method::POST,
                HANDOFF_PATH,
                &[("origin", PAGE), ("content-type", "application/json")],
                Body::from(serde_json::json!({ "handoff": handoff }).to_string()),
            )
        };
        let handoff = server.guard.handoff();
        let response = redeem(&handoff).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!shares(&response));
        let body: serde_json::Value = serde_json::from_str(&body(response).await).expect("JSON");
        assert_eq!(body["secret"].as_str(), Some(server.secret.as_str()));
        assert_eq!(redeem(&handoff).await.status(), StatusCode::UNAUTHORIZED);
    }

    /// Only the refusal: a GUI that agrees ends the process, which here is the test's.
    #[tokio::test]
    async fn a_gui_that_cannot_note_its_restart_refuses_to_stop() {
        let server = server();
        // A folder where the note goes, which it cannot be written over, as on a full disk.
        std::fs::create_dir(server.home.path().join("gui.restart")).expect("in the way");
        let response = send(&server, Method::POST, CONTROL_STOP_PATH, &[(CONTROL_HEADER, "token")]).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let refusal: serde_json::Value = serde_json::from_str(&body(response).await).expect("JSON");
        assert_eq!(
            refusal["code"].as_str(),
            Some(STOP_REFUSED),
            "so the update tells it from another program"
        );
    }

    #[tokio::test]
    async fn another_program_with_the_token_gets_a_handoff_and_a_page_does_not() {
        let server = server();
        let program = send(
            &server,
            Method::POST,
            CONTROL_HANDOFF_PATH,
            &[(CONTROL_HEADER, "token")],
        )
        .await;
        assert_eq!(program.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_str(&body(program).await).expect("JSON");
        let handoff = body["handoff"].as_str().expect("a handoff");
        assert_eq!(server.guard.redeem_handoff(handoff), Some(server.secret.as_str()));

        let page = send(
            &server,
            Method::POST,
            CONTROL_HANDOFF_PATH,
            &[
                (CONTROL_HEADER, "token"),
                ("origin", OTHER_PAGE),
                ("sec-fetch-site", "same-site"),
            ],
        )
        .await;
        assert_eq!(page.status(), StatusCode::FORBIDDEN);
        assert!(!shares(&page));
        let without = send(&server, Method::POST, CONTROL_STOP_PATH, &[]).await;
        assert_eq!(
            without.status(),
            StatusCode::UNAUTHORIZED,
            "nothing stops it without the token"
        );
    }

    #[tokio::test]
    async fn the_page_with_the_secret_follows_agentd_and_gets_tickets() {
        let server = server();
        let bearer = format!("Bearer {}", server.secret);
        let events = send(
            &server,
            Method::GET,
            "/api/v1/events",
            &[("sec-fetch-site", "same-origin"), ("authorization", &bearer)],
        )
        .await;
        assert_eq!(events.status(), StatusCode::OK);
        assert_eq!(events.headers()[header::CONTENT_TYPE], "text/event-stream");
        assert!(!shares(&events));
        let ticket = send(
            &server,
            Method::POST,
            "/api/v1/agents/worker/sessions/main/ticket",
            &[
                ("origin", PAGE),
                ("sec-fetch-site", "same-origin"),
                ("authorization", &bearer),
            ],
        )
        .await;
        assert_eq!(ticket.status(), StatusCode::OK);
        let ticket: serde_json::Value = serde_json::from_str(&body(ticket).await).expect("JSON");
        assert_eq!(ticket["ticket"].as_str().map(str::len), Some(64));
    }
}
