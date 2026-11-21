//! Session runtime seam: how a harness is carried inside a sandbox.
//!
//! The runtime owns process lifecycle, terminal state, operator input and the
//! conversation record for a session. Tmux is the M0 Unix implementation;
//! nothing above this trait names tmux, panes, buffers or transcript files, so
//! a later Agent Host Protocol runtime can replace [`Tmux`] without touching
//! the reconciler, the session service, the control API, the CLI or persistence.

mod tmux;

pub use tmux::Tmux;

use ::sandbox::SandboxHandle;

use crate::{Error, harness};

use super::{LaunchToken, Session, Turn, TurnSignals};

/// Runtime-observed liveness and inactivity for a session.
///
/// The idle age is calculated against the guest clock so host/microVM skew
/// cannot make an active session look idle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Observation {
    /// The session's process is not present in the runtime.
    Missing,
    /// The session is present, with attachment and activity age.
    Alive {
        /// Whether a client terminal is attached.
        attached: bool,
        /// Seconds since the last terminal activity or transcript write.
        idle_seconds: u64,
    },
}

/// Where a launch belongs: where the harness reports activity, and what it can tell people about
/// where it runs.
#[derive(Clone, Copy, Debug)]
pub struct LaunchContext<'a> {
    /// The Platform API base URL reachable from the sandbox, where the harness reports activity.
    pub platform_api_url: &'a str,
    /// The agent's name.
    pub agent: &'a str,
    /// The directory on the host the agent was applied from.
    pub source_directory: &'a std::path::Path,
    /// The host machine's name.
    pub host: &'a str,
    /// Where the session starts: the agent's `spec.workingDirectory`, or the sandbox's working
    /// directory.
    pub working_directory: &'a str,
}

/// A point in a session's conversation, from which [`SessionRuntime::follow_conversation`] reads what
/// was added after it. The default reads nothing.
#[derive(Debug, Default)]
pub struct ConversationMark {
    /// The conversation file the offset is in. A harness that starts another conversation, such as
    /// after `/clear`, reports a new one.
    path: Option<String>,
    /// Bytes of the file read so far.
    offset: u64,
    /// What has been read so far, or `None` when the harness's conversation shows nothing its
    /// reports do not.
    tracker: Option<harness::TurnTracker>,
}

/// One harness session carried inside a sandbox.
///
/// Every method takes the materialized [`SandboxHandle`]; the runtime holds no
/// sandbox state of its own, mirroring how tmux is addressed per execution.
pub trait SessionRuntime {
    /// Observes runtime liveness, attachment and inactivity.
    fn observe<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
    ) -> ::sandbox::LocalFuture<'a, Result<Observation, Error>>;

    /// Starts the harness process for `session`.
    ///
    /// `resume` continues that harness-native conversation. `initial_prompt`
    /// is the first operator prompt of a fresh conversation, handed to the
    /// harness at launch so it starts working immediately; it is never
    /// combined with `resume`. `context` says where the launch belongs.
    fn start<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
        context: LaunchContext<'a>,
        token: &'a LaunchToken,
        resume: Option<&'a str>,
        initial_prompt: Option<&'a str>,
    ) -> ::sandbox::LocalFuture<'a, Result<(), Error>>;

    /// Stops a deliberately idle session.
    fn stop<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
    ) -> ::sandbox::LocalFuture<'a, Result<(), Error>>;

    /// Whether a running harness can accept input. Some harnesses do not create
    /// a conversation until the first prompt arrives.
    fn input_ready<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
    ) -> ::sandbox::LocalFuture<'a, Result<bool, Error>>;

    /// Submits `prompt` to the running harness as operator input.
    /// Completes submission before returning; the service serializes delivery
    /// and starts the completion timeout afterwards.
    fn prompt<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
        prompt: &'a str,
    ) -> ::sandbox::LocalFuture<'a, Result<(), Error>>;

    /// Reads the session's conversation so far as ordered turns, optionally
    /// limiting work and output to the last `last` complete turns.
    ///
    /// A conversation that has not produced a record yet is empty, not an error.
    fn turns<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
        last: Option<usize>,
    ) -> ::sandbox::LocalFuture<'a, Result<Vec<Turn>, Error>>;

    /// Marks where the session's conversation ends now, before `prompt` is delivered, so that
    /// [`Self::follow_conversation`] reads only what is added after it.
    fn mark_conversation<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
        prompt: &'a str,
    ) -> ::sandbox::LocalFuture<'a, Result<ConversationMark, Error>>;

    /// Reads what the session's conversation gained since `mark`, moves `mark` past it, and says
    /// what everything read since the mark shows about turns the harness did not report.
    fn follow_conversation<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
        mark: &'a mut ConversationMark,
    ) -> ::sandbox::LocalFuture<'a, Result<TurnSignals, Error>>;

    /// Starts a terminal showing the running session, for agentd to relay to a client. The client leaves by
    /// asking the Execution to terminate, which leaves the session running.
    fn terminal<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
        size: ::sandbox::terminal::TerminalSize,
    ) -> ::sandbox::LocalFuture<'a, Result<::sandbox::terminal::StartedTerminalExecution, Error>>;
}
