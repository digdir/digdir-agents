//! Relays this terminal to a terminal agentd serves, such as a session's or a sign-in's.
//!
//! Only what a client that owns a real terminal needs is here. What any client does when a stream ends, such as
//! attaching again after agentd stops, is in [`agent::client`], so other clients such as the GUI behave the same.

#[cfg(unix)]
mod unix;
#[cfg(any(windows, test))]
mod utf8;
#[cfg(any(windows, test))]
mod vt_input;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix::Input;
#[cfg(windows)]
use windows::Input;

use std::io::Write as _;

use agent::{
    Error,
    control_api::{Client, Ended, Output, ProgramInput, RemoteProgram},
    local::home::ControlPlaneHome,
    sandbox::TerminalSpec,
    sessions::SessionName,
};
use bytes::Bytes;
use sandbox::terminal::TerminalSize;
use tokio::io::AsyncWriteExt as _;

/// What this terminal does while it is relayed.
enum Local {
    /// Bytes typed or pasted.
    Input(Bytes),
    /// The terminal changed size.
    Resize(TerminalSize),
}

/// Attaches this terminal to the session `name` of `agent` until the person detaches or the session ends, attaching
/// again when agentd stops meanwhile, as [`agent::client::attach_session`] does.
///
/// # Errors
///
/// Returns an error when the session cannot be attached, ends with an error, or agentd does not come back.
pub(crate) async fn attach_session(
    home: &ControlPlaneHome,
    client: &Client,
    agent: &str,
    name: &SessionName,
) -> Result<(), Error> {
    let daemon = agent::local::daemon::beside(&std::env::current_exe()?);
    agent::client::attach_session(home, client, &daemon, agent, name, &mut ThisTerminal).await
}

/// This process's terminal, as a frontend for a session.
struct ThisTerminal;

impl agent::client::AttachFrontend for ThisTerminal {
    fn size(&self) -> TerminalSize {
        size()
    }

    async fn relay(&mut self, program: RemoteProgram) -> Result<Ended, Error> {
        relay(program, async |_| {}).await
    }

    fn waiting_for_agentd(&mut self) {
        eprintln!("agentd stopped. Attaching again once it is back.");
    }
}

/// Runs `command` in a terminal of its own in the agent `agent`'s sandbox, relayed to this one, and returns how it
/// ended.
///
/// # Errors
///
/// Returns an error when the command cannot start or the connection to agentd fails.
pub(crate) async fn run(client: &Client, agent: &str, command: Vec<String>) -> Result<Ended, Error> {
    let spec = TerminalSpec {
        command,
        ..TerminalSpec::default()
    };
    let terminal = client.open_terminal(agent, spec, size()).await?;
    relay(terminal, async |_| {}).await
}

/// This terminal's size, to start a relayed terminal with.
pub(crate) fn size() -> TerminalSize {
    crossterm::terminal::size()
        .ok()
        .and_then(|(columns, rows)| TerminalSize::new(rows, columns).ok())
        .unwrap_or(TerminalSize::DEFAULT)
}

/// Relays this terminal to `terminal` until agentd says it ended, and returns why. `on_output` sees each piece of
/// output after it is drawn.
///
/// The relay keeps drawing output while it sends input, since a program that is busy drawing may not take input
/// until its output is read. When this process ends, however it ends, its connection closes, and agentd detaches it.
///
/// # Errors
///
/// Returns an error when this is not an interactive terminal, or the connection to agentd fails.
pub(crate) async fn relay(terminal: RemoteProgram, mut on_output: impl AsyncFnMut(&[u8])) -> Result<Ended, Error> {
    // Dropped last, after raw mode, since on Windows it puts back the console's whole input mode as it found it.
    let mut local = Input::open()?;
    // Dropped after raw mode, whose last sequences it still interprets.
    #[cfg(windows)]
    let output_mode = windows::OutputMode::enable();
    let _raw = RawMode::enable()?;
    let (input, mut output) = terminal.split();
    // The input, while nothing is on its way to agentd.
    let mut idle = Some(input);
    let mut sending: Option<Sending> = None;
    // Written off the runtime's thread, so a terminal that is slow to draw holds up this relay and nothing else.
    let mut stdout = tokio::io::stdout();
    #[cfg(windows)]
    let mut console = output_mode.is_console().then(utf8::Utf8Output::default);
    let mut leaving = false;
    loop {
        tokio::select! {
            piece = output.next() => match piece? {
                // A terminal mixes standard error into its output, so agentd sends none apart.
                Output::Bytes(bytes) | Output::ErrorBytes(bytes) => {
                    #[cfg(windows)]
                    if let Some(console) = console.as_mut() {
                        stdout.write_all(console.decode(&bytes).as_bytes()).await?;
                    } else {
                        stdout.write_all(&bytes).await?;
                    }
                    #[cfg(not(windows))]
                    stdout.write_all(&bytes).await?;
                    stdout.flush().await?;
                    on_output(&bytes).await;
                }
                Output::Ended(ended) => {
                    #[cfg(windows)]
                    if let Some(rest) = console.as_mut().and_then(utf8::Utf8Output::finish) {
                        stdout.write_all(rest.to_string().as_bytes()).await?;
                        stdout.flush().await?;
                    }
                    return Ok(ended);
                }
            },
            (input, sent) = in_flight(&mut sending) => {
                sending = None;
                sent?;
                idle = Some(input);
            }
            event = local.next(), if !leaving && sending.is_none() => {
                let event = event?;
                let Some(mut input) = idle.take() else { continue };
                leaving = event.is_none();
                sending = Some(Box::pin(async move {
                    let sent = match event {
                        Some(Local::Input(bytes)) => input.input(bytes).await,
                        Some(Local::Resize(size)) => input.resize(size).await,
                        // This terminal's input ended, so nothing more can be typed.
                        None => input.detach().await,
                    };
                    (input, sent)
                }));
            }
        }
    }
}

/// Input on its way to agentd, which gives the input back once it is sent.
type Sending = std::pin::Pin<Box<dyn std::future::Future<Output = (ProgramInput, Result<(), Error>)>>>;

/// Completes with what `pending` completes with, and never when there is nothing pending.
async fn in_flight(pending: &mut Option<Sending>) -> (ProgramInput, Result<(), Error>) {
    match pending {
        Some(pending) => pending.await,
        None => std::future::pending().await,
    }
}

/// This terminal in raw mode, as the relayed program needs it, until dropped, which happens on a panic too.
struct RawMode;

impl RawMode {
    fn enable() -> std::io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        crossterm::terminal::disable_raw_mode().ok();
        // The program may have hidden the cursor or turned on modes this terminal keeps after it.
        print!("\x1b[?25h\x1b[?2004l\x1b[0m");
        std::io::stdout().flush().ok();
    }
}
