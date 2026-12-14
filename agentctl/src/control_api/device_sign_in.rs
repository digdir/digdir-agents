//! A sign-in to a GitHub App with its device flow, which agentd runs itself.
//!
//! The flow is two plain HTTP calls, so it needs no program in a sandbox, as `gh` does for the browser sign-in. agentd
//! shows the one-time code in a terminal the client relays, waits for the person to approve it, and keeps the token,
//! so the token goes from GitHub to agentd and never to the client.

use std::{future::Future, rc::Rc};

use bytes::Bytes;
use sandbox::{
    LocalFuture,
    execution::ExecutionInput,
    terminal::{TerminalControl, TerminalSize},
};
use tokio::sync::{Notify, mpsc};
use zeroize::Zeroizing;

use super::{
    frames::Ended,
    relay::{OwnEvent, Program, ProgramProcess},
    server::KeepCredential,
};
use crate::{Error, github::device};

const CTRL_C: u8 = 0x03;
const CTRL_D: u8 = 0x04;
/// The longest answer read to the question whether to keep the token. Anything longer is no yes.
const MAX_ANSWER: usize = 16;

/// What a device sign-in keeps its token as.
pub(super) struct Target {
    /// The login to keep it as.
    pub(super) login: String,
    /// The GitHub user it must act as. Without one, the person confirms whom it acts as.
    pub(super) user: Option<String>,
}

/// Starts a device sign-in to the app with the client ID `client_id`, reaching GitHub at `endpoints`, and returns its
/// terminal. Once GitHub has issued the token, and the person has confirmed whom it acts as unless `target` names the
/// user, it goes to `keep`. `hold` is held until the sign-in is over, `keep` included, even after the client has gone.
pub(super) fn start(
    endpoints: device::Endpoints,
    client_id: String,
    target: Target,
    keep: KeepCredential,
    hold: impl Sized + 'static,
) -> Program {
    let (shows, events) = mpsc::unbounded_channel();
    let (typed, input) = mpsc::unbounded_channel();
    let stop = Rc::new(Notify::new());
    let terminal = Terminal {
        shows: shows.clone(),
        input,
        stop: stop.clone(),
    };
    tokio::task::spawn_local(async move {
        let _hold = hold;
        let ended = run(terminal, &endpoints, &client_id, target, keep).await;
        let _gone = shows.send(OwnEvent::Ended(ended));
    });
    let events = futures_util::stream::unfold(events, |mut events| async move {
        let event = events.recv().await?;
        Some((event, events))
    });
    Program::own(Rc::new(Typed(typed)), Box::pin(events), Box::new(Stop(stop)))
}

/// The sign-in's steps, and why its stream ends.
async fn run(
    mut terminal: Terminal,
    endpoints: &device::Endpoints,
    client_id: &str,
    target: Target,
    keep: KeepCredential,
) -> Ended {
    let code = match terminal.until(device::request_code(&endpoints.github, client_id)).await {
        None => return cancelled(false),
        Some(Err(error)) => return Ended::Error(error.to_string()),
        Some(Ok(code)) => code,
    };
    terminal.show(&format!(
        "Copy your one-time code: {}\nThen enter it at {}\n\nWaiting for GitHub...\n",
        code.user_code, code.verification_uri
    ));
    let token = match terminal
        .until(device::wait_for_token(&endpoints.github, client_id, &code))
        .await
    {
        None => return cancelled(false),
        Some(Err(error)) => return Ended::Error(error.to_string()),
        Some(Ok(token)) => token,
    };
    // GitHub has issued a token, so from here on, an end without keeping it leaves one that nobody holds.
    if target.user.is_none()
        && let Some(ended) = confirm(&mut terminal, endpoints, &token, &target.login).await
    {
        return ended;
    }
    match keep(token).await {
        Ok(kept) => Ended::SignedIn(kept),
        Err(error) => Ended::NotKept(error.to_string()),
    }
}

/// Shows whom `token` acts as and asks the person whether to keep it as `login`. It returns why the stream ends
/// instead, unless the person says yes.
async fn confirm(
    terminal: &mut Terminal,
    endpoints: &device::Endpoints,
    token: &Zeroizing<String>,
    login: &str,
) -> Option<Ended> {
    let checked = match terminal.until(endpoints.check(token, login)).await {
        None => return Some(cancelled(true)),
        Some(Err(error)) => return Some(Ended::NotKept(error.to_string())),
        Some(Ok(checked)) => checked,
    };
    terminal.show(&checked.summary(time::OffsetDateTime::now_utc()));
    terminal.show(&format!(
        "\nKeep the token as the login {login}, for agents to act as {}? [y/N] ",
        checked.account.identity.login
    ));
    match terminal.read_line().await {
        None => Some(cancelled(true)),
        Some(answer) if answer.trim().starts_with(['y', 'Y']) => None,
        Some(_) => Some(Ended::NotKept("the token was not kept".into())),
    }
}

/// Why the stream ends when the person cancels or the client goes, once GitHub has `issued` a token or before.
fn cancelled(issued: bool) -> Ended {
    if issued {
        Ended::NotKept("the sign-in was cancelled before the token was kept".into())
    } else {
        Ended::Error("the sign-in was cancelled".into())
    }
}

/// The sign-in's side of its terminal.
struct Terminal {
    shows: mpsc::UnboundedSender<OwnEvent>,
    input: mpsc::UnboundedReceiver<Bytes>,
    stop: Rc<Notify>,
}

impl Terminal {
    /// Shows `text`, with its lines ended as a terminal ends them.
    fn show(&self, text: &str) {
        self.raw(text.replace('\n', "\r\n").into_bytes());
    }

    fn raw(&self, bytes: impl Into<Bytes>) {
        // A client that has gone sees nothing, and the sign-in still ends as it would.
        let _gone = self.shows.send(OwnEvent::Output(bytes.into()));
    }

    /// Waits for `work`, or `None` once the person presses Ctrl-C or the client goes. What the person types meanwhile
    /// is dropped, as nothing asked for it.
    async fn until<T>(&mut self, work: impl Future<Output = T>) -> Option<T> {
        tokio::pin!(work);
        loop {
            tokio::select! {
                done = &mut work => return Some(done),
                () = self.stop.notified() => return None,
                typed = self.input.recv() => match typed {
                    Some(bytes) if bytes.contains(&CTRL_C) => return None,
                    Some(_) => {}
                    None => return None,
                },
            }
        }
    }

    /// Reads a line the person types, showing it as they type, or `None` once they press Ctrl-C or Ctrl-D or the
    /// client goes. The client's terminal passes keys on as they are pressed, so this does what a terminal would.
    async fn read_line(&mut self) -> Option<String> {
        let mut line = String::new();
        loop {
            let typed = tokio::select! {
                () = self.stop.notified() => return None,
                typed = self.input.recv() => typed?,
            };
            for &byte in &typed {
                match byte {
                    b'\r' | b'\n' => {
                        self.show("\n");
                        return Some(line);
                    }
                    CTRL_C | CTRL_D => {
                        self.show("\n");
                        return None;
                    }
                    0x7f | 0x08 => {
                        if line.pop().is_some() {
                            self.raw(&b"\x08 \x08"[..]);
                        }
                    }
                    b' '..=b'~' if line.len() < MAX_ANSWER => {
                        line.push(char::from(byte));
                        self.raw(vec![byte]);
                    }
                    _ => {}
                }
            }
        }
    }
}

/// What the client types, for the sign-in to read. It has no size to change.
struct Typed(mpsc::UnboundedSender<Bytes>);

impl ExecutionInput for Typed {
    fn write_input(&self, bytes: Bytes) -> LocalFuture<'_, Result<(), sandbox::Error>> {
        // A sign-in that has ended takes no more, which is no error of the client's.
        let _ended = self.0.send(bytes);
        Box::pin(std::future::ready(Ok(())))
    }

    fn close_input(&self) -> LocalFuture<'_, Result<(), sandbox::Error>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

impl TerminalControl for Typed {
    fn resize(&self, _size: TerminalSize) -> LocalFuture<'_, Result<(), sandbox::Error>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

/// Stops the sign-in, as when its client goes. A token already on its way to being kept is still kept.
struct Stop(Rc<Notify>);

impl ProgramProcess for Stop {
    fn terminate(&self) -> LocalFuture<'_, Result<(), Error>> {
        self.0.notify_one();
        Box::pin(std::future::ready(Ok(())))
    }

    fn kill(&self) -> LocalFuture<'_, Result<(), Error>> {
        self.terminate()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use std::cell::RefCell;

    use super::*;
    use crate::github::fake::{ok, serve, serve_in_order};

    const CODE: crate::github::fake::Answer = ok(r#"{"device_code":"DEVICE","user_code":"ABCD-1234",
        "verification_uri":"https://github.com/login/device","expires_in":900,"interval":0}"#);
    const TOKEN: crate::github::fake::Answer = ok(r#"{"access_token":"ghu_FAKE"}"#);
    const PENDING: crate::github::fake::Answer = ok(r#"{"error":"authorization_pending"}"#);
    const BOT: crate::github::fake::Answer =
        ok(r#"{"login":"digdir-bot","id":42,"name":"Digdir Bot","email":"bot@example.com"}"#);

    /// A device sign-in running against a fake GitHub, and the tokens its `keep` was given.
    struct Running {
        shows: mpsc::UnboundedReceiver<OwnEvent>,
        typed: mpsc::UnboundedSender<Bytes>,
        stop: Rc<Notify>,
        shown: String,
        kept: Rc<RefCell<Vec<String>>>,
        ended: tokio::task::JoinHandle<Ended>,
    }

    async fn start(flow: Vec<crate::github::fake::Answer>, user: Option<&str>) -> Running {
        let (github, _) = serve_in_order(flow).await;
        let (api, _) = serve(BOT).await;
        let endpoints = device::Endpoints { github, api };
        let (shows_to, shows) = mpsc::unbounded_channel();
        let (typed, input) = mpsc::unbounded_channel();
        let stop = Rc::new(Notify::new());
        let terminal = Terminal {
            shows: shows_to,
            input,
            stop: stop.clone(),
        };
        let kept = Rc::new(RefCell::new(Vec::new()));
        let keeping = kept.clone();
        let keep: KeepCredential = Box::new(move |token| {
            keeping.borrow_mut().push(token.to_string());
            Box::pin(std::future::ready(Ok(crate::sign_in::Kept::Account(
                crate::accounts::Login::Github(kept_login()),
            ))))
        });
        let target = Target {
            login: "digdir".into(),
            user: user.map(str::to_owned),
        };
        let ended =
            tokio::task::spawn_local(async move { run(terminal, &endpoints, "Iv23liFAKE", target, keep).await });
        Running {
            shows,
            typed,
            stop,
            shown: String::new(),
            kept,
            ended,
        }
    }

    /// What a fake keep says it kept.
    fn kept_login() -> crate::github::Login {
        crate::github::Login {
            account: crate::github::Account {
                name: "digdir".into(),
                identity: crate::github::Identity {
                    login: "digdir-bot".into(),
                    name: "Digdir Bot".into(),
                    email: "bot@example.com".into(),
                },
                kind: crate::github::TokenKind::AppUser,
                expires_at: None,
            },
            missing_scopes: Vec::new(),
        }
    }

    impl Running {
        /// Waits until the sign-in has shown `text`.
        async fn shows(&mut self, text: &str) {
            while !self.shown.contains(text) {
                match self.shows.recv().await.expect("the sign-in shows more") {
                    OwnEvent::Output(bytes) => self.shown.push_str(&String::from_utf8_lossy(&bytes)),
                    OwnEvent::Ended(_) => panic!("ended before showing {text:?}: {}", self.shown),
                }
            }
        }

        fn types(&self, text: &str) {
            self.typed.send(Bytes::copy_from_slice(text.as_bytes())).expect("typed");
        }

        async fn ended(self) -> (Ended, Vec<String>) {
            let ended = self.ended.await.expect("the sign-in ends");
            let kept = self.kept.borrow().clone();
            (ended, kept)
        }
    }

    #[tokio::test(flavor = "local")]
    async fn a_confirmed_token_is_kept_after_its_code_and_summary_are_shown() {
        let mut running = start(vec![CODE, PENDING, TOKEN], None).await;
        running
            .shows("Copy your one-time code: ABCD-1234\r\nThen enter it at https://github.com/login/device\r\n")
            .await;
        running
            .shows("Keep the token as the login digdir, for agents to act as digdir-bot? [y/N] ")
            .await;
        assert!(
            running
                .shown
                .contains("  Acts as:  digdir-bot (Digdir Bot <bot@example.com>)\r\n"),
            "{}",
            running.shown
        );
        running.types("y\r");

        let (ended, kept) = running.ended().await;
        assert!(matches!(ended, Ended::SignedIn(_)), "{ended:?}");
        assert_eq!(kept, ["ghu_FAKE"]);
    }

    #[tokio::test(flavor = "local")]
    async fn a_declined_token_is_not_kept() {
        let mut running = start(vec![CODE, TOKEN], None).await;
        running.shows("[y/N] ").await;
        running.types("nope\x7f\x7f\x7f\x7f\r");

        let (ended, kept) = running.ended().await;
        assert_eq!(ended, Ended::NotKept("the token was not kept".into()));
        assert_eq!(kept, Vec::<String>::new());
    }

    #[tokio::test(flavor = "local")]
    async fn with_a_user_the_token_goes_to_keep_without_asking() {
        let running = start(vec![CODE, TOKEN], Some("digdir-bot")).await;
        let (ended, kept) = running.ended().await;
        assert!(matches!(ended, Ended::SignedIn(_)), "{ended:?}");
        assert_eq!(kept, ["ghu_FAKE"]);
    }

    #[tokio::test(flavor = "local")]
    async fn ctrl_c_or_a_client_that_goes_stops_the_wait_for_approval() {
        let mut running = start(vec![CODE, PENDING], None).await;
        running.shows("Waiting for GitHub...").await;
        running.types("\x03");
        let (ended, _) = running.ended().await;
        assert_eq!(ended, Ended::Error("the sign-in was cancelled".into()));

        let mut running = start(vec![CODE, PENDING], None).await;
        running.shows("Waiting for GitHub...").await;
        running.stop.notify_one();
        let (ended, _) = running.ended().await;
        assert_eq!(ended, Ended::Error("the sign-in was cancelled".into()));
    }

    #[tokio::test(flavor = "local")]
    async fn ctrl_c_at_the_question_leaves_the_issued_token_unkept() {
        let mut running = start(vec![CODE, TOKEN], None).await;
        running.shows("[y/N] ").await;
        running.types("\x03");
        let (ended, kept) = running.ended().await;
        assert_eq!(
            ended,
            Ended::NotKept("the sign-in was cancelled before the token was kept".into())
        );
        assert_eq!(kept, Vec::<String>::new());
    }

    #[tokio::test(flavor = "local")]
    async fn a_refusal_from_github_ends_the_sign_in_with_its_reason() {
        let running = start(vec![ok(r#"{"error":"device_flow_disabled"}"#)], None).await;
        let (ended, _) = running.ended().await;
        let Ended::Error(message) = ended else {
            panic!("{ended:?}");
        };
        assert!(message.contains("Enable Device Flow"), "{message}");
    }
}
