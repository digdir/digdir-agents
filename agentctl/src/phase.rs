//! What a client shows beside an agent's [`AgentPhase`], so every client explains it the same way.

use sandbox::progress::{OperationStatus, Progress};
use time::OffsetDateTime;

use crate::{Agent, AgentPhase, Condition};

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
    /// The phase, as [`Agent::phase`] gives it.
    pub phase: AgentPhase,
    /// What to show beside it.
    pub detail: Detail<'a>,
    /// The detail explains why the agent is not ready, and its cause is at its end.
    pub failure: bool,
    /// When the agent entered the phase, when known.
    pub since: Option<OffsetDateTime>,
}

/// Reads an agent's phase with the detail beside it and when the agent entered it.
///
/// The time in the phase is how long `Ready` has been in its current state, except while a pass provisions a change,
/// when it is the pass's own.
#[must_use]
pub fn read(agent: &Agent) -> Reading<'_> {
    let phase = agent.phase();
    let reading = |detail, since| Reading {
        phase,
        detail,
        failure: false,
        since,
    };
    let failed = |detail, since| Reading {
        failure: true,
        ..reading(detail, since)
    };
    let ready = agent.status.ready_condition();
    let entered = ready.and_then(|ready| ready.last_transition_time);
    let message = || Detail::Message(ready.map_or_else(String::new, |ready| ready.detail().trim_end().to_owned()));
    let pass = provisioning(agent);
    let progress = || pass.map_or(Detail::None, Detail::Progress);
    match phase {
        AgentPhase::Terminating => reading(Detail::None, agent.metadata.deletion_timestamp),
        AgentPhase::Stopped => reading(Detail::None, entered),
        // Starting a stopped sandbox shows the pass; a sandbox that is up but not ready yet says why.
        AgentPhase::Starting if ready.is_some_and(|ready| !starting(ready)) => failed(message(), entered),
        // A retry under way shows its pass, and between retries the last failure says why.
        AgentPhase::Retrying if pass.is_none() => failed(message(), entered),
        AgentPhase::Starting | AgentPhase::Stopping | AgentPhase::Restarting | AgentPhase::Retrying => {
            reading(progress(), entered)
        }
        AgentPhase::Unresponsive | AgentPhase::Failed => failed(message(), entered),
        // Nothing is provisioned until the volumes it mounts have a copy, so it says which and why.
        AgentPhase::Waiting => reading(message(), entered),
        AgentPhase::Provisioning => reading(progress(), pass.map(pass_started).or(entered)),
        AgentPhase::Pending | AgentPhase::Unknown => reading(Detail::None, None),
        AgentPhase::Ready => {
            let shortfalls = Condition::shortfalls(&agent.status.conditions)
                .map(|condition| condition.message.as_str())
                .collect::<Vec<_>>();
            let detail = if shortfalls.is_empty() {
                Detail::None
            } else {
                Detail::Shortfalls(shortfalls)
            };
            reading(detail, entered)
        }
    }
}

/// Whether a `Ready` condition records a start under way, or a stop that a start comes after.
fn starting(ready: &Condition) -> bool {
    [Condition::REASON_STARTING, Condition::REASON_STOPPED].contains(&ready.reason.as_str())
}

/// The agent's pass while it is running.
fn provisioning(agent: &Agent) -> Option<&Progress> {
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
