//! Sign-ins without their programs on this machine. A short-lived agent, on an image with the
//! sign-in's program, runs it with its terminal relayed here, and its sign-in page opens in this
//! machine's browser. agentd keeps the credential it signs in to, so it never reaches this
//! machine's agentctl, and agents only ever see placeholders.

use std::{collections::BTreeSet, io::Write as _, time::Duration};

use agent::{
    Error,
    control_api::{AgentLease, Client, Ended},
    control_plane::WaitPolicy,
    sign_in::{Keep, Kept, SandboxSignIn, Shown},
};

use crate::CommandResult;

/// The most of what a sign-in shows that is kept to find its links in, ending with what it showed last.
const LINKS_SHOWN: usize = 64 * 1024;

/// How long a sign-in agent may take to start, which includes pulling its image the first time.
const START_TIMEOUT: Duration = Duration::from_mins(20);

/// A running sign-in agent. It is ephemeral, so agentd deletes it once this is dropped or the
/// process ends, however it ends.
struct SignInAgent<'a> {
    client: &'a Client,
    name: String,
    _lease: AgentLease,
}

impl<'a> SignInAgent<'a> {
    /// Runs the agent `sign_in` runs in, to sign in to `service`, and waits until commands run in
    /// it, as one line about getting the sign-in ready: the agent is how the sign-in runs, not what
    /// the person asked for.
    async fn start(client: &'a Client, service: &str, sign_in: &SandboxSignIn) -> crate::CommandResult<Self> {
        let wait = crate::progress::Wait::summarized(
            format!("Getting ready to sign in to {service}"),
            format!("Ready to sign in to {service}"),
        );
        let (ran, lease) = client.run_sign_in(sign_in.definition).await?;
        let name = ran.agent.metadata.name;
        crate::converge_shown(&wait, client, &name, START_TIMEOUT).await?;
        client.ensure_execution(&name, WaitPolicy::UntilConverged).await?;
        wait.ready();
        Ok(Self {
            client,
            name,
            _lease: lease,
        })
    }

    /// Runs the sign-in for `keep` with this terminal relayed to it, and returns what agentd kept.
    /// With `open_links`, each sign-in page it shows opens in this machine's browser.
    async fn run(&self, keep: Keep, sign_in: &SandboxSignIn, open_links: bool) -> Result<Kept, SignInFailure> {
        let failed = |error: Error| SignInFailure {
            error: Box::new(error),
            signed_in: false,
        };
        let terminal = self
            .client
            .sign_in(&self.name, keep, crate::terminal::size())
            .await
            .map_err(failed)?;
        // The program may show its credential, and its links are on its last lines.
        let mut output = Shown::new(LINKS_SHOWN);
        let mut opened = BTreeSet::new();
        let ended = crate::terminal::relay(terminal, async |bytes: &[u8]| {
            if open_links {
                output.push(bytes);
                open_new_links(sign_in, output.as_bytes(), &mut opened).await;
            }
        })
        .await
        .map_err(failed)?;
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
}

/// Opens each sign-in page `output` shows that is not in `opened` yet in this machine's browser.
async fn open_new_links(sign_in: &SandboxSignIn, output: &[u8], opened: &mut BTreeSet<String>) {
    for link in sign_in.links(output) {
        if !opened.insert(link.to_string()) {
            continue;
        }
        // Written among what the program draws, which it may draw over, but the person would
        // otherwise wait for a page that never opens.
        if let Err(error) = crate::launch::open_url(link.as_str()).await {
            let mut stdout = std::io::stdout();
            write!(
                stdout,
                "\r\n(The sign-in page did not open: {error}. Open the link in your browser.)\r\n"
            )
            .ok();
            stdout.flush().ok();
        }
    }
}

/// Why a sign-in kept nothing.
pub(crate) struct SignInFailure {
    pub(crate) error: Box<Error>,
    /// Whether the program had signed in, so that the service may have issued a credential that
    /// nobody holds.
    pub(crate) signed_in: bool,
}

/// Runs the sign-in for `keep` in a short-lived agent to sign in to `service`, with the person at
/// this terminal and its sign-in page opening in this machine's browser. The outer result says
/// whether the agent started, the inner one what agentd kept. The agent is deleted, with everything
/// signed in inside it, before this returns.
pub(crate) async fn sign_in(client: &Client, service: &str, keep: Keep) -> CommandResult<Result<Kept, SignInFailure>> {
    let sign_in = keep.sign_in()?;
    let agent = SignInAgent::start(client, service, &sign_in).await?;
    // Where a browser here would not reach the person, such as over SSH, they open the link. Saying
    // so now keeps it out of what the program draws.
    let blocked = crate::launch::launch_blocked(|name| std::env::var_os(name));
    match &blocked {
        None => println!("Its sign-in page opens in your browser."),
        Some(reason) => println!("No browser here would reach you: {reason}. Open the link it shows in a browser."),
    }
    Ok(agent.run(keep, &sign_in, blocked.is_none()).await)
}
