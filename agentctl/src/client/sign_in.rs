//! Sign-ins without their programs on the client's machine. A short-lived agent, on an image with the sign-in's
//! program, runs it in a terminal the client shows, and the client opens its sign-in pages. agentd keeps the
//! credential it signs in to, so it never reaches the client, and agents only ever see placeholders.

use std::{collections::BTreeSet, time::Duration};

use sandbox::terminal::TerminalSize;

use crate::{
    Error,
    control_api::{Client, Ended, RemoteProgram},
    control_plane::WaitPolicy,
    sign_in::{Keep, Kept, Shown},
};

/// The most of what a sign-in shows that is kept to find its links in, ending with what it showed last.
const LINKS_SHOWN: usize = 64 * 1024;

/// How long a sign-in agent may take to start, which includes pulling its image the first time.
const START_TIMEOUT: Duration = Duration::from_mins(20);

/// What a client shows a sign-in in.
pub trait SignInFrontend {
    /// Runs `ready`, which gets the sign-in's agent `agent` ready, and returns what it returns. The frontend may show
    /// the agent's progress meanwhile. The agent is how the sign-in runs, not what the person asked for.
    fn getting_ready(
        &mut self,
        agent: &str,
        ready: impl Future<Output = Result<(), Error>>,
    ) -> impl Future<Output = Result<(), Error>>;

    /// The size to open the sign-in's terminal at.
    fn size(&self) -> TerminalSize;

    /// Relays `program`, the sign-in's terminal, to the frontend until agentd says it ended, and returns why.
    ///
    /// `links` takes each piece of output once it is shown and returns the sign-in pages it showed that it had not
    /// shown before, for the frontend to open. A frontend that cannot open them, such as one whose browser would not
    /// reach the person, need not call it.
    fn relay(
        &mut self,
        program: RemoteProgram,
        links: impl FnMut(&[u8]) -> Vec<reqwest::Url>,
    ) -> impl Future<Output = Result<Ended, Error>>;
}

/// Why a sign-in kept nothing.
#[derive(Debug)]
pub struct SignInFailure {
    pub error: Box<Error>,
    /// Whether the program had signed in, so that the service may have issued a credential that nobody holds.
    pub signed_in: bool,
}

/// Runs the sign-in for `keep` in a short-lived agent, shown in `frontend`.
///
/// The outer result says whether the agent started, the inner one what agentd kept. Returning lets go of the agent,
/// and agentd then deletes it with everything signed in inside it. agentd does that on its own time, or when it next
/// starts if the deletion fails, so the agent may still exist for a while after this returns.
///
/// # Errors
///
/// Returns an error when `keep` has no sign-in, or its agent does not start within 20 minutes.
pub async fn sign_in(
    client: &Client,
    keep: Keep,
    frontend: &mut impl SignInFrontend,
) -> Result<Result<Kept, SignInFailure>, Error> {
    let sign_in = keep.sign_in()?;
    // The agent is ephemeral, so agentd deletes it once the lease is dropped or this process ends, however it ends.
    let (ran, _lease) = client.run_sign_in(sign_in.definition).await?;
    let name = ran.agent.metadata.name;
    // Only getting ready is timed, not what the frontend does around it, so an agent that becomes ready just in time
    // is not given up while the frontend shows its last progress.
    let ready = async {
        let converged = async {
            client.converge(&name).await?;
            client.ensure_execution(&name, WaitPolicy::UntilConverged).await
        };
        let Ok(converged) = tokio::time::timeout(START_TIMEOUT, converged).await else {
            let agent = client.get(&name).await.ok();
            return Err(Error::Invalid(super::ready_timeout(
                &name,
                agent.as_ref().and_then(|agent| agent.status.ready_condition()),
            )));
        };
        converged.map(|_| ())
    };
    frontend.getting_ready(&name, ready).await?;

    let program = match client.sign_in(&name, keep, frontend.size()).await {
        Ok(program) => program,
        Err(error) => return Ok(Err(failed(error))),
    };
    Ok(relay(program, frontend, |output| sign_in.links(output)).await)
}

/// Signs in to the GitHub App with the client ID `client_id` with its device flow, shown in `frontend`.
///
/// agentd runs the flow itself, so no agent gets ready first, and keeps the token as `keep`, a GitHub login. The outer
/// result says whether the sign-in started, the inner one what agentd kept.
///
/// # Errors
///
/// Returns an error when `keep` is not a GitHub login or agentd runs as many device sign-ins as it allows.
pub async fn device_sign_in(
    client: &Client,
    keep: Keep,
    client_id: &str,
    frontend: &mut impl SignInFrontend,
) -> Result<Result<Kept, SignInFailure>, Error> {
    let program = client.device_sign_in(keep, client_id, frontend.size()).await?;
    Ok(relay(program, frontend, |output| {
        crate::sign_in::links(output, |url, _hyperlinked| crate::github::is_device_page(url))
    })
    .await)
}

fn failed(error: Error) -> SignInFailure {
    SignInFailure {
        error: Box::new(error),
        signed_in: false,
    }
}

/// Relays a sign-in's `program` to `frontend`, opening the pages `links` finds in what it shows, and says what agentd
/// kept, or why it kept nothing.
async fn relay(
    program: RemoteProgram,
    frontend: &mut impl SignInFrontend,
    links: impl Fn(&[u8]) -> Vec<reqwest::Url>,
) -> Result<Kept, SignInFailure> {
    // The program may show its credential, and its links are on its last lines.
    let mut shown = Shown::new(LINKS_SHOWN);
    let mut found = BTreeSet::new();
    let opens = |bytes: &[u8]| {
        shown.push(bytes);
        links(shown.as_bytes())
            .into_iter()
            .filter(|link| found.insert(link.to_string()))
            .collect()
    };
    let ended = match frontend.relay(program, opens).await {
        Ok(ended) => ended,
        Err(error) => return Err(failed(error)),
    };
    match ended {
        Ended::SignedIn(kept) => Ok(kept),
        Ended::NotKept(reason) => Err(SignInFailure {
            error: Box::new(Error::Invalid(reason)),
            signed_in: true,
        }),
        Ended::Exited(code) => Err(failed(Error::Invalid(format!(
            "the sign-in ended without signing in (exit code {code})"
        )))),
        Ended::Detached => Err(failed(Error::Invalid("the sign-in ended without signing in".into()))),
        Ended::Error(message) => Err(failed(Error::Invalid(format!(
            "the sign-in ended without signing in: {message}"
        )))),
    }
}
