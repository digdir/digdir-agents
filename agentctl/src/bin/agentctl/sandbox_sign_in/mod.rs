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
/// its sign-in page opening in this machine's browser. The outer result says whether the agent started, the inner one
/// what agentd kept. The agent is deleted, with everything signed in inside it, before this returns.
pub(crate) async fn sign_in(client: &Client, service: &str, keep: Keep) -> CommandResult<Result<Kept, SignInFailure>> {
    let mut frontend = ThisTerminal {
        client,
        service,
        // Where a browser here would not reach the person, such as over SSH, they open the link.
        blocked: crate::launch::launch_blocked(|name| std::env::var_os(name)),
    };
    Ok(agent::client::sign_in(client, keep, &mut frontend).await?)
}

/// This process's terminal, as a frontend for a sign-in.
struct ThisTerminal<'a> {
    client: &'a Client,
    service: &'a str,
    /// Why a browser here would not reach the person, if it would not.
    blocked: Option<String>,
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
        match &self.blocked {
            None => println!("Its sign-in page opens in your browser."),
            Some(reason) => println!("No browser here would reach you: {reason}. Open the link it shows in a browser."),
        }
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
        let open_links = self.blocked.is_none();
        crate::terminal::relay(program, async |bytes: &[u8]| {
            if open_links {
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
