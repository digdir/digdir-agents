//! What a graphical client of agentd needs, independent of how it draws.
//!
//! The Control API client, port forwards and relayed terminals are not `Send`, so one thread owns them on a runtime of
//! its own. A frontend holds a [`CoreHandle`], which is `Send` and `Clone`, so it works from any thread, such as an
//! HTTP server's handlers or a tray's event loop. It reads agents and sessions from [`CoreHandle::resources`] and acts
//! through the handle's methods.

pub mod autostart;
pub mod instance;

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    rc::Rc,
    time::Duration,
};

use bytes::Bytes;
use sandbox::terminal::TerminalSize;
use tokio::sync::{mpsc, oneshot, watch};

use crate::{
    Harness, RunState,
    control_api::{Client, Ended, Output, RemoteProgram},
    control_plane::WaitPolicy,
    forward::{ForwardSpec, PortForward},
    launch::{Editor, Launch},
    local::home::ControlPlaneHome,
    resources::Resources,
    sandbox::Assignment,
    sessions::{Session, SessionName, SessionRequest},
};

/// How long the core waits before asking agentd again after it could not be reached.
const RECONNECT_INTERVAL: Duration = Duration::from_secs(1);
/// How many terminal messages may wait in either direction before the sender waits.
const TERMINAL_BUFFER: usize = 256;
/// How long OpenSSH may take to resolve an alias. `Match exec` in the person's configuration runs commands of theirs,
/// which must not hold an open forever.
const SSH_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// How many of a pass's output lines an agent's log shows.
const LOG_LINES: usize = 200;

/// The outcome of a command, with agentd's message on failure, as a person should read it.
pub type Outcome<T> = Result<T, String>;

/// Where the core finds agentd and the programs beside it.
#[derive(Clone, Debug)]
pub struct Options {
    /// The control-plane home.
    pub home: ControlPlaneHome,
    /// The `agentd` to start when none answers.
    pub daemon: PathBuf,
    /// The `agentctl` that a terminal window opened from the GUI runs.
    pub agentctl: PathBuf,
}

impl Options {
    /// The programs in `directory`, where a release keeps them side by side.
    #[must_use]
    pub fn in_directory(directory: &Path, home: ControlPlaneHome) -> Self {
        let program = |name: &str| directory.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        Self {
            home,
            daemon: program("agentd"),
            agentctl: program("agentctl"),
        }
    }
}

/// What the core last heard from agentd about agents and sessions.
#[derive(Clone, Debug)]
pub enum Snapshot {
    /// The core has not reached agentd yet.
    Connecting,
    /// agentd's current agents and sessions.
    Current(Box<Resources>),
    /// agentd could not be reached, and why. The core keeps trying.
    Unavailable(String),
}

/// A port forward the core holds open.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Forward {
    /// The agent whose sandbox it reaches.
    pub agent: String,
    /// What it forwards to, such as the agent's desktop.
    pub label: String,
    /// The address that opens it on this machine.
    pub url: String,
}

/// What a frontend can do to an agent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentAction {
    /// Boots a stopped agent. With `allow_low_disk`, also while the host disk is below agentd's threshold.
    Start {
        /// Start even though the host disk is low.
        allow_low_disk: bool,
    },
    /// Stops the agent once its sessions are idle, keeping its disk.
    Stop,
    /// Stops and starts the agent.
    Restart,
    /// Deletes the agent and its disk.
    Delete,
}

/// An application on this machine that opens an agent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum View {
    /// An editor, connected over SSH.
    Editor(Editor),
    /// The agent's desktop, forwarded to this machine and opened in the browser, or in a VNC client when the image
    /// serves no browser viewer.
    Desktop,
    /// A shell in the agent, in a window of the OS's terminal.
    Terminal,
}

/// Why opening a view failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OpenError {
    /// The person's OpenSSH configuration does not reach agents yet, which an editor needs. `agentctl ssh-config
    /// install` sets it up.
    SshNotSetUp,
    /// Anything else, as a person should read it.
    Failed(String),
}

impl From<String> for OpenError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// What a session's terminal sends to the frontend.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalOutput {
    /// Bytes for the terminal emulator to draw.
    Bytes(Bytes),
    /// The terminal ended, and why. Nothing follows.
    Ended(Ended),
}

/// What the frontend sends to a session's terminal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalInput {
    /// Keys and pasted text, as the terminal emulator encodes them.
    Bytes(Bytes),
    /// The emulator's new size.
    Resize(TerminalSize),
}

/// A frontend's ends of a session's terminal. Dropping `input` detaches, and the session keeps running.
#[derive(Debug)]
pub struct TerminalHandle {
    /// The session as it was when the terminal opened.
    pub session: Session,
    /// What the terminal shows.
    pub output: mpsc::Receiver<TerminalOutput>,
    /// What the frontend types and how big it is.
    pub input: mpsc::Sender<TerminalInput>,
}

/// An agent's log: why it is not ready, and the output of its latest pass.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Log {
    /// What the Ready condition says while the agent is not ready.
    pub problem: Option<String>,
    /// How the latest pass failed, when it did.
    pub failure: Option<String>,
    /// The latest pass's output lines, oldest first.
    pub output: Vec<String>,
}

/// A frontend's handle on the core.
#[derive(Clone, Debug)]
pub struct CoreHandle {
    commands: mpsc::UnboundedSender<Command>,
    resources: watch::Receiver<Snapshot>,
    forwards: watch::Receiver<Vec<Forward>>,
}

/// Starts the core's thread, which starts agentd unless one from this build answers.
///
/// # Errors
///
/// Returns an error when the thread cannot start. Failing to reach agentd is not an error here: it shows in
/// [`CoreHandle::resources`].
pub fn start(options: Options) -> Outcome<CoreHandle> {
    let (commands, receiver) = mpsc::unbounded_channel();
    let (publish, resources) = watch::channel(Snapshot::Connecting);
    let (publish_forwards, forwards) = watch::channel(Vec::new());
    #[allow(
        clippy::disallowed_methods,
        reason = "the thread runs the core for as long as the process does, not blocking work for a caller to wait on"
    )]
    std::thread::Builder::new()
        .name("agentd-client".into())
        .spawn(move || match tokio::runtime::LocalRuntime::new() {
            Ok(runtime) => runtime.block_on(run(options, receiver, publish, publish_forwards)),
            Err(error) => {
                publish.send_replace(Snapshot::Unavailable(format!("could not start: {error}")));
            }
        })
        .map_err(|error| format!("could not start the agentd client: {error}"))?;
    Ok(CoreHandle {
        commands,
        resources,
        forwards,
    })
}

impl CoreHandle {
    /// agentd's agents and sessions, which change whenever agentd's do.
    #[must_use]
    pub fn resources(&self) -> watch::Receiver<Snapshot> {
        self.resources.clone()
    }

    /// The port forwards the core holds open.
    #[must_use]
    pub fn forwards(&self) -> watch::Receiver<Vec<Forward>> {
        self.forwards.clone()
    }

    /// Starts, stops, restarts or deletes the agent `name`.
    ///
    /// # Errors
    ///
    /// Returns agentd's reason when it refuses, or why it could not be reached.
    pub async fn agent(&self, name: &str, action: AgentAction) -> Outcome<()> {
        let name = name.to_owned();
        self.ask(|reply| Command::Agent { name, action, reply }).await
    }

    /// Creates the session `name` on `agent`, with the agent's default harness unless `harness` names one and with
    /// `prompt` as its first message, and returns once it runs.
    ///
    /// # Errors
    ///
    /// Returns agentd's reason when the session cannot be created.
    pub async fn create_session(
        &self,
        agent: &str,
        name: &str,
        harness: Option<Harness>,
        prompt: Option<String>,
    ) -> Outcome<()> {
        let agent = agent.to_owned();
        let name = session_name(name)?;
        let request = SessionRequest {
            harness,
            initial_prompt: prompt,
            ..SessionRequest::default()
        };
        self.ask(|reply| Command::CreateSession {
            agent,
            name,
            request,
            reply,
        })
        .await
    }

    /// Deletes the session `name` on `agent`.
    ///
    /// # Errors
    ///
    /// Returns agentd's reason when the session cannot be deleted.
    pub async fn delete_session(&self, agent: &str, name: &str) -> Outcome<()> {
        let agent = agent.to_owned();
        let name = session_name(name)?;
        self.ask(|reply| Command::DeleteSession { agent, name, reply }).await
    }

    /// Archives the session `name` on `agent`, or brings it back.
    ///
    /// # Errors
    ///
    /// Returns agentd's reason when it refuses.
    pub async fn set_session_archived(&self, agent: &str, name: &str, archived: bool) -> Outcome<()> {
        let agent = agent.to_owned();
        let name = session_name(name)?;
        self.ask(|reply| Command::ArchiveSession {
            agent,
            name,
            archived,
            reply,
        })
        .await
    }

    /// Opens the session `name` on `agent` in a new window of the OS's terminal, running `agentctl attach`.
    ///
    /// # Errors
    ///
    /// Returns why no terminal application could be started.
    pub async fn open_in_terminal(&self, agent: &str, name: &str) -> Outcome<()> {
        let agent = agent.to_owned();
        let name = session_name(name)?;
        self.ask(|reply| Command::OpenInTerminal { agent, name, reply }).await
    }

    /// Opens `agent` in `view`, once the agent is ready, and returns what was opened, as a person should read it.
    ///
    /// # Errors
    ///
    /// Returns why the view could not be opened.
    pub async fn open(&self, agent: &str, view: View) -> Result<String, OpenError> {
        let agent = agent.to_owned();
        let (reply, answer) = oneshot::channel();
        self.commands
            .send(Command::Open { agent, view, reply })
            .map_err(|_| OpenError::Failed(STOPPED.to_owned()))?;
        answer.await.map_err(|_| OpenError::Failed(STOPPED.to_owned()))?
    }

    /// Opens the session `name` on `agent` in a terminal the frontend draws, at `size` to begin with.
    ///
    /// # Errors
    ///
    /// Returns why the terminal could not be opened, such as when the session is archived or its agent is stopped.
    pub async fn open_terminal(&self, agent: &str, name: &str, size: TerminalSize) -> Outcome<TerminalHandle> {
        let agent = agent.to_owned();
        let name = session_name(name)?;
        self.ask(|reply| Command::OpenTerminal {
            agent,
            name,
            size,
            reply,
        })
        .await
    }

    /// The agent's log.
    ///
    /// # Errors
    ///
    /// Returns why agentd could not report it.
    pub async fn log(&self, agent: &str) -> Outcome<Log> {
        let agent = agent.to_owned();
        self.ask(|reply| Command::Log { agent, reply }).await
    }

    /// Stops the forward that opens at `url`.
    ///
    /// # Errors
    ///
    /// Returns an error when the core has stopped.
    pub async fn close_forward(&self, url: &str) -> Outcome<()> {
        let url = url.to_owned();
        self.ask(|reply| Command::CloseForward { url, reply }).await
    }

    async fn ask<T>(&self, command: impl FnOnce(Reply<T>) -> Command) -> Outcome<T> {
        let (reply, answer) = oneshot::channel();
        self.commands.send(command(reply)).map_err(|_| STOPPED.to_owned())?;
        answer.await.map_err(|_| STOPPED.to_owned())?
    }
}

const STOPPED: &str = "the agentd client has stopped";

fn session_name(name: &str) -> Outcome<SessionName> {
    SessionName::new(name).map_err(|error| error.to_string())
}

type Reply<T> = oneshot::Sender<Outcome<T>>;

enum Command {
    Agent {
        name: String,
        action: AgentAction,
        reply: Reply<()>,
    },
    CreateSession {
        agent: String,
        name: SessionName,
        request: SessionRequest,
        reply: Reply<()>,
    },
    DeleteSession {
        agent: String,
        name: SessionName,
        reply: Reply<()>,
    },
    ArchiveSession {
        agent: String,
        name: SessionName,
        archived: bool,
        reply: Reply<()>,
    },
    OpenInTerminal {
        agent: String,
        name: SessionName,
        reply: Reply<()>,
    },
    Open {
        agent: String,
        view: View,
        reply: oneshot::Sender<Result<String, OpenError>>,
    },
    OpenTerminal {
        agent: String,
        name: SessionName,
        size: TerminalSize,
        reply: Reply<TerminalHandle>,
    },
    Log {
        agent: String,
        reply: Reply<Log>,
    },
    CloseForward {
        url: String,
        reply: Reply<()>,
    },
}

impl Command {
    /// Answers the command with `error` instead of running it.
    fn refuse(self, error: String) {
        match self {
            Self::Agent { reply, .. }
            | Self::CreateSession { reply, .. }
            | Self::DeleteSession { reply, .. }
            | Self::ArchiveSession { reply, .. }
            | Self::OpenInTerminal { reply, .. }
            | Self::CloseForward { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            Self::Open { reply, .. } => {
                let _ = reply.send(Err(OpenError::Failed(error)));
            }
            Self::OpenTerminal { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            Self::Log { reply, .. } => {
                let _ = reply.send(Err(error));
            }
        }
    }
}

/// What the core's thread keeps.
struct Context {
    client: Rc<Client>,
    options: Options,
    forwards: std::cell::RefCell<Vec<(String, PortForward)>>,
    publish_forwards: watch::Sender<Vec<Forward>>,
    /// The agents agentd last listed, once it has, which a forward that finished starting is checked against.
    agents: std::cell::RefCell<Option<Vec<crate::Agent>>>,
}

impl Context {
    fn new(client: Client, options: Options, publish_forwards: watch::Sender<Vec<Forward>>) -> Self {
        Self {
            client: Rc::new(client),
            options,
            forwards: std::cell::RefCell::default(),
            publish_forwards,
            agents: std::cell::RefCell::default(),
        }
    }

    /// Whether the agentd that answers now is this build's, and why not. An agentd from another build may not mean by
    /// a call what this build does, and an update can replace agentd between any two calls, so each asks again.
    async fn compatible(&self) -> Outcome<()> {
        self.client
            .require_compatible_daemon()
            .await
            .map(drop)
            .map_err(|error| error.to_string())
    }
}

async fn run(
    options: Options,
    mut commands: mpsc::UnboundedReceiver<Command>,
    publish: watch::Sender<Snapshot>,
    publish_forwards: watch::Sender<Vec<Forward>>,
) {
    let client = Client::for_path(options.home.socket_path());
    let context = Rc::new(Context::new(client, options, publish_forwards));
    tokio::task::spawn_local(watch_resources(Rc::clone(&context), publish));
    while let Some(command) = commands.recv().await {
        tokio::task::spawn_local(handle(Rc::clone(&context), command));
    }
}

/// Follows agentd's agents and sessions until no frontend listens, as the TUI does, and lets go of forwards to
/// sandboxes that are gone. It starts agentd when none answers, and shows nothing from an agentd of another build.
async fn watch_resources(context: Rc<Context>, publish: watch::Sender<Snapshot>) {
    let mut after = None;
    while !publish.is_closed() {
        // Each watch is a call of its own, which an agentd that replaced the last one may answer.
        let checked = if after.is_none() {
            crate::local::daemon::ensure(&context.options.home, &context.client, &context.options.daemon)
                .await
                .map_err(|error| error.to_string())
        } else {
            context.compatible().await
        };
        if let Err(error) = checked {
            after = None;
            // A forward reaches whichever agentd answers, so one that answers from another build ends them all.
            if context.client.health().await.is_ok() {
                context.forwards.borrow_mut().clear();
                context.publish_forwards();
            }
            publish.send_replace(Snapshot::Unavailable(error));
            tokio::time::sleep(RECONNECT_INTERVAL).await;
            continue;
        }
        match context.client.watch_resources(after, false).await {
            Ok(resources) => {
                after = Some(resources.revision);
                context
                    .forwards
                    .borrow_mut()
                    .retain(|(agent, forward)| forward.dials_current_sandbox(&resources.agents, agent));
                context.publish_forwards();
                context.agents.replace(Some(resources.agents.clone()));
                publish.send_replace(Snapshot::Current(Box::new(resources)));
            }
            Err(error) => {
                after = None;
                publish.send_replace(Snapshot::Unavailable(error.to_string()));
                tokio::time::sleep(RECONNECT_INTERVAL).await;
            }
        }
    }
}

impl Context {
    fn publish_forwards(&self) {
        let forwards = self
            .forwards
            .borrow()
            .iter()
            .filter(|(_, forward)| !forward.finished())
            .map(|(agent, forward)| Forward {
                agent: agent.clone(),
                label: crate::launch::forward_label(forward.spec().guest_port)
                    .map_or_else(|| format!("port {}", forward.spec().guest_port), str::to_owned),
                url: forward_url(forward),
            })
            .collect();
        self.publish_forwards.send_if_modified(|current| {
            let changed = *current != forwards;
            *current = forwards;
            changed
        });
    }
}

fn forward_url(forward: &PortForward) -> String {
    crate::launch::forward_url(forward.local_address(), forward.spec().guest_port)
}

async fn handle(context: Rc<Context>, command: Command) {
    if !matches!(command, Command::CloseForward { .. })
        && let Err(error) = context.compatible().await
    {
        command.refuse(error);
        return;
    }
    let client = &context.client;
    match command {
        Command::Agent { name, action, reply } => {
            let outcome = match action {
                AgentAction::Start { allow_low_disk } => client.start(&name, allow_low_disk).await.map(drop),
                AgentAction::Stop => client.set_run_state(&name, RunState::Stopped).await.map(drop),
                AgentAction::Restart => client.restart(&name, false).await.map(drop),
                AgentAction::Delete => client.delete(&name).await,
            };
            answer(reply, outcome);
        }
        Command::CreateSession {
            agent,
            name,
            request,
            reply,
        } => {
            let outcome = client
                .ensure_session(&agent, name, request, WaitPolicy::UntilConverged)
                .await;
            answer(reply, outcome.map(drop));
        }
        Command::DeleteSession { agent, name, reply } => answer(reply, client.delete_session(&agent, name).await),
        Command::ArchiveSession {
            agent,
            name,
            archived,
            reply,
        } => answer(
            reply,
            client.set_session_archived(&agent, name, archived).await.map(drop),
        ),
        Command::OpenInTerminal { agent, name, reply } => {
            let command = context.agentctl(&["attach", &format!("session/{name}"), "--agent", &agent]);
            let _ = reply.send(in_terminal(&command).await);
        }
        Command::Open { agent, view, reply } => {
            let _ = reply.send(open(&context, &agent, view).await);
        }
        Command::OpenTerminal {
            agent,
            name,
            size,
            reply,
        } => {
            let _ = reply.send(open_terminal(client, &agent, name, size).await);
        }
        Command::Log { agent, reply } => {
            let outcome = client
                .agent_progress(&agent, None, None)
                .await
                .map(|progress| log(&progress));
            answer(reply, outcome);
        }
        Command::CloseForward { url, reply } => {
            context
                .forwards
                .borrow_mut()
                .retain(|(_, forward)| forward_url(forward) != url);
            context.publish_forwards();
            let _ = reply.send(Ok(()));
        }
    }
}

fn answer<T>(reply: Reply<T>, outcome: Result<T, crate::Error>) {
    let _ = reply.send(outcome.map_err(|error| error.to_string()));
}

impl Context {
    /// `agentctl` with `arguments`, on this core's home.
    fn agentctl(&self, arguments: &[&str]) -> Vec<OsString> {
        [
            self.options.agentctl.clone().into_os_string(),
            "--home".into(),
            self.options.home.path().into(),
        ]
        .into_iter()
        .chain(arguments.iter().map(OsString::from))
        .collect()
    }
}

async fn in_terminal(command: &[OsString]) -> Outcome<()> {
    crate::launch::in_terminal(command, |variable| std::env::var_os(variable))?
        .start()
        .await
}

async fn open(context: &Context, agent: &str, view: View) -> Result<String, OpenError> {
    let client = &context.client;
    match view {
        View::Terminal => {
            let command = context.agentctl(&["exec", "-it", "--agent", agent, "--", "bash", "-l"]);
            in_terminal(&command).await?;
            Ok(format!("a terminal on {agent}"))
        }
        View::Editor(editor) => {
            // An editor's first connection would wait behind provisioning and time out.
            client
                .ensure_execution(agent, WaitPolicy::UntilConverged)
                .await
                .map_err(|error| error.to_string())?;
            let access = client.ssh_access(agent).await.map_err(|error| error.to_string())?;
            if ssh_setup(&access.alias, agent).await == Some(false) {
                return Err(OpenError::SshNotSetUp);
            }
            let launcher = editor.locate(std::env::var_os("PATH").as_deref());
            let launch = editor
                .launch(launcher.as_deref(), &access.alias, &access.working_directory)
                .ok_or_else(|| format!("{}: {}", editor.label(), editor.missing_launcher().unwrap_or_default()))?;
            launch.start().await?;
            Ok(format!("{} on {agent}", editor.label()))
        }
        View::Desktop => {
            let url = desktop_forward(context, agent).await?;
            Launch::Url(url.clone()).start().await?;
            Ok(format!("the desktop of {agent} at {url}"))
        }
    }
}

/// The address of a forward among `forwards` to `agent`'s `guest_port` in `sandbox`, if one still serves. A forward to
/// a sandbox the agent had before it was made again reaches nothing.
fn held_forward(
    forwards: &[(String, PortForward)],
    agent: &str,
    sandbox: &Assignment,
    guest_port: u16,
) -> Option<String> {
    forwards
        .iter()
        .find(|(name, forward)| {
            name == agent
                && forward.assignment().id() == sandbox.id()
                && forward.spec().guest_port == guest_port
                && !forward.finished()
        })
        .map(|(_, forward)| forward_url(forward))
}

/// Forwards the agent's desktop to a free local port once it is ready, or finds the forward the core already holds,
/// and returns its address. The desktop is its browser viewer when the image serves one, or else its VNC port.
async fn desktop_forward(context: &Context, agent: &str) -> Outcome<String> {
    let client = &context.client;
    let target = client
        .ensure_execution(agent, WaitPolicy::UntilConverged)
        .await
        .map_err(|error| error.to_string())?;
    let access = client.vnc_access(agent).await.map_err(|error| error.to_string())?;
    let guest_port = access.web_guest_port.unwrap_or(access.guest_port);
    if let Some(url) = held_forward(&context.forwards.borrow(), agent, &target.sandbox, guest_port) {
        return Ok(url);
    }
    let spec = ForwardSpec {
        address: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        local_port: 0,
        guest_port,
    };
    let forward = PortForward::start(
        (*context.client).clone(),
        agent.to_owned(),
        target.sandbox.clone(),
        spec,
    )
    .await
    .map_err(|error| error.to_string())?;
    // The agent may have been made again while the forward started, and the watcher has let go of forwards only up to
    // the agents it last heard of.
    if context
        .agents
        .borrow()
        .as_deref()
        .is_some_and(|agents| !forward.dials_current_sandbox(agents, agent))
    {
        return Err(format!(
            "{agent} was deleted or re-created while its desktop opened, so its address no longer works"
        ));
    }
    // Another open of the same desktop may have finished while this one started, and its forward is kept.
    if let Some(url) = held_forward(&context.forwards.borrow(), agent, &target.sandbox, guest_port) {
        return Ok(url);
    }
    let url = forward_url(&forward);
    context.forwards.borrow_mut().push((agent.to_owned(), forward));
    context.publish_forwards();
    Ok(url)
}

/// Whether the person's OpenSSH configuration resolves `alias` through agentctl, as editors resolve it, or `None` when
/// OpenSSH could not tell: it is missing, timed out or rejects the configuration. `ssh -G` only prints the result and
/// connects nowhere.
async fn ssh_setup(alias: &str, agent: &str) -> Option<bool> {
    let mut ssh = tokio::process::Command::new(format!("ssh{}", std::env::consts::EXE_SUFFIX));
    ssh.arg("-G")
        .arg(alias)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    crate::local::process::configure_hidden(ssh.as_std_mut());
    match tokio::time::timeout(SSH_CHECK_TIMEOUT, ssh.output()).await {
        Ok(Ok(output)) if output.status.success() => Some(crate::ssh::resolves_through_agentctl(
            &String::from_utf8_lossy(&output.stdout),
            agent,
        )),
        _ => None,
    }
}

async fn open_terminal(client: &Client, agent: &str, name: SessionName, size: TerminalSize) -> Outcome<TerminalHandle> {
    let (session, terminal) = client
        .attach_session(agent, name, size)
        .await
        .map_err(|error| error.to_string())?;
    let (output, frontend_output) = mpsc::channel(TERMINAL_BUFFER);
    let (frontend_input, input) = mpsc::channel(TERMINAL_BUFFER);
    tokio::task::spawn_local(relay(terminal, output, input));
    Ok(TerminalHandle {
        session,
        output: frontend_output,
        input: frontend_input,
    })
}

/// Carries a terminal to the frontend and back until it ends or the frontend lets go of its input, which closes the
/// connection, and agentd detaches.
///
/// Output and input wait apart, since a program that is busy drawing may take no input until its output is read.
async fn relay(
    terminal: RemoteProgram,
    output: mpsc::Sender<TerminalOutput>,
    mut input: mpsc::Receiver<TerminalInput>,
) {
    let (mut writer, mut reader) = terminal.split();
    let reading = async {
        loop {
            let ended = match reader.next().await {
                // A terminal mixes standard error into its output, so agentd sends none apart.
                Ok(Output::Bytes(bytes) | Output::ErrorBytes(bytes)) => {
                    if output.send(TerminalOutput::Bytes(bytes)).await.is_err() {
                        return;
                    }
                    continue;
                }
                Ok(Output::Ended(ended)) => ended,
                Err(error) => Ended::Error(error.to_string()),
            };
            let _ = output.send(TerminalOutput::Ended(ended)).await;
            return;
        }
    };
    let writing = async {
        while let Some(message) = input.recv().await {
            let written = match message {
                TerminalInput::Bytes(bytes) => writer.input(bytes).await,
                TerminalInput::Resize(size) => writer.resize(size).await,
            };
            // The connection is gone, which the output reports.
            if written.is_err() {
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        () = reading => {}
        () = writing => {}
    }
}

fn log(progress: &crate::progress::AgentProgress) -> Log {
    let ready = progress.status.ready_condition();
    let problem = ready
        .filter(|ready| ready.status != crate::ConditionStatus::True)
        .map(|ready| ready.detail().trim_end().to_owned())
        .filter(|detail| !detail.is_empty());
    let pass = progress
        .provisioning
        .as_ref()
        .map(|provisioning| &provisioning.progress);
    let failure = pass.and_then(|pass| match pass.status() {
        sandbox::progress::OperationStatus::Failed { detail } => Some(detail.clone()),
        _ => None,
    });
    let mut output = pass
        .map(|pass| pass.output().lines().map(|line| line.text.clone()).collect::<Vec<_>>())
        .unwrap_or_default();
    output.drain(..output.len().saturating_sub(LOG_LINES));
    Log {
        problem,
        failure,
        output,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    const fn assert_send_and_clone<T: Send + Clone>() {}
    const fn assert_send<T: Send>() {}

    #[test]
    fn a_frontend_can_share_the_handle_across_threads() {
        assert_send_and_clone::<CoreHandle>();
        assert_send::<TerminalHandle>();
    }

    #[test]
    fn the_programs_of_a_release_sit_side_by_side() {
        let home = ControlPlaneHome::resolve(Some(Path::new("/home/someone/.agent"))).expect("home");
        let options = Options::in_directory(Path::new("/opt/agentctl"), home);
        let suffix = std::env::consts::EXE_SUFFIX;
        assert_eq!(options.daemon, PathBuf::from(format!("/opt/agentctl/agentd{suffix}")));
        assert_eq!(
            options.agentctl,
            PathBuf::from(format!("/opt/agentctl/agentctl{suffix}"))
        );
    }

    fn materialized(id: &str) -> Assignment {
        serde_json::from_value(serde_json::json!({
            "state": "materialized",
            "provider": "memory",
            "id": id,
        }))
        .expect("test assignment")
    }

    #[tokio::test(flavor = "local")]
    async fn a_forward_to_the_sandbox_an_agent_had_before_is_not_reused() {
        let before = materialized("00000000-0000-0000-0000-00000000000a");
        let now = materialized("00000000-0000-0000-0000-00000000000b");
        let spec = ForwardSpec {
            address: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            local_port: 0,
            guest_port: crate::vnc::WEB_GUEST_PORT,
        };
        let client = Client::for_path(PathBuf::from("no-agentd"));
        let forward = PortForward::start(client, "desk".into(), before.clone(), spec)
            .await
            .expect("forward binds");
        let url = forward_url(&forward);
        let forwards = vec![("desk".to_owned(), forward)];

        assert_eq!(
            held_forward(&forwards, "desk", &before, crate::vnc::WEB_GUEST_PORT),
            Some(url)
        );
        assert_eq!(held_forward(&forwards, "desk", &now, crate::vnc::WEB_GUEST_PORT), None);
        assert_eq!(
            held_forward(&forwards, "other", &before, crate::vnc::WEB_GUEST_PORT),
            None
        );
    }

    /// An agentd that answers every call, from this build until `other` is set, and the methods it was called with.
    #[derive(Default)]
    struct Daemon {
        other: std::cell::Cell<bool>,
        methods: std::cell::RefCell<Vec<String>>,
        /// The agents a watch lists.
        agents: std::cell::RefCell<Vec<serde_json::Value>>,
    }

    struct Connect(Rc<Daemon>);

    impl crate::control_api::Connector for Connect {
        fn connect(&self) -> sandbox::LocalFuture<'_, Result<Box<dyn crate::control_api::Connection>, crate::Error>> {
            use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

            let daemon = Rc::clone(&self.0);
            Box::pin(async move {
                let (client, server) = tokio::io::duplex(64 * 1024);
                tokio::task::spawn_local(async move {
                    let mut server = tokio::io::BufReader::new(server);
                    let mut line = String::new();
                    server.read_line(&mut line).await.expect("request");
                    let request: serde_json::Value = serde_json::from_str(&line).expect("RPC");
                    let method = request["method"].as_str().expect("method").to_owned();
                    let build = if daemon.other.get() {
                        "0.0.0-another-build"
                    } else {
                        crate::build_version()
                    };
                    let result = match method.as_str() {
                        "control.v1.health" => serde_json::json!({
                            "protocolVersion": crate::control_api::PROTOCOL_VERSION,
                            "buildVersion": build,
                        }),
                        "resources.v1.watch" => serde_json::json!({
                            "revision": "00000000-0000-0000-0000-00000000000a:1",
                            "agents": *daemon.agents.borrow(),
                            "sessions": [],
                        }),
                        _ => serde_json::json!({}),
                    };
                    daemon.methods.borrow_mut().push(method);
                    let response = serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
                    let _ = server.write_all(format!("{response}\n").as_bytes()).await;
                });
                Ok(Box::new(client) as Box<dyn crate::control_api::Connection>)
            })
        }
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn an_agentd_another_build_replaced_is_neither_shown_nor_changed() {
        let directory = tempfile::TempDir::new().expect("home");
        let home = ControlPlaneHome::resolve(Some(directory.path())).expect("home");
        let options = Options::in_directory(directory.path(), home);
        // The agent whose desktop the person has open, in the sandbox its forward dials.
        let sandbox = materialized("00000000-0000-0000-0000-00000000000a");
        let mut desk: crate::Agent = serde_yaml_ng::from_str(
            "apiVersion: agents.platform/v1alpha1
kind: Agent
metadata:
  name: desk
spec:
  sandbox:
    image: {type: reference, reference: example.com/agent:latest}
    platform: {os: linux}
    resources: {cpu: '1', memory: 1Gi, rootFilesystem: {capacity: 8Gi, mode: layered}}
  harnesses: []
",
        )
        .expect("agent");
        desk.status.sandbox = Some(sandbox.clone());
        let daemon = Rc::new(Daemon::default());
        daemon
            .agents
            .borrow_mut()
            .push(serde_json::to_value(&desk).expect("agent as JSON"));
        let client = Client::new(Rc::new(Connect(Rc::clone(&daemon))));
        let (publish_forwards, forwards) = watch::channel(Vec::new());
        let context = Rc::new(Context::new(client, options, publish_forwards));
        let (publish, mut snapshots) = watch::channel(Snapshot::Connecting);
        tokio::task::spawn_local(watch_resources(Rc::clone(&context), publish));
        snapshots
            .wait_for(|snapshot| matches!(snapshot, Snapshot::Current(_)))
            .await
            .expect("this build's agentd is shown");
        // A desktop the person has open, whose viewer could connect again.
        let spec = ForwardSpec {
            address: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            local_port: 0,
            guest_port: crate::vnc::WEB_GUEST_PORT,
        };
        let forward = PortForward::start((*context.client).clone(), "desk".into(), sandbox, spec)
            .await
            .expect("forward binds");
        context.forwards.borrow_mut().push(("desk".into(), forward));
        context.publish_forwards();
        // While agentd is this build's, the watch keeps the forward, as its agent still has the sandbox it dials.
        let watches = || {
            daemon
                .methods
                .borrow()
                .iter()
                .filter(|method| *method == "resources.v1.watch")
                .count()
        };
        let before = watches();
        while watches() < before + 3 {
            tokio::task::yield_now().await;
        }
        assert_eq!(context.forwards.borrow().len(), 1);
        assert_eq!(forwards.borrow().len(), 1);

        // An update replaces agentd between two watches, and the new one still answers them.
        daemon.other.set(true);
        tokio::time::sleep(RECONNECT_INTERVAL).await;
        daemon.methods.borrow_mut().clear();

        let (reply, answer) = oneshot::channel();
        handle(
            Rc::clone(&context),
            Command::Agent {
                name: "worker".into(),
                action: AgentAction::Stop,
                reply,
            },
        )
        .await;
        let error = answer.await.expect("answered").expect_err("refused");
        assert!(error.contains("incompatible"), "{error}");

        tokio::time::sleep(RECONNECT_INTERVAL * 3).await;
        let snapshot = snapshots.borrow_and_update().clone();
        assert!(
            matches!(&snapshot, Snapshot::Unavailable(error) if error.contains("incompatible")),
            "{snapshot:?}"
        );
        // Dropping a forward stops its listener.
        assert!(context.forwards.borrow().is_empty());
        assert!(forwards.borrow().is_empty());
        let methods = daemon.methods.borrow();
        assert!(methods.len() > 1, "{methods:?}");
        assert!(
            methods.iter().all(|method| method == "control.v1.health"),
            "{methods:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn commands_fail_with_a_message_when_names_are_invalid() {
        let directory = tempfile::TempDir::new().expect("home");
        let home = ControlPlaneHome::resolve(Some(directory.path())).expect("home");
        let core = start(Options {
            home,
            daemon: directory.path().join("no-agentd"),
            agentctl: directory.path().join("no-agentctl"),
        })
        .expect("core");
        let error = core
            .create_session("worker", "has spaces", None, None)
            .await
            .expect_err("invalid name");
        assert!(error.starts_with("Session name must be"), "{error}");
    }
}
