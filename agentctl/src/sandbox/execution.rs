//! Transient command execution against an agent-owned sandbox, and connections to its guest's ports.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    rc::{Rc, Weak},
};

use ::sandbox::SandboxId;
use serde::{Deserialize, Serialize};

use crate::{Error, control_plane, control_plane::WaitPolicy};

use super::{Assignment, GuestConnection, GuestDialer};

/// Exact materialized sandbox selected after agent convergence.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ExecutionTarget {
    /// Sticky Provider and immutable sandbox identity.
    pub sandbox: Assignment,
    /// Sandbox operating system used to construct the Execution.
    pub operating_system: String,
}

/// A program to run in a terminal of its own in an agent's sandbox, such as a shell, rather than a session's.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TerminalSpec {
    /// The program and its arguments.
    pub command: Vec<String>,
    /// Variables set on top of the agent's own.
    pub environment: BTreeMap<String, String>,
    /// Where the program starts, when not the agent's default.
    pub working_directory: Option<String>,
}

/// Resolves transient executions without taking ownership of sandbox lifecycle effects.
pub struct ExecutionService {
    agents: Rc<dyn control_plane::AgentStore>,
    convergence: control_plane::Convergence,
    sandboxes: Rc<super::Service>,
    /// The dialer of each sandbox while a connection it made is open. One dialer carries every connection to its
    /// sandbox, so a browser's many connections cost one connection to the sandbox, and it goes once none is left.
    dialers: RefCell<HashMap<SandboxId, Weak<GuestDialer>>>,
}

/// A TCP connection made from inside a sandbox, and the dialer it came through, kept while the connection is open.
pub struct DialedConnection {
    /// The connection.
    pub connection: GuestConnection,
    /// Keeps the dialer for the next connection to the same sandbox.
    pub dialer: Rc<GuestDialer>,
}

impl ExecutionService {
    /// Creates an execution-target resolver over the agent controller, opening sandboxes through `sandboxes`.
    #[must_use]
    pub fn new(
        agents: Rc<dyn control_plane::AgentStore>,
        convergence: control_plane::Convergence,
        sandboxes: Rc<super::Service>,
    ) -> Self {
        Self {
            agents,
            convergence,
            sandboxes,
            dialers: RefCell::default(),
        }
    }

    /// Starts `command` in the sandbox of the agent `name` without a terminal, with standard input when `input`
    /// asks for it, for agentd to relay to a client. It does not converge the agent, as [`Self::open_terminal`]
    /// says.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent is missing, deleting, stopped or not Ready, or the command cannot start.
    pub async fn exec(
        &self,
        name: &str,
        command: &[String],
        input: bool,
    ) -> Result<(::sandbox::SandboxHandle, ::sandbox::execution::StartedExecution), Error> {
        let (record, target) = self.ready(name).await?;
        let spec = super::platform::execution_spec(&target.operating_system, command, false)?;
        let mut request = ::sandbox::execution::StartExecutionRequest::new(spec);
        if input {
            request = request.with_input();
        }
        let sandbox = self.sandboxes.open(&record).await?;
        let execution = sandbox.start_execution(request).await?;
        Ok((sandbox, execution))
    }

    /// Connects to `port` on the loopback interface of the agent `name`'s guest. It does not converge the agent,
    /// as [`Self::open_terminal`] says. Nor does it ask for the agent to be Ready, as a forward made while it was
    /// keeps working while its sandbox runs, such as when a later pass fails.
    ///
    /// A sandbox whose runtime restarted no longer answers its old dialer, so a connection that fails through the
    /// dialer kept for it is tried once more through a new one.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent is missing, deleting, stopped or has no sandbox, or nothing in the guest
    /// accepts the connection.
    pub async fn dial(&self, name: &str, port: u16, expected: Option<&SandboxId>) -> Result<DialedConnection, Error> {
        let record = self.running(name).await?;
        let id = record
            .agent
            .status
            .sandbox
            .as_ref()
            .and_then(Assignment::id)
            .cloned()
            .ok_or_else(|| Error::Invalid(format!("Agent {name:?} has no materialized sandbox")))?;
        if expected.is_some_and(|expected| *expected != id) {
            return Err(Error::Invalid(format!(
                "Agent {name:?} now runs in another sandbox than when this connection was asked for. Start it again"
            )));
        }
        let kept = self.dialers.borrow().get(&id).and_then(Weak::upgrade);
        if let Some(dialer) = kept {
            match dialer.connect(GUEST_LOOPBACK, port).await {
                Ok(connection) => return Ok(DialedConnection { connection, dialer }),
                Err(error) => tracing::debug!(%error, sandbox = %id, "connecting through a sandbox's dialer failed"),
            }
        }
        let dialer = Rc::new(self.sandboxes.guest_dialer(&record).await?);
        let connection = dialer.connect(GUEST_LOOPBACK, port).await?;
        // Kept only once it has connected, so a port nothing listens on does not replace a dialer that works.
        let mut dialers = self.dialers.borrow_mut();
        dialers.retain(|_, dialer| dialer.strong_count() > 0);
        dialers.insert(id, Rc::downgrade(&dialer));
        drop(dialers);
        Ok(DialedConnection { connection, dialer })
    }

    /// The agent `name` and where it runs, when it is Ready and neither stopped nor being deleted.
    async fn ready(&self, name: &str) -> Result<(control_plane::AgentRecord, ExecutionTarget), Error> {
        let record = self.running(name).await?;
        let target = target(record.clone(), name)?;
        Ok((record, target))
    }

    /// The agent `name`, when it is neither stopped nor being deleted.
    async fn running(&self, name: &str) -> Result<control_plane::AgentRecord, Error> {
        let record = self.agents.get_by_name(name).await?;
        if record.agent.metadata.deletion_timestamp.is_some() {
            return Err(Error::Conflict);
        }
        record.reject_stopped()?;
        Ok(record)
    }

    /// Starts `spec` in a terminal in the sandbox of the agent `name`, for agentd to relay to a client. The program
    /// gets the environment and folder every command in the sandbox gets, with the spec's own over them. It does not
    /// converge the agent: a client asks for that first, with [`Self::ensure`], to show its progress.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent is missing, deleting, stopped or not Ready, or the terminal cannot start.
    pub async fn open_terminal(
        &self,
        name: &str,
        spec: TerminalSpec,
        size: ::sandbox::terminal::TerminalSize,
    ) -> Result<(::sandbox::SandboxHandle, ::sandbox::terminal::StartedTerminalExecution), Error> {
        let (record, target) = self.ready(name).await?;
        let mut execution = super::platform::execution_spec(&target.operating_system, &spec.command, true)?
            .with_environment(spec.environment);
        if let Some(directory) = spec.working_directory {
            execution = execution.with_working_directory(::sandbox::SandboxPath::new(directory));
        }
        let sandbox = self.sandboxes.open(&record).await?;
        let terminal = sandbox
            .start_terminal_execution(::sandbox::terminal::StartTerminalExecutionRequest::new(execution, size))
            .await?;
        Ok((sandbox, terminal))
    }

    /// Wakes agent convergence and returns its exact ready sandbox assignment.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent is missing, deleting, or invalid; with
    /// [`WaitPolicy::FirstPass`] also when the single pass fails or leaves the
    /// agent without a ready materialized sandbox.
    pub async fn ensure(&self, name: &str, wait: WaitPolicy) -> Result<ExecutionTarget, Error> {
        // A stopped agent runs nothing, so it is refused before anything is woken.
        let record = self.agents.get_by_name(name).await?;
        if record.agent.metadata.deletion_timestamp.is_some() {
            return Err(Error::Conflict);
        }
        record.reject_stopped()?;
        let record = self.convergence.converge(name, wait).await?;
        record.reject_stopped()?;
        target(record, name)
    }
}

/// Where a connection to a guest port goes: the guest's own loopback interface, as the port is usually served there.
const GUEST_LOOPBACK: &str = "127.0.0.1";

fn target(record: control_plane::AgentRecord, name: &str) -> Result<ExecutionTarget, Error> {
    let ready = record.agent.status.ready_condition();
    if !record.agent.status.is_ready() {
        let detail = ready.map_or_else(
            || "no Ready condition was reported".to_owned(),
            crate::Condition::summary,
        );
        return Err(Error::Invalid(format!("Agent {name:?} is not Ready: {detail}")));
    }
    let sandbox = record
        .agent
        .status
        .sandbox
        .filter(|assignment| assignment.id().is_some())
        .ok_or_else(|| Error::Invalid(format!("Agent {name:?} has no materialized sandbox")))?;
    Ok(ExecutionTarget {
        sandbox,
        operating_system: record.agent.spec.sandbox.platform.os,
    })
}
