//! Who may use the server.
//!
//! A per-user socket is protected by its file permissions, but a TCP port on 127.0.0.1 is open to every local user
//! and to every web page the person visits. So the server only trusts a page that holds the secret, which each GUI
//! makes anew.
//!
//! The page gets the secret by trading a handoff for it, which the GUI puts in the fragment of the URL it opens, since
//! a browser never sends a fragment to a server. The browser gets that URL on its command line, which other users of
//! the machine may read, and the browser's own command line can show it for as long as the browser runs. So a handoff
//! works once, and only for a minute, and the secret itself is never on a command line. Another program of the same
//! person, such as a second `agent-gui`, asks the GUI for a handoff with the control token in the GUI's record, which
//! only that person can read, as `agent::gui::instance` describes. The update stops the GUI the same way.
//!
//! The page sends the secret in a header, never a cookie. Browsers keep cookies apart by host and not by port, so any
//! other server on 127.0.0.1 that the browser visits would receive a cookie. The page keeps the secret in its own
//! origin's session storage, which a page on another port cannot read, and the server answers no cross-origin
//! request, so such a page cannot read a response either. A browser cannot set headers on a WebSocket, so the page
//! trades the secret for a ticket that opens one terminal, once, within a few seconds.
//!
//! The other checks stop a foreign page from acting through the person's browser without the secret. Checking `Host`
//! defeats DNS rebinding, where a foreign name is pointed at 127.0.0.1 so that its pages count as this origin.
//! Checking `Origin` and `Sec-Fetch-Site` stops a foreign page from opening a terminal or changing anything.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use agent::gui::instance::{CONTROL_HANDOFF_PATH, CONTROL_HEADER, CONTROL_STOP_PATH};
use axum::http::{HeaderMap, Method, StatusCode, header};
use rand_core::{OsRng, RngCore as _};

/// The path a page opens a terminal's WebSocket at, with a ticket.
pub(crate) const TERMINAL_PATH: &str = "/api/v1/terminal";
/// How long a ticket opens a terminal for.
const TICKET_LIFETIME: Duration = Duration::from_secs(30);
/// The path a page trades a handoff for the secret at.
pub(crate) const HANDOFF_PATH: &str = "/api/v1/handoff";
/// How long a handoff the GUI opens the browser with works for. The browser takes it within seconds.
const HANDOFF_LIFETIME: Duration = Duration::from_mins(1);

/// What the server checks every request against.
pub(crate) struct Guard {
    secret: String,
    hosts: Vec<String>,
    origins: Vec<String>,
    tickets: Mutex<HashMap<String, Ticket>>,
    handoffs: Mutex<HashMap<String, Instant>>,
    /// The token in the GUI's record, which another program sends to the control paths.
    control: String,
}

impl std::fmt::Debug for Guard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Guard").finish_non_exhaustive()
    }
}

/// What a ticket opens.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Terminal {
    pub(crate) agent: String,
    pub(crate) session: String,
}

#[derive(Debug)]
struct Ticket {
    terminal: Terminal,
    expires: Instant,
}

/// Why a request was turned away.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Refusal {
    /// The request came from somewhere it may not, whoever sent it.
    Forbidden(&'static str),
    /// The request did not carry the secret.
    Unauthorized,
}

impl Refusal {
    pub(crate) const fn status(self) -> StatusCode {
        match self {
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
        }
    }

    pub(crate) const fn reason(self) -> &'static str {
        match self {
            Self::Forbidden(reason) => reason,
            Self::Unauthorized => "open agentctl from its tray icon",
        }
    }
}

impl Guard {
    /// A guard with a new secret for a server on `port`, which accepts `control` from another program on the control
    /// paths. `dev_origin` is also trusted, for a development server that proxies the API.
    pub(crate) fn new(port: u16, dev_origin: Option<&str>, control: String) -> Self {
        let hosts = vec![format!("127.0.0.1:{port}"), format!("localhost:{port}")];
        let mut origins: Vec<String> = hosts.iter().map(|host| format!("http://{host}")).collect();
        origins.extend(dev_origin.map(|origin| origin.trim_end_matches('/').to_owned()));
        Self {
            secret: secret(),
            hosts,
            origins,
            tickets: Mutex::default(),
            handoffs: Mutex::default(),
            control,
        }
    }

    /// A handoff that opens the page once, within [`HANDOFF_LIFETIME`].
    pub(crate) fn handoff(&self) -> String {
        let handoff = secret();
        let now = Instant::now();
        let mut handoffs = self.handoffs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        handoffs.retain(|_, expires| *expires > now);
        handoffs.insert(handoff.clone(), now + HANDOFF_LIFETIME);
        handoff
    }

    /// The secret, for a page that brings a handoff this guard made that has not been used or expired.
    pub(crate) fn redeem_handoff(&self, handoff: &str) -> Option<&str> {
        let expires = self
            .handoffs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(handoff)?;
        (expires > Instant::now()).then_some(self.secret.as_str())
    }

    /// The secret the page sends.
    #[cfg(test)]
    pub(crate) fn secret(&self) -> &str {
        &self.secret
    }

    /// The Content Security Policy of every response. Scripts and connections reach only this server. Styles may
    /// also be inline, because xterm.js writes the terminal's cell sizes into `<style>` elements it creates and offers
    /// no nonce for them. An injected style can restyle the page but not run code.
    pub(crate) fn content_security_policy(&self) -> String {
        let sockets = self
            .hosts
            .iter()
            .map(|host| format!("ws://{host}"))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; \
             font-src 'self'; connect-src 'self' {sockets}; base-uri 'none'; form-action 'none'; \
             frame-ancestors 'none'"
        )
    }

    /// Checks a request before any handler sees it.
    ///
    /// # Errors
    ///
    /// Returns why the request is refused.
    pub(crate) fn check(&self, method: &Method, path: &str, headers: &HeaderMap) -> Result<(), Refusal> {
        let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
        if !header("host").is_some_and(|host| self.hosts.iter().any(|allowed| allowed == host)) {
            return Err(Refusal::Forbidden("unexpected Host"));
        }
        if path == CONTROL_HANDOFF_PATH || path == CONTROL_STOP_PATH {
            return self.check_control(method, headers);
        }
        let api = path.starts_with("/api/");
        match header("sec-fetch-site") {
            Some("cross-site") => return Err(Refusal::Forbidden("cross-site request")),
            Some("same-site") if api => return Err(Refusal::Forbidden("request from another local origin")),
            _ => {}
        }
        let upgrade = header("upgrade").is_some_and(|upgrade| upgrade.eq_ignore_ascii_case("websocket"));
        let reads = matches!(*method, Method::GET | Method::HEAD);
        if (upgrade || !reads)
            && !header("origin").is_some_and(|origin| self.origins.iter().any(|allowed| allowed == origin))
        {
            return Err(Refusal::Forbidden("unexpected Origin"));
        }
        // A WebSocket carries a ticket instead, and a page that does not have the secret yet brings a handoff, which
        // their handlers redeem.
        let redeems = (upgrade && path == TERMINAL_PATH) || (*method == Method::POST && path == HANDOFF_PATH);
        if api && !redeems && !self.has_secret(headers) {
            return Err(Refusal::Unauthorized);
        }
        Ok(())
    }

    /// Checks a request from another program to a control path. A browser sends `Origin` or `Sec-Fetch-Site` with a
    /// request a page makes, and only a program that can read the GUI's record has the token.
    fn check_control(&self, method: &Method, headers: &HeaderMap) -> Result<(), Refusal> {
        if headers.contains_key(header::ORIGIN) || headers.contains_key("sec-fetch-site") {
            return Err(Refusal::Forbidden("a page cannot use the control paths"));
        }
        if *method != Method::POST {
            return Err(Refusal::Forbidden("the control paths take POST"));
        }
        let given = headers.get(CONTROL_HEADER).and_then(|value| value.to_str().ok());
        if !given.is_some_and(|given| same(given, &self.control)) {
            return Err(Refusal::Unauthorized);
        }
        Ok(())
    }

    fn has_secret(&self, headers: &HeaderMap) -> bool {
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .is_some_and(|given| same(given, &self.secret))
    }

    /// A ticket that opens `terminal` once, within [`TICKET_LIFETIME`].
    pub(crate) fn issue(&self, terminal: Terminal) -> String {
        let ticket = secret();
        let now = Instant::now();
        let mut tickets = self.tickets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        tickets.retain(|_, ticket| ticket.expires > now);
        tickets.insert(
            ticket.clone(),
            Ticket {
                terminal,
                expires: now + TICKET_LIFETIME,
            },
        );
        ticket
    }

    /// The terminal `ticket` opens, if it is one this guard issued that has not been used or expired.
    pub(crate) fn redeem(&self, ticket: &str) -> Option<Terminal> {
        let found = self
            .tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(ticket)?;
        (found.expires > Instant::now()).then_some(found.terminal)
    }
}

/// 256 random bits, as hex.
pub(crate) fn secret() -> String {
    let mut bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut bytes);
    common::hex::encode(&bytes)
}

/// Compares in time that does not depend on where two equally long secrets differ.
fn same(given: &str, secret: &str) -> bool {
    given.len() == secret.len()
        && given
            .bytes()
            .zip(secret.bytes())
            .fold(0, |difference, (left, right)| difference | (left ^ right))
            == 0
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use axum::http::HeaderValue;

    use super::*;

    const PORT: u16 = 4321;

    fn guard() -> Guard {
        Guard::new(PORT, Some("http://localhost:5173/"), "token".into())
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, HeaderValue::from_str(value).expect("header"));
        }
        headers
    }

    fn bearer(guard: &Guard) -> String {
        format!("Bearer {}", guard.secret())
    }

    #[test]
    fn a_page_of_this_origin_with_the_secret_may_act() {
        let guard = guard();
        let request = headers(&[
            ("host", "127.0.0.1:4321"),
            ("origin", "http://127.0.0.1:4321"),
            ("sec-fetch-site", "same-origin"),
            ("authorization", &bearer(&guard)),
        ]);
        assert_eq!(guard.check(&Method::POST, "/api/v1/agents/a/start", &request), Ok(()));
    }

    #[test]
    fn the_api_needs_the_secret_and_the_page_does_not() {
        let guard = guard();
        let request = headers(&[("host", "localhost:4321"), ("origin", "http://localhost:4321")]);
        assert_eq!(
            guard.check(&Method::GET, "/api/v1/events", &request),
            Err(Refusal::Unauthorized)
        );
        assert_eq!(guard.check(&Method::GET, "/", &request), Ok(()));
        // Named by what is wrong with each, so a failure prints no secret.
        for (wrong, value) in [
            ("another secret", "Bearer 00".to_owned()),
            ("no scheme", guard.secret().to_owned()),
            ("the Basic scheme", format!("Basic {}", guard.secret())),
        ] {
            let request = headers(&[("host", "localhost:4321"), ("authorization", &value)]);
            assert_eq!(
                guard.check(&Method::GET, "/api/v1/events", &request),
                Err(Refusal::Unauthorized),
                "{wrong}"
            );
        }
    }

    #[test]
    fn a_cookie_does_not_stand_in_for_the_secret() {
        let guard = guard();
        let request = headers(&[
            ("host", "127.0.0.1:4321"),
            ("cookie", &format!("secret={0}; token={0}", guard.secret())),
        ]);
        assert_eq!(
            guard.check(&Method::GET, "/api/v1/events", &request),
            Err(Refusal::Unauthorized)
        );
    }

    #[test]
    fn a_rebound_name_is_refused() {
        let guard = guard();
        for host in ["evil.example:4321", "127.0.0.1:1", "localhost"] {
            let request = headers(&[("host", host), ("authorization", &bearer(&guard))]);
            assert_eq!(
                guard.check(&Method::GET, "/", &request),
                Err(Refusal::Forbidden("unexpected Host")),
                "{host}"
            );
        }
        assert!(guard.check(&Method::GET, "/", &HeaderMap::new()).is_err());
    }

    #[test]
    fn a_foreign_origin_cannot_act_or_open_a_terminal() {
        let guard = guard();
        let secret = bearer(&guard);
        for origin in [
            None,
            Some("http://localhost:9999"),
            Some("http://127.0.0.1:9999"),
            Some("null"),
        ] {
            let mut pairs = vec![("host", "127.0.0.1:4321"), ("authorization", secret.as_str())];
            pairs.extend(origin.map(|origin| ("origin", origin)));
            let post = headers(&pairs);
            assert!(
                guard.check(&Method::DELETE, "/api/v1/agents/a", &post).is_err(),
                "{origin:?}"
            );
            pairs.push(("upgrade", "websocket"));
            let upgrade = headers(&pairs);
            assert!(
                guard.check(&Method::GET, TERMINAL_PATH, &upgrade).is_err(),
                "{origin:?}"
            );
        }
        let dev = headers(&[
            ("host", "127.0.0.1:4321"),
            ("origin", "http://localhost:5173"),
            ("authorization", &secret),
        ]);
        assert_eq!(guard.check(&Method::POST, "/api/v1/agents/a/stop", &dev), Ok(()));
    }

    #[test]
    fn a_terminal_opens_with_a_ticket_from_this_origin() {
        let guard = guard();
        let upgrade = headers(&[
            ("host", "127.0.0.1:4321"),
            ("origin", "http://127.0.0.1:4321"),
            ("upgrade", "websocket"),
        ]);
        assert_eq!(guard.check(&Method::GET, TERMINAL_PATH, &upgrade), Ok(()));
        let plain = headers(&[("host", "127.0.0.1:4321"), ("origin", "http://127.0.0.1:4321")]);
        assert_eq!(
            guard.check(&Method::GET, TERMINAL_PATH, &plain),
            Err(Refusal::Unauthorized),
            "only the upgrade goes without the secret"
        );
    }

    #[test]
    fn requests_from_other_sites_are_refused() {
        let guard = guard();
        let secret = bearer(&guard);
        let cross = headers(&[
            ("host", "127.0.0.1:4321"),
            ("sec-fetch-site", "cross-site"),
            ("authorization", &secret),
        ]);
        assert!(guard.check(&Method::GET, "/", &cross).is_err());
        let same_site = headers(&[
            ("host", "127.0.0.1:4321"),
            ("sec-fetch-site", "same-site"),
            ("authorization", &secret),
        ]);
        assert!(guard.check(&Method::GET, "/api/v1/events", &same_site).is_err());
    }

    #[test]
    fn a_ticket_opens_one_terminal_once() {
        let guard = guard();
        let terminal = Terminal {
            agent: "worker".into(),
            session: "main".into(),
        };
        let ticket = guard.issue(terminal.clone());
        assert_eq!(ticket.len(), 64);
        assert_eq!(guard.redeem("not-a-ticket"), None);
        assert_eq!(guard.redeem(&ticket), Some(terminal));
        assert_eq!(guard.redeem(&ticket), None, "a ticket is used up");
    }

    #[test]
    fn a_handoff_opens_the_page_once() {
        let guard = guard();
        let handoff = guard.handoff();
        assert_eq!(guard.redeem_handoff("not-a-handoff"), None);
        assert_eq!(guard.redeem_handoff(&handoff), Some(guard.secret()));
        assert_eq!(guard.redeem_handoff(&handoff), None, "a handoff is used up");
        assert_ne!(handoff, guard.secret(), "the secret is never on a command line");
    }

    #[test]
    fn only_a_program_with_the_token_reaches_the_control_paths() {
        let guard = guard();
        for path in [CONTROL_HANDOFF_PATH, CONTROL_STOP_PATH] {
            let program = headers(&[("host", "127.0.0.1:4321"), (CONTROL_HEADER, "token")]);
            assert_eq!(guard.check(&Method::POST, path, &program), Ok(()), "{path}");
            let wrong = headers(&[("host", "127.0.0.1:4321"), (CONTROL_HEADER, "another")]);
            assert_eq!(
                guard.check(&Method::POST, path, &wrong),
                Err(Refusal::Unauthorized),
                "{path}"
            );
            let none = headers(&[("host", "127.0.0.1:4321")]);
            assert_eq!(
                guard.check(&Method::POST, path, &none),
                Err(Refusal::Unauthorized),
                "{path}"
            );
            // Even with the token, as a page that somehow had it would send it, and even with the page's secret.
            for browser in [("origin", "http://127.0.0.1:4321"), ("sec-fetch-site", "same-origin")] {
                let page = headers(&[
                    ("host", "127.0.0.1:4321"),
                    (CONTROL_HEADER, "token"),
                    ("authorization", &bearer(&guard)),
                    browser,
                ]);
                assert!(guard.check(&Method::POST, path, &page).is_err(), "{path} {browser:?}");
            }
            let rebound = headers(&[("host", "evil.example:4321"), (CONTROL_HEADER, "token")]);
            assert!(guard.check(&Method::POST, path, &rebound).is_err(), "{path}");
            assert!(guard.check(&Method::GET, path, &program).is_err(), "{path}");
        }
    }

    #[test]
    fn each_guard_has_a_secret_of_its_own() {
        assert_ne!(guard().secret(), guard().secret());
    }

    #[test]
    fn a_page_without_the_secret_may_only_redeem_a_handoff() {
        let guard = guard();
        let request = headers(&[("host", "127.0.0.1:4321"), ("origin", "http://127.0.0.1:4321")]);
        assert_eq!(guard.check(&Method::POST, HANDOFF_PATH, &request), Ok(()));
        assert_eq!(
            guard.check(&Method::GET, HANDOFF_PATH, &request),
            Err(Refusal::Unauthorized)
        );
        let foreign = headers(&[("host", "127.0.0.1:4321"), ("origin", "http://127.0.0.1:9999")]);
        assert!(guard.check(&Method::POST, HANDOFF_PATH, &foreign).is_err());
    }

    #[test]
    fn secrets_are_compared_whole() {
        let secret = secret();
        assert!(same(&secret, &secret));
        assert!(!same(&secret[1..], &secret));
        assert!(!same("", &secret));
        assert_eq!(secret.len(), 64);
    }
}
