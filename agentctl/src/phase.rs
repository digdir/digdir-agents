//! How a client reads an agent's state from its typed status, so every client names it the same way.

use sandbox::progress::{OperationStatus, Progress};
use time::OffsetDateTime;

use crate::{Agent, Condition, ConditionStatus, FailureKind};

/// The state of an agent as a person reads it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    /// The agent is being deleted.
    Terminating,
    /// The agent is stopped and its sandbox is down.
    Stopped,
    /// The agent was asked to stop and its sandbox is stopping.
    Stopping,
    /// The agent's sandbox is stopping so that it can start again.
    Restarting,
    /// The agent was asked to run and its sandbox is starting.
    Starting,
    /// The guest stopped answering.
    Unresponsive,
    /// Nothing is provisioned until the volumes the agent mounts have a copy.
    Waiting,
    /// The last pass failed in a way that retrying does not fix.
    Failed,
    /// The last pass failed and is retried.
    Retrying,
    /// A pass is provisioning the agent.
    Provisioning,
    /// No pass has run yet.
    Pending,
    /// The agent is ready for sessions.
    Ready,
}

impl Phase {
    /// The phase as a word.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Terminating => "Terminating",
            Self::Stopped => "Stopped",
            Self::Stopping => "Stopping",
            Self::Restarting => "Restarting",
            Self::Starting => "Starting",
            Self::Unresponsive => "Unresponsive",
            Self::Waiting => "Waiting",
            Self::Failed => "Failed",
            Self::Retrying => "Retrying",
            Self::Provisioning => "Provisioning",
            Self::Pending => "Pending",
            Self::Ready => "Ready",
        }
    }
}

/// What a client shows beside the phase.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Detail<'a> {
    /// Nothing.
    None,
    /// The Ready condition's message.
    Message(String),
    /// The pass in progress, which a client summarizes as it shows progress.
    Progress(&'a Progress),
    /// The messages of the conditions a Ready agent falls short on, such as a GitHub account it could not clone with.
    Shortfalls(Vec<&'a str>),
}

/// An agent's phase, what to show beside it and since when.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reading<'a> {
    /// The phase.
    pub phase: Phase,
    /// What to show beside it.
    pub detail: Detail<'a>,
    /// The detail says why the agent failed, and its cause is at its end.
    pub failure: bool,
    /// When the agent entered the phase, when known.
    pub since: Option<OffsetDateTime>,
}

/// Reads an agent's phase from its typed status: deletion first, then the class of the last failure, the pass in
/// progress and readiness.
///
/// A failure holds while its generation is current, so an agent that is retrying stays Retrying through each retry,
/// and its time in the phase is how long `Ready` has been in its current state. A pass for a newer generation is
/// provisioning the change, and its time in the phase is the pass's own.
#[must_use]
pub fn read(agent: &Agent) -> Reading<'_> {
    let reading = |phase, detail, since| Reading {
        phase,
        detail,
        failure: false,
        since,
    };
    let failed = |phase, detail, since| Reading {
        failure: true,
        ..reading(phase, detail, since)
    };
    if let Some(deleted) = agent.metadata.deletion_timestamp {
        return reading(Phase::Terminating, Detail::None, Some(deleted));
    }
    let ready = agent.status.ready_condition();
    let entered = ready.and_then(|ready| ready.last_transition_time);
    let message = || Detail::Message(ready.map_or_else(String::new, |ready| ready.detail().trim_end().to_owned()));
    let failure = agent
        .status
        .failure
        .filter(|_| agent.status.observed_generation == agent.metadata.generation);
    let changing = if agent.spec.is_stopped() {
        if !stop_pending(agent) {
            return reading(Phase::Stopped, Detail::None, entered);
        }
        // A failed stop reads as Retrying below, like any other failed pass.
        failure.is_none().then_some(Phase::Stopping)
    } else if agent.restart_pending() {
        // Until its sandbox has stopped; a failed stop reads as Retrying below.
        failure.is_none().then_some(Phase::Restarting)
    } else {
        // A running agent recorded stopped, as a start or a restart leaves it, starts next.
        ready
            .is_some_and(|ready| {
                [Condition::REASON_STARTING, Condition::REASON_STOPPED].contains(&ready.reason.as_str())
            })
            .then_some(Phase::Starting)
    };
    if let Some(phase) = changing {
        let detail = provisioning(agent).map_or(Detail::None, Detail::Progress);
        return reading(phase, detail, entered);
    }
    // Retried like any transient failure, but nothing reaches the guest until it responds again.
    if agent.status.unresponsive().is_some() {
        return failed(Phase::Unresponsive, message(), entered);
    }
    // Nothing is provisioned until the volumes it mounts have a copy, so it says which and why.
    if failure.is_none() && ready.is_some_and(|ready| ready.reason == Condition::REASON_WAITING_FOR_VOLUMES) {
        return reading(Phase::Waiting, message(), entered);
    }
    match (failure, provisioning(agent)) {
        (Some(FailureKind::Invalid), _) => failed(Phase::Failed, message(), entered),
        (Some(FailureKind::Transient), Some(progress)) => reading(Phase::Retrying, Detail::Progress(progress), entered),
        (Some(FailureKind::Transient), None) => failed(Phase::Retrying, message(), entered),
        (None, Some(progress)) => reading(
            Phase::Provisioning,
            Detail::Progress(progress),
            Some(pass_started(progress)),
        ),
        (None, None) => match ready.map(|ready| ready.status) {
            None => reading(Phase::Pending, Detail::None, None),
            Some(ConditionStatus::True) => {
                let shortfalls = Condition::shortfalls(&agent.status.conditions)
                    .map(|condition| condition.message.as_str())
                    .collect::<Vec<_>>();
                let detail = if shortfalls.is_empty() {
                    Detail::None
                } else {
                    Detail::Shortfalls(shortfalls)
                };
                reading(Phase::Ready, detail, entered)
            }
            Some(_) => failed(Phase::Starting, message(), entered),
        },
    }
}

/// Whether the agent was asked to stop and no pass for that generation has recorded it stopped yet.
#[must_use]
pub fn stop_pending(agent: &Agent) -> bool {
    agent.spec.is_stopped()
        && !(agent.status.observed_generation == agent.metadata.generation && agent.status.is_stopped())
}

/// The agent's pass while it is running.
#[must_use]
pub fn provisioning(agent: &Agent) -> Option<&Progress> {
    let progress = &agent.status.progress.as_ref()?.progress;
    (*progress.status() == OperationStatus::Running).then_some(progress)
}

/// When a pass started: before the phase in progress by the time its finished phases took.
fn pass_started(progress: &Progress) -> OffsetDateTime {
    let finished = progress.finished().iter().map(|phase| phase.elapsed_ms).sum::<u64>();
    let end = progress
        .current()
        .map_or_else(OffsetDateTime::now_utc, |phase| phase.started_at);
    end - time::Duration::milliseconds(i64::try_from(finished).unwrap_or(i64::MAX))
}
