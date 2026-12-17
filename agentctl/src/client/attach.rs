//! Attaching to a session, and attaching again when agentd comes back after it stopped.

use std::{path::Path, time::Duration};

use sandbox::terminal::TerminalSize;

use crate::{
    Error,
    control_api::{Client, Ended, RemoteProgram},
    local::home::ControlPlaneHome,
    sessions::SessionName,
};

/// How long an attachment waits for agentd to come back after it stopped, such as for an upgrade, before it starts
/// agentd itself. An upgrade starts the new agentd itself, so starting one sooner would race it.
const REATTACH_WAIT: Duration = Duration::from_secs(30);

/// How long agentd may be away before the frontend is told, so that a quick restart goes unremarked.
const QUIET_WAIT: Duration = Duration::from_secs(1);

/// How often an attachment asks whether agentd is back.
const POLL: Duration = Duration::from_millis(250);

/// What a client shows a session's terminal in.
pub trait AttachFrontend {
    /// The size to attach at. Asked again for each attachment, since the frontend may have changed size meanwhile.
    fn size(&self) -> TerminalSize;

    /// Relays `program`, the session's terminal, to the frontend until agentd says it ended, and returns why.
    fn relay(&mut self, program: RemoteProgram) -> impl Future<Output = Result<Ended, Error>>;

    /// agentd stopped a moment ago and has not answered since. The attachment waits for it and attaches again.
    fn waiting_for_agentd(&mut self);
}

/// Attaches `frontend` to the session `name` of `agent` until the person detaches or the session ends.
///
/// When agentd stops meanwhile, as it does for an upgrade, it waits for agentd to come back, starts `daemon` when it
/// does not, and attaches again. tmux redraws the screen for the new attachment, so the person keeps the session.
///
/// # Errors
///
/// Returns an error when the session cannot be attached, ends with an error, or agentd does not come back.
pub async fn attach_session(
    home: &ControlPlaneHome,
    client: &Client,
    daemon: &Path,
    agent: &str,
    name: &SessionName,
    frontend: &mut impl AttachFrontend,
) -> Result<(), Error> {
    loop {
        let (_session, program) = client.attach_session(agent, name.clone(), frontend.size()).await?;
        match frontend.relay(program).await {
            Ok(Ended::Exited(0) | Ended::Detached) => return Ok(()),
            Ok(Ended::Exited(code)) => {
                return Err(Error::Session(format!(
                    "the session's terminal exited with code {code}"
                )));
            }
            Ok(ended) if ended.agentd_stopped() => {}
            Ok(Ended::Error(message)) => return Err(Error::Session(message)),
            Ok(Ended::SignedIn(_) | Ended::NotKept(_)) => return Err(Error::Session(super::AS_A_SIGN_IN.into())),
            // agentd went away without saying so, such as when it was killed.
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => {}
            Err(error) => return Err(error),
        }
        wait_for_agentd(home, client, daemon, frontend).await?;
    }
}

/// Waits for agentd to answer again, telling `frontend` when it takes more than a moment, and starts `daemon` when
/// agentd does not come back by itself.
async fn wait_for_agentd(
    home: &ControlPlaneHome,
    client: &Client,
    daemon: &Path,
    frontend: &mut impl AttachFrontend,
) -> Result<(), Error> {
    let started = tokio::time::Instant::now();
    let mut told = false;
    while started.elapsed() < REATTACH_WAIT {
        if let Ok(info) = client.health().await {
            return info.require_compatible();
        }
        if !told && started.elapsed() >= QUIET_WAIT {
            frontend.waiting_for_agentd();
            told = true;
        }
        tokio::time::sleep(POLL).await;
    }
    crate::local::daemon::ensure(home, client, daemon).await
}
