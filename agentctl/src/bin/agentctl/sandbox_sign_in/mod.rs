//! Sign-ins without their programs on this machine, as [`agent::client::sign_in`] runs them, with their terminal
//! relayed to this one and their sign-in pages opening in this machine's browser.

use std::io::Write as _;

use agent::{
    Error,
    client::{SignInFailure, SignInFrontend},
    control_api::{Client, Ended, RemoteProgram},
    sign_in::{Keep, Kept},
};
use sandbox::terminal::TerminalSize;

use crate::CommandResult;

/// Runs the sign-in for `keep` in a short-lived agent to sign in to `service`, with the person at this terminal and
/// its sign-in page opening in this machine's browser. The results are those of [`agent::client::sign_in`].
pub(crate) async fn sign_in(client: &Client, service: &str, keep: Keep) -> CommandResult<Result<Kept, SignInFailure>> {
    let mut frontend = ThisTerminal {
        client,
        service,
        // Where a browser here would not reach the person, such as over SSH, they open the link.
        blocked: crate::launch::launch_blocked(|name| std::env::var_os(name)),
        announced: false,
    };
    Ok(agent::client::sign_in(client, keep, &mut frontend).await?)
}

/// Signs in to the GitHub App with the client ID `client_id` with its device flow, which agentd runs, with the person
/// at this terminal and GitHub's device page opening in this machine's browser. The results are those of
/// [`agent::client::device_sign_in`].
pub(crate) async fn device_sign_in(
    client: &Client,
    login: &str,
    user: Option<&str>,
    client_id: &str,
) -> CommandResult<Result<Kept, SignInFailure>> {
    let mut frontend = ThisTerminal {
        client,
        service: "GitHub",
        blocked: crate::launch::launch_blocked(|name| std::env::var_os(name)),
        announced: false,
    };
    Ok(agent::client::device_sign_in(client, login, user, client_id, &mut frontend).await?)
}

/// This process's terminal, as a frontend for a sign-in.
struct ThisTerminal<'a> {
    client: &'a Client,
    service: &'a str,
    /// Why a browser here would not reach the person, if it would not.
    blocked: Option<String>,
    /// Whether the person has been told where the sign-in page opens.
    announced: bool,
}

impl ThisTerminal<'_> {
    /// Says where the sign-in page opens: in this machine's browser, or, where that would not reach the person, in a
    /// browser they open the link in. It ends its line as a terminal in raw mode needs.
    fn announce(&mut self) {
        let mut stdout = std::io::stdout();
        match &self.blocked {
            None => write!(stdout, "Its sign-in page opens in your browser.\r\n"),
            Some(reason) => write!(
                stdout,
                "No browser here would reach you: {reason}. Open the link it shows in a browser.\r\n"
            ),
        }
        .ok();
        stdout.flush().ok();
        self.announced = true;
    }
}

impl SignInFrontend for ThisTerminal<'_> {
    /// Shows getting the agent ready as one line, and then where the sign-in page opens, which keeps that out of what
    /// the program draws.
    async fn getting_ready(
        &mut self,
        agent: &str,
        ready: impl Future<Output = Result<(), Error>>,
    ) -> Result<(), Error> {
        let wait = crate::progress::Wait::summarized(
            format!("Getting ready to sign in to {}", self.service),
            format!("Ready to sign in to {}", self.service),
        );
        wait.until(self.client, agent, ready).await?;
        wait.ready();
        drop(wait);
        self.announce();
        Ok(())
    }

    fn size(&self) -> TerminalSize {
        crate::terminal::size()
    }

    async fn relay(
        &mut self,
        program: RemoteProgram,
        mut links: impl FnMut(&[u8]) -> Vec<reqwest::Url>,
    ) -> Result<Ended, Error> {
        crate::terminal::relay(program, async |bytes: &[u8]| {
            // A sign-in without an agent to get ready shows something only once the service has taken it.
            if !self.announced {
                self.announce();
            }
            if self.blocked.is_none() {
                for link in links(bytes) {
                    open(&link).await;
                }
            }
        })
        .await
    }
}

/// Opens the sign-in page `link` in this machine's browser.
async fn open(link: &reqwest::Url) {
    // Written among what the program draws, which it may draw over, but the person would otherwise wait for a page
    // that never opens.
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
