//! A GitHub App's [device flow], which signs a user in to the app given only its client ID.
//!
//! The flow is two plain HTTP calls with no client secret, so agentd makes them itself. The person approves the
//! sign-in in a browser at the address the flow shows, with the one-time code it shows.
//!
//! [device flow]: https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-a-user-access-token-for-a-github-app#using-the-device-flow-to-generate-a-user-access-token

use std::{fmt::Write as _, time::Duration};

use serde::Deserialize;
use tokio::time::Instant;
use zeroize::Zeroizing;

use super::TokenKind;
use crate::Error;

/// Where GitHub serves the device flow. It is GitHub's web host, not its API's.
pub const GITHUB: &str = "https://github.com";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// How much longer to wait between polls when GitHub asks to slow down without saying for how long.
const SLOW_DOWN: Duration = Duration::from_secs(5);

/// Where a device sign-in reaches GitHub: its web host for the flow, and its API to check the token.
#[derive(Clone, Debug)]
pub struct Endpoints {
    /// GitHub's web host, such as [`GITHUB`].
    pub github: String,
    /// GitHub's API.
    pub api: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            github: GITHUB.into(),
            api: super::inspect::API.into(),
        }
    }
}

impl Endpoints {
    /// Asks GitHub about `token`, as agentd does before keeping it as `name`, without keeping it.
    ///
    /// # Errors
    ///
    /// As [`super::check`]'s.
    pub async fn check(&self, token: &str, name: &str) -> Result<super::Login, Error> {
        super::check_at(&self.api, token, name).await
    }
}

/// A one-time code GitHub issued for a sign-in, and how to wait for its approval.
pub struct SignInCode {
    /// What the person enters at [`Self::verification_uri`].
    pub user_code: String,
    /// Where the person approves the sign-in.
    pub verification_uri: String,
    /// What the app polls with. Whoever holds it while the code is valid gets the token, so it is kept like one.
    device_code: Zeroizing<String>,
    interval: Duration,
    expires_at: Instant,
}

/// Asks GitHub at `github` for a one-time code to sign in to the app with the client ID `client_id`.
///
/// It asks for no scopes: an app's permissions limit its tokens instead.
///
/// # Errors
///
/// Returns an error when GitHub can't be reached or refuses, saying what to change. No error contains a response's
/// body.
pub async fn request_code(github: &str, client_id: &str) -> Result<SignInCode, Error> {
    let started = Instant::now();
    let (status, mut answer) = post(github, "/login/device/code", &[("client_id", client_id)])
        .await
        .map_err(|unanswered| Error::Invalid(unanswered.reason))?;
    if !status.is_success() || answer.error.is_some() {
        return Err(refusal(status, &answer, true));
    }
    let (Some(device_code), Some(user_code), Some(verification_uri), Some(expires_in)) = (
        answer.device_code.take(),
        answer.user_code.take(),
        answer.verification_uri.take(),
        answer.expires_in,
    ) else {
        return Err(Error::Invalid(
            "GitHub's answer to the request for a sign-in code lacked the code".into(),
        ));
    };
    Ok(SignInCode {
        user_code,
        verification_uri,
        device_code: Zeroizing::new(device_code),
        interval: Duration::from_secs(answer.interval.unwrap_or(5)),
        expires_at: started + Duration::from_secs(expires_in),
    })
}

/// Waits for the person to approve `code`, polling GitHub at `github` as often as it allows, and returns the token
/// the app's user gets. Dropping the future stops polling.
///
/// The answer's refresh token and expiry are dropped: GitHub reports the token's expiry when it is checked, and
/// nothing refreshes tokens yet.
///
/// A poll that gets no answer it can read, or a server error, is tried again at the next interval, as the person may
/// approve meanwhile and the code stays valid until it expires.
///
/// # Errors
///
/// Returns an error when the person denies the sign-in, GitHub refuses, the code expires, saying why the last poll
/// failed when it did, or the token is not a GitHub App user's. An error after which GitHub may have a token
/// outstanding says where to revoke it, since only this knows which app it would be from. No error contains a token or
/// a response's body.
pub async fn wait_for_token(github: &str, client_id: &str, code: &SignInCode) -> Result<Zeroizing<String>, Error> {
    let mut interval = code.interval;
    let mut failed: Option<String> = None;
    // Whether an answer since GitHub last said the sign-in was pending was lost, as it may have held the token.
    let mut lost = false;
    loop {
        tokio::time::sleep(interval).await;
        if Instant::now() >= code.expires_at {
            let error = failed.map_or_else(
                || Error::Invalid(EXPIRED.into()),
                |failed| Error::Invalid(format!("{EXPIRED}. The last try failed: {failed}")),
            );
            return Err(ended(error, lost));
        }
        let form = [
            ("client_id", client_id),
            ("device_code", code.device_code.as_str()),
            ("grant_type", DEVICE_GRANT),
        ];
        let (status, answer) = match post(github, "/login/oauth/access_token", &form).await {
            Ok(answered) => answered,
            Err(unanswered) => {
                lost |= unanswered.lost;
                failed = Some(unanswered.reason);
                continue;
            }
        };
        if status.is_server_error() {
            failed = Some(refusal(status, &answer, false).to_string());
            continue;
        }
        failed = None;
        if !status.is_success() {
            return Err(ended(refusal(status, &answer, false), lost));
        }
        match (answer.error.as_deref(), &answer.access_token) {
            (Some("authorization_pending"), _) => lost = false,
            (Some("slow_down"), _) => interval = slowed(interval, answer.interval),
            // Denied, so no lost answer held a token.
            (Some("access_denied"), _) => return Err(refusal(status, &answer, false)),
            (Some(_), _) => return Err(ended(refusal(status, &answer, false), lost)),
            (None, Some(token)) => return app_user(Zeroizing::new(token.clone())),
            (None, None) => {
                return Err(ended(
                    Error::Invalid("GitHub's answer had neither a token nor a reason".into()),
                    lost,
                ));
            }
        }
    }
}

/// Why the wait ended, adding that GitHub may have issued a token when an answer that may have held it was `lost`.
fn ended(error: Error, lost: bool) -> Error {
    if !lost {
        return error;
    }
    Error::Invalid(format!(
        "{error}. GitHub may have issued a token in an answer that was lost. It is stored nowhere, but would work on \
         GitHub until the account that approved it revokes the app at {}",
        TokenKind::AppUser.revoke_page()
    ))
}

/// `token`, unless it is not a GitHub App user's. OAuth apps have the device flow too, and their tokens reach all that
/// the user can, which is not what signing in to a GitHub App promises.
fn app_user(token: Zeroizing<String>) -> Result<Zeroizing<String>, Error> {
    let kind = TokenKind::of(&token);
    let what = match kind {
        Some(TokenKind::AppUser) => return Ok(token),
        Some(TokenKind::Oauth) => "that client ID is an OAuth app's, not a GitHub App's",
        _ => "GitHub issued a token that is not a GitHub App user's",
    };
    Err(Error::Invalid(format!(
        "{what}. The token is stored nowhere, but works on GitHub until the account that approved it revokes the app \
         at {}",
        kind.unwrap_or(TokenKind::AppUser).revoke_page()
    )))
}

/// How long to wait between polls after GitHub asked to slow down: the `interval` it said, or [`SLOW_DOWN`] longer.
fn slowed(interval: Duration, said: Option<u64>) -> Duration {
    said.map_or(interval + SLOW_DOWN, Duration::from_secs)
}

/// What GitHub answers on either call. It answers a refusal, and a sign-in not approved yet, with status 200 and an
/// `error`, as OAuth does. Dropping it zeroes the codes and the token it holds.
#[derive(Default, Deserialize)]
struct Answer {
    error: Option<String>,
    error_description: Option<String>,
    device_code: Option<String>,
    user_code: Option<String>,
    verification_uri: Option<String>,
    expires_in: Option<u64>,
    interval: Option<u64>,
    access_token: Option<String>,
}

impl Drop for Answer {
    fn drop(&mut self) {
        use zeroize::Zeroize as _;
        self.device_code.zeroize();
        self.access_token.zeroize();
    }
}

/// A request that got no answer that can be read.
struct Unanswered {
    /// Why, in words for the person signing in.
    reason: String,
    /// Whether GitHub may have answered, and the answer was lost on its way.
    lost: bool,
}

/// Posts `form` to `path` on `github` and reads GitHub's answer, in JSON as asked for, whatever its status: GitHub
/// answers a sign-in not approved yet with status 200 and an `error`.
async fn post(github: &str, path: &str, form: &[(&str, &str)]) -> Result<(reqwest::StatusCode, Answer), Unanswered> {
    let response = reqwest::Client::new()
        .post(format!("{github}{path}"))
        .timeout(REQUEST_TIMEOUT)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(
            reqwest::header::USER_AGENT,
            concat!("agentctl/", env!("CARGO_PKG_VERSION")),
        )
        .body(form_body(form))
        .send()
        .await
        .map_err(|error| Unanswered {
            lost: !error.is_connect(),
            reason: format!("could not reach GitHub to sign in: {}", error.without_url()),
        })?;
    let status = response.status();
    let body = response.bytes().await;
    if !status.is_success() {
        // The status says enough when the body doesn't.
        let answer = body.ok().and_then(|body| serde_json::from_slice(&body).ok());
        return Ok((status, answer.unwrap_or_default()));
    }
    let body = body.map_err(|error| Unanswered {
        reason: format!("GitHub's answer was cut off: {}", error.without_url()),
        lost: true,
    })?;
    // A whole body that isn't the JSON asked for, such as a proxy's page, is not GitHub's answer. It is not shown, as
    // it is not ours to trust.
    let answer = serde_json::from_slice(&body).map_err(|_| Unanswered {
        reason: "the answer was not GitHub's, such as a network's sign-in page".into(),
        lost: false,
    })?;
    Ok((status, answer))
}

/// `form` encoded as a form's body, with the encoding URLs' queries use. The body goes to reqwest, which holds the
/// bytes it sends however they are given, so they are not zeroed here either.
fn form_body(form: &[(&str, &str)]) -> String {
    reqwest::Url::parse_with_params("http://form", form)
        .map(|url| url.query().unwrap_or_default().to_owned())
        .unwrap_or_default()
}

/// What to say for GitHub's refusal, answered with `status` and `answer`. GitHub may refuse either call with what its
/// docs list for polling, so both are read alike. A `code_request` is the call for a one-time code, which GitHub
/// answers with 404 for an unknown client ID, whatever its body says.
fn refusal(status: reqwest::StatusCode, answer: &Answer, code_request: bool) -> Error {
    let message = match answer.error.as_deref() {
        Some("device_flow_disabled") => {
            "the app has Device Flow turned off. Turn on \"Enable Device Flow\" in the app's settings on GitHub".into()
        }
        Some("incorrect_client_credentials") => UNKNOWN_CLIENT.into(),
        Some("access_denied") => "the sign-in was denied on GitHub, so nothing was kept".into(),
        Some("expired_token") => EXPIRED.into(),
        _ if code_request && status == reqwest::StatusCode::NOT_FOUND => UNKNOWN_CLIENT.into(),
        error => {
            let mut message = format!("GitHub answered {status}");
            if let Some(error) = error {
                let _ = write!(message, ": {error}");
                if let Some(description) = &answer.error_description {
                    let _ = write!(message, " ({description})");
                }
            }
            message
        }
    };
    Error::Invalid(message)
}

const UNKNOWN_CLIENT: &str = "GitHub knows no app with that client ID. Check that it is the app's client ID, such as \
                              Iv23li..., and not its numeric app ID";

const EXPIRED: &str = "the sign-in code expired before it was approved. Run the command again";

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use crate::github::fake::{Answer as Canned, cut_off, ok, serve, serve_in_order};

    const CODE: Canned = ok(r#"{"device_code":"DEVICE","user_code":"ABCD-1234","verification_uri":
        "https://github.com/login/device","expires_in":900,"interval":0}"#);

    async fn code_and_wait(answers: Vec<Canned>) -> (Result<Zeroizing<String>, Error>, Vec<String>) {
        let (github, requests) = serve_in_order(answers).await;
        let result = match request_code(&github, "Iv23liFAKE").await {
            Ok(code) => wait_for_token(&github, "Iv23liFAKE", &code).await,
            Err(error) => Err(error),
        };
        let requests = requests.borrow().clone();
        (result, requests)
    }

    fn message(result: Result<Zeroizing<String>, Error>) -> String {
        match result {
            Ok(_) => panic!("signed in"),
            Err(error) => error.to_string(),
        }
    }

    #[tokio::test(flavor = "local")]
    async fn a_sign_in_waits_while_pending_slows_down_and_returns_the_approved_token() {
        let (token, requests) = code_and_wait(vec![
            CODE,
            ok(r#"{"error":"authorization_pending"}"#),
            Canned {
                status: "502 Bad Gateway",
                headers: "",
                body: "<html>try again</html>",
            },
            ok(r#"{"error":"slow_down","interval":0}"#),
            ok(r#"{"access_token":"ghu_FAKE","refresh_token":"ghr_FAKE","expires_in":28800}"#),
        ])
        .await;

        assert_eq!(token.expect("token").as_str(), "ghu_FAKE");
        assert_eq!(requests.len(), 5, "a server error is tried again");
        assert!(requests[0].starts_with("POST /login/device/code "), "{}", requests[0]);
        assert!(
            requests[0].ends_with("\r\n\r\nclient_id=Iv23liFAKE"),
            "no scope: {}",
            requests[0]
        );
        for request in &requests {
            assert!(request.contains("accept: application/json\r\n"), "{request}");
        }
        assert!(
            requests[4].starts_with("POST /login/oauth/access_token "),
            "{}",
            requests[4]
        );
        assert!(
            requests[4].ends_with(
                "client_id=Iv23liFAKE&device_code=DEVICE&grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code"
            ),
            "{}",
            requests[4]
        );
    }

    #[tokio::test(flavor = "local")]
    async fn an_answer_that_cannot_be_read_is_tried_again() {
        let (token, requests) = code_and_wait(vec![
            CODE,
            cut_off(r#"{"access_token":"ghu_F"#),
            ok("<html>sign in to this network</html>"),
            ok(r#"{"access_token":"ghu_FAKE"}"#),
        ])
        .await;
        assert_eq!(token.expect("token").as_str(), "ghu_FAKE");
        assert_eq!(requests.len(), 4);
    }

    #[tokio::test(flavor = "local")]
    async fn a_lost_answer_may_have_held_a_token_until_github_says_otherwise() {
        const LOST: Canned = cut_off(r#"{"access_token":"ghu_F"#);
        const USED: Canned = ok(r#"{"error":"incorrect_device_code"}"#);
        let may_exist = |message: &str| {
            assert!(!message.contains("ghu_F"), "{message}");
            message.contains("GitHub may have issued a token")
        };

        let used = message(code_and_wait(vec![CODE, LOST, USED]).await.0);
        assert!(may_exist(&used), "{used}");
        assert!(
            used.ends_with("https://github.com/settings/apps/authorizations"),
            "{used}"
        );
        for answers in [
            vec![CODE, USED],
            vec![CODE, LOST, ok(r#"{"error":"access_denied"}"#)],
            vec![CODE, LOST, ok(r#"{"error":"authorization_pending"}"#), USED],
            vec![CODE, ok("<html>sign in to this network</html>"), USED],
        ] {
            let message = message(code_and_wait(answers).await.0);
            assert!(!may_exist(&message), "{message}");
        }
    }

    #[test]
    fn slowing_down_takes_the_interval_github_says_or_waits_five_seconds_longer() {
        assert_eq!(slowed(Duration::from_secs(5), Some(12)), Duration::from_secs(12));
        assert_eq!(slowed(Duration::from_secs(5), None), Duration::from_secs(10));
    }

    #[tokio::test(flavor = "local")]
    async fn each_refusal_says_what_to_change_without_the_answer_body() {
        for (answers, expected) in [
            (
                vec![ok(r#"{"error":"device_flow_disabled"}"#)],
                "Turn on \"Enable Device Flow\"",
            ),
            (
                vec![Canned {
                    status: "404 Not Found",
                    headers: "",
                    body: "<html>not found</html>",
                }],
                "not its numeric app ID",
            ),
            (
                vec![Canned {
                    status: "404 Not Found",
                    headers: "",
                    body: r#"{"error":"Not Found"}"#,
                }],
                "not its numeric app ID",
            ),
            (
                vec![ok(r#"{"error":"incorrect_client_credentials"}"#)],
                "not its numeric app ID",
            ),
            (vec![CODE, ok(r#"{"error":"access_denied"}"#)], "denied"),
            (vec![CODE, ok(r#"{"error":"expired_token"}"#)], "expired"),
            (
                vec![
                    CODE,
                    ok(r#"{"error":"unsupported_grant_type","error_description":"Bad grant"}"#),
                ],
                "GitHub answered 200 OK: unsupported_grant_type (Bad grant)",
            ),
            (
                vec![Canned {
                    status: "500 Internal Server Error",
                    headers: "",
                    body: "<html>secret page</html>",
                }],
                "GitHub answered 500 Internal Server Error",
            ),
        ] {
            let message = message(code_and_wait(answers).await.0);
            assert!(message.contains(expected), "{message}");
            assert!(!message.contains("html"), "{message}");
        }
    }

    #[tokio::test(flavor = "local")]
    async fn a_code_that_expires_while_waiting_stops_the_wait() {
        let (github, requests) = serve(CODE).await;
        let mut code = request_code(&github, "Iv23liFAKE").await.expect("code");
        code.expires_at = Instant::now();

        let message = message(wait_for_token(&github, "Iv23liFAKE", &code).await);
        assert!(message.contains("expired"), "{message}");
        assert_eq!(requests.borrow().len(), 1, "no poll after expiry");
    }

    #[tokio::test(flavor = "local")]
    async fn a_github_that_keeps_failing_until_the_code_expires_says_so() {
        let (github, requests) = serve_in_order(vec![
            CODE,
            Canned {
                status: "503 Service Unavailable",
                headers: "",
                body: "<html>down</html>",
            },
        ])
        .await;
        let mut code = request_code(&github, "Iv23liFAKE").await.expect("code");
        code.expires_at = Instant::now() + Duration::from_millis(200);

        let message = message(wait_for_token(&github, "Iv23liFAKE", &code).await);
        assert!(
            message.ends_with(
                "expired before it was approved. Run the command again. The last try failed: GitHub answered 503 \
                 Service Unavailable"
            ),
            "{message}"
        );
        assert!(requests.borrow().len() > 2, "failures are tried again");
    }

    #[tokio::test(flavor = "local")]
    async fn an_unreachable_github_is_a_transport_error() {
        let message = request_code("http://127.0.0.1:1", "Iv23liFAKE")
            .await
            .err()
            .expect("unreachable")
            .to_string();
        assert!(message.starts_with("could not reach GitHub to sign in"), "{message}");
    }
}
