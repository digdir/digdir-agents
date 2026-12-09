//! The streams agentd serves: programs in an agent's sandbox, in a terminal or not, and connections to its guest's
//! ports.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
    time::Duration,
};

use futures_util::StreamExt as _;
use sandbox::{
    LocalFuture, SandboxHandle,
    execution::{ExecutionEvent, ExecutionId, StartedExecution},
    terminal::{StartedTerminalExecution, TerminalSize},
};
use tokio::io::{AsyncRead, AsyncWrite};
use zeroize::Zeroizing;

use crate::{
    Error,
    sandbox::{DialedConnection, ExecutionService, TerminalSpec},
    sessions,
    sign_in::SandboxSignIn,
};

use super::{
    frames::Ended,
    relay::{GuestBytes, Program, ProgramProcess},
    server::{KeepCredential, StreamApi},
};

/// How many streams of one kind agentd keeps open, for one agent and in all.
///
/// Every stream holds one of the connections agentd serves, of which it serves a limited number, so a client that
/// opens many runs out here first, with an error that says so, and leaves the rest for the CLI. Each kind has a budget
/// of its own, so that a browser's many connections leave room for a terminal.
struct Budget {
    /// What the streams are, to say which budget is spent.
    what: &'static str,
    per_agent: usize,
    total: usize,
}

/// Terminals and commands. Each holds a Microsandbox Execution, of which a sandbox runs a limited number that agentd's
/// own work on sessions shares.
const PROGRAMS: Budget = Budget {
    what: "terminals and commands",
    per_agent: 16,
    total: 64,
};

/// Connections to guests' ports. They hold no Execution, as one connection to the sandbox carries them all. A browser
/// keeps up to six connections open to each forwarded port it loads a page from, and keeps them open while idle, so an
/// agent's budget leaves room for a few such ports beside its SSH and VNC connections.
const CONNECTIONS: Budget = Budget {
    what: "connections to ports",
    per_agent: 24,
    total: 48,
};

/// Starts streams through the sessions and executions services, as many as the budgets allow.
pub struct Streams {
    sessions: Rc<sessions::Service>,
    executions: Rc<ExecutionService>,
    programs: Rc<Open>,
    connections: Rc<Open>,
}

/// The streams of one budget open now, by agent.
struct Open {
    budget: &'static Budget,
    by_agent: RefCell<BTreeMap<String, usize>>,
    total: Cell<usize>,
    /// Those that hold an upgrade back, by agent.
    holding: RefCell<BTreeMap<String, usize>>,
}

impl Open {
    fn new(budget: &'static Budget) -> Rc<Self> {
        Rc::new(Self {
            budget,
            by_agent: RefCell::default(),
            total: Cell::new(0),
            holding: RefCell::default(),
        })
    }

    /// Takes a place for a stream of `agent`, before anything starts. `holds_upgrade` says whether the stream holds
    /// an upgrade back while it is open, as [`StreamApi::upgrade_blockers`] says which do.
    fn admit(self: &Rc<Self>, agent: &str, holds_upgrade: bool) -> Result<Admitted, Error> {
        let Budget { what, per_agent, total } = *self.budget;
        if self.total.get() >= total {
            return Err(Error::Invalid(format!(
                "agentd has {total} {what} open, the most it allows. Close one first"
            )));
        }
        let mut by_agent = self.by_agent.borrow_mut();
        let count = by_agent.entry(agent.to_owned()).or_default();
        if *count >= per_agent {
            return Err(Error::Invalid(format!(
                "Agent {agent:?} has {per_agent} {what} open, the most agentd allows. Close one first"
            )));
        }
        *count += 1;
        self.total.set(self.total.get() + 1);
        if holds_upgrade {
            *self.holding.borrow_mut().entry(agent.to_owned()).or_default() += 1;
        }
        Ok(Admitted {
            open: self.clone(),
            agent: agent.to_owned(),
            holds_upgrade,
        })
    }

    /// The agents with streams open that hold an upgrade back, and how many.
    fn upgrade_blockers(&self) -> Vec<String> {
        self.holding
            .borrow()
            .iter()
            .map(|(agent, count)| match count {
                1 => format!("agent/{agent} (a program running)"),
                count => format!("agent/{agent} ({count} programs running)"),
            })
            .collect()
    }
}

/// One open stream's place under its budget, given back when dropped.
struct Admitted {
    open: Rc<Open>,
    agent: String,
    holds_upgrade: bool,
}

impl Drop for Admitted {
    fn drop(&mut self) {
        self.open.total.set(self.open.total.get() - 1);
        release(&mut self.open.by_agent.borrow_mut(), &self.agent);
        if self.holds_upgrade {
            release(&mut self.open.holding.borrow_mut(), &self.agent);
        }
    }
}

/// Counts one stream of `agent` fewer in `counts`, which holds only agents with some.
fn release(counts: &mut BTreeMap<String, usize>, agent: &str) {
    if let Some(count) = counts.get_mut(agent) {
        *count -= 1;
        if *count == 0 {
            counts.remove(agent);
        }
    }
}

impl Streams {
    /// Serves terminals of sessions from `sessions`, and programs of their own and connections to ports from
    /// `executions`.
    #[must_use]
    pub fn new(sessions: Rc<sessions::Service>, executions: Rc<ExecutionService>) -> Self {
        Self {
            sessions,
            executions,
            programs: Open::new(&PROGRAMS),
            connections: Open::new(&CONNECTIONS),
        }
    }
}

impl StreamApi for Streams {
    fn attach_session<'a>(
        &'a self,
        agent: &'a str,
        name: &'a sessions::SessionName,
        size: TerminalSize,
    ) -> LocalFuture<'a, Result<(sessions::Session, Program), Error>> {
        Box::pin(async move {
            let admitted = self.programs.admit(agent, false)?;
            let (session, sandbox, started) = self.sessions.attach(agent, name, size).await?;
            Ok((session, terminal(sandbox, started, admitted)))
        })
    }

    fn open_terminal<'a>(
        &'a self,
        agent: &'a str,
        spec: TerminalSpec,
        size: TerminalSize,
    ) -> LocalFuture<'a, Result<Program, Error>> {
        Box::pin(async move {
            let admitted = self.programs.admit(agent, true)?;
            let (sandbox, started) = self.executions.open_terminal(agent, spec, size).await?;
            Ok(terminal(sandbox, started, admitted))
        })
    }

    fn exec<'a>(
        &'a self,
        agent: &'a str,
        command: &'a [String],
        input: bool,
    ) -> LocalFuture<'a, Result<Program, Error>> {
        Box::pin(async move {
            let admitted = self.programs.admit(agent, true)?;
            let (sandbox, started) = self.executions.exec(agent, command, input).await?;
            let StartedExecution { id, input, events } = started;
            Ok(Program::execution(
                input,
                events,
                Box::new(Execution {
                    sandbox,
                    id,
                    _admitted: admitted,
                }),
            ))
        })
    }

    fn dial<'a>(
        &'a self,
        agent: &'a str,
        port: u16,
        sandbox: Option<&'a ::sandbox::SandboxId>,
    ) -> LocalFuture<'a, Result<Box<dyn GuestBytes>, Error>> {
        Box::pin(async move {
            let admitted = self.connections.admit(agent, false)?;
            let dialed = self.executions.dial(agent, port, sandbox).await?;
            Ok(Box::new(Connection {
                dialed,
                _admitted: admitted,
            }) as Box<dyn GuestBytes>)
        })
    }

    fn sign_in<'a>(
        &'a self,
        agent: &'a str,
        sign_in: SandboxSignIn,
        size: TerminalSize,
        keep: KeepCredential,
    ) -> LocalFuture<'a, Result<Program, Error>> {
        Box::pin(self.start_sign_in(agent, sign_in, size, keep))
    }

    fn upgrade_blockers(&self) -> Vec<String> {
        // Connections to ports hold none back.
        self.programs.upgrade_blockers()
    }
}

impl Streams {
    async fn start_sign_in(
        &self,
        agent: &str,
        sign_in: SandboxSignIn,
        size: TerminalSize,
        keep: KeepCredential,
    ) -> Result<Program, Error> {
        let sandbox::execution::Program::Command { executable, args } = sign_in.execution.program() else {
            return Err(Error::Invalid("a sign-in runs a command".into()));
        };
        let spec = TerminalSpec {
            command: std::iter::once(executable.as_str().to_owned())
                .chain(args.iter().cloned())
                .collect(),
            environment: sign_in.execution.environment().clone(),
            working_directory: sign_in
                .execution
                .working_directory()
                .map(|directory| directory.as_str().to_owned()),
        };
        let program = self.open_terminal(agent, spec, size).await?;
        let executions = self.executions.clone();
        let agent = agent.to_owned();
        let shown = sign_in.shown();
        Ok(program.finishing(shown, move |shown| {
            Box::pin(async move {
                let artifact = match &sign_in.artifact {
                    Some(path) => match read_file(&executions, &agent, path.as_str()).await {
                        Ok(contents) => Some(contents),
                        Err(error) => return Ended::NotKept(error.to_string()),
                    },
                    None => None,
                };
                let artifact = artifact.as_ref().map(|artifact| artifact.as_slice());
                let kept = match sign_in.credential(shown.as_bytes(), artifact) {
                    Ok(credential) => keep(credential).await,
                    Err(error) => Err(error),
                };
                kept.map_or_else(|error| Ended::NotKept(error.to_string()), Ended::SignedIn)
            })
        }))
    }
}

/// The most of a sign-in's credential file agentd reads. A credential is far smaller, and the bytes are read into memory
/// allocated once, so a copy is never left unzeroed when it grows.
const MAX_ARTIFACT: usize = 1024 * 1024;

/// How long agentd waits to read a sign-in's credential file. Until it has, the sign-in holds its agent and any upgrade.
const ARTIFACT_TIMEOUT: Duration = Duration::from_secs(30);

/// The contents of the file at `path` in the agent `agent`'s sandbox, which must be read within [`ARTIFACT_TIMEOUT`]
/// and hold no more than [`MAX_ARTIFACT`] bytes. The command reading it is killed when it is not.
async fn read_file(executions: &ExecutionService, agent: &str, path: &str) -> Result<Zeroizing<Vec<u8>>, Error> {
    let (sandbox, mut execution) = executions.exec(agent, &["/bin/cat".into(), path.into()], false).await?;
    let mut contents = Zeroizing::new(Vec::with_capacity(MAX_ARTIFACT));
    let read = async {
        while let Some(event) = execution.events.next().await {
            match event? {
                ExecutionEvent::Stdout(bytes) if contents.len() + bytes.len() > MAX_ARTIFACT => {
                    return Err(Error::Invalid(format!(
                        "the sign-in's credential file is larger than {MAX_ARTIFACT} bytes"
                    )));
                }
                ExecutionEvent::Stdout(bytes) => contents.extend_from_slice(&bytes),
                ExecutionEvent::Exited(status) if status.success() => return Ok(()),
                ExecutionEvent::Exited(_) => return Err(Error::Invalid("the sign-in left no credential file".into())),
                ExecutionEvent::Failed { message } => return Err(Error::Invalid(message)),
                _ => {}
            }
        }
        Err(Error::Invalid("the sign-in agent stopped answering".into()))
    };
    let read = tokio::time::timeout(ARTIFACT_TIMEOUT, read).await.unwrap_or_else(|_| {
        Err(Error::Invalid(format!(
            "the sign-in's credential file was not read within {} seconds",
            ARTIFACT_TIMEOUT.as_secs()
        )))
    });
    match read {
        Ok(()) => Ok(contents),
        Err(error) => {
            if let Err(kill) = sandbox.kill_execution(&execution.id).await {
                tracing::debug!(error = %kill, "killing the read of a sign-in's credential file failed");
            }
            Err(error)
        }
    }
}

fn terminal(sandbox: SandboxHandle, started: StartedTerminalExecution, admitted: Admitted) -> Program {
    Program::terminal(
        started.control,
        started.events,
        Box::new(Execution {
            sandbox,
            id: started.id,
            _admitted: admitted,
        }),
    )
}

/// The Execution behind a program, and its place under the budget.
struct Execution {
    sandbox: SandboxHandle,
    id: ExecutionId,
    _admitted: Admitted,
}

impl ProgramProcess for Execution {
    fn terminate(&self) -> LocalFuture<'_, Result<(), Error>> {
        Box::pin(async move { Ok(self.sandbox.terminate_execution(&self.id).await?) })
    }

    fn kill(&self) -> LocalFuture<'_, Result<(), Error>> {
        Box::pin(async move { Ok(self.sandbox.kill_execution(&self.id).await?) })
    }
}

/// A connection to a guest's port, and its place under the budget.
struct Connection {
    dialed: DialedConnection,
    _admitted: Admitted,
}

impl GuestBytes for Connection {
    fn relay<'a>(
        self: Box<Self>,
        reader: Box<dyn AsyncRead + Unpin + 'a>,
        writer: Box<dyn AsyncWrite + Unpin + 'a>,
    ) -> LocalFuture<'a, Result<(), Error>> {
        let Self {
            dialed,
            _admitted: admitted,
        } = *self;
        let DialedConnection { connection, dialer } = dialed;
        Box::pin(async move {
            let relayed = connection.relay_io(reader, writer).await;
            drop((dialer, admitted));
            relayed
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_has_at_most_its_share_and_a_closed_stream_frees_its_place() {
        let open = Open::new(&PROGRAMS);
        let first = open.admit("worker", false).expect("under the cap");
        let _rest: Vec<_> = (1..PROGRAMS.per_agent)
            .map(|_| open.admit("worker", false).expect("under the cap"))
            .collect();

        let refused = open.admit("worker", false).err().expect("over the cap");
        assert!(
            refused.to_string().contains("16 terminals and commands open"),
            "{refused}"
        );
        let _other = open.admit("reviewer", false).expect("another agent has its own share");

        drop(first);
        let _again = open.admit("worker", false).expect("a closed stream frees its place");
    }

    #[test]
    fn agentd_has_at_most_its_total_of_each_kind() {
        let programs = Open::new(&PROGRAMS);
        let connections = Open::new(&CONNECTIONS);
        let _admitted: Vec<_> = (0..PROGRAMS.total)
            .map(|index| {
                programs
                    .admit(&format!("agent-{}", index % 8), false)
                    .expect("under the cap")
            })
            .collect();

        let refused = programs.admit("another", false).err().expect("over the total");
        assert!(
            refused.to_string().contains("64 terminals and commands open"),
            "{refused}"
        );
        let _connection = connections
            .admit("another", false)
            .expect("connections have a budget of their own");
    }

    #[test]
    fn only_streams_that_end_with_agentd_hold_an_upgrade_back_while_they_are_open() {
        let programs = Open::new(&PROGRAMS);
        let _session = programs.admit("worker", false).expect("under the cap");
        let connections = Open::new(&CONNECTIONS);
        let _connection = connections.admit("worker", false).expect("under the cap");
        assert_eq!(programs.upgrade_blockers(), Vec::<String>::new());

        let shell = programs.admit("worker", true).expect("under the cap");
        let command = programs.admit("worker", true).expect("under the cap");
        let _other = programs.admit("reviewer", true).expect("under the cap");
        assert_eq!(
            programs.upgrade_blockers(),
            [
                "agent/reviewer (a program running)",
                "agent/worker (2 programs running)"
            ]
        );

        drop((shell, command));
        assert_eq!(programs.upgrade_blockers(), ["agent/reviewer (a program running)"]);
    }

    #[test]
    fn the_budgets_leave_room_for_other_calls() {
        const {
            assert!(
                PROGRAMS.total + CONNECTIONS.total < super::super::socket::MAX_CONCURRENT_CONNECTIONS,
                "streams must leave agentd connections for the CLI"
            );
        }
    }
}
