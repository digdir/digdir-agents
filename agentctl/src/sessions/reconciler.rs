//! At-least-once convergence of one durable session.

use std::{rc::Rc, time::Duration};

use ::sandbox::LocalFuture;

use crate::{Error, controller::Recheck};

use super::{
    Activity, AgentSandboxes, Applied, Evidence, LaunchRecord, LaunchState, LaunchToken, Lifecycle, LifecycleState,
    Phase, Session, SessionId, SessionRuntime, SharedStore, runtime::Observation,
};

/// A launch is considered healthy after surviving this long, resetting backoff.
const HEALTHY_AFTER_SECONDS: i64 = 60;

/// Longest wait between relaunches of a repeatedly exiting harness.
const MAX_BACKOFF_SECONDS: i64 = 600;

/// Stop an unattached harness after this long without terminal output,
/// transcript writes or reported activity.
const IDLE_AFTER_SECONDS: u64 = 30 * 60;

/// A turn whose terminal and transcript stay quiet this long is not waited for
/// when archiving or upgrading: the harness is stuck, gone, or was never
/// prompted. A working harness redraws its terminal every second or so.
const TURN_QUIET_SECONDS: u64 = 60;

/// How long after a launch, and how often, a harness that cannot take input yet is looked at
/// again. After that it is looked at on periodic passes.
const LAUNCH_READY_WINDOW: time::Duration = time::Duration::minutes(1);
const LAUNCH_READY_POLL: Duration = Duration::from_secs(1);
const LAUNCH_READY_POLL_MAX: Duration = Duration::from_secs(15);

/// Maximum time for a resumed harness to reach its empty input prompt.
const RESUME_READY_TIMEOUT: Duration = Duration::from_secs(15);
const RESUME_READY_POLL: Duration = Duration::from_millis(100);

/// Converges persistent sessions onto the tmux runtime in their agent's sandbox.
pub struct Reconciler {
    sessions: SharedStore,
    sandboxes: Rc<AgentSandboxes>,
    runtime: Rc<dyn SessionRuntime>,
    platform_api_url: String,
    /// This host's name, read once, for harnesses to name where they run.
    host: String,
}

impl Reconciler {
    /// Creates a session reconciler over durable state and the agent sandbox service.
    ///
    /// `platform_api_url` is the sandbox-reachable Platform API base URL handed
    /// to every harness launch.
    #[must_use]
    pub fn new(
        sessions: SharedStore,
        sandboxes: Rc<AgentSandboxes>,
        runtime: Rc<dyn SessionRuntime>,
        platform_api_url: String,
    ) -> Self {
        Self {
            sessions,
            sandboxes,
            runtime,
            platform_api_url,
            host: host_name(),
        }
    }

    /// Stops the harness of a session marked for release and then removes it.
    ///
    /// A sandbox that is gone, unmaterialized or stopped took the harness
    /// process with it, so there is nothing left to stop; anything else is an
    /// error, and the session stays marked until a later pass can release it.
    async fn release(&self, session: &Session) -> Result<(), Error> {
        if let Some(sandbox) = self.release_sandbox(session).await? {
            self.runtime.stop(session, &sandbox).await?;
        }
        self.sessions.finalize_session_deletion(session.id).await
    }

    /// The sandbox still holding this session's harness, if one does.
    async fn release_sandbox(&self, session: &Session) -> Result<Option<::sandbox::SandboxHandle>, Error> {
        let agent = match self.sandboxes.agent(session.agent_id).await {
            Ok(agent) => agent,
            Err(Error::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        if agent.agent.metadata.deletion_timestamp.is_some()
            || !matches!(
                agent.agent.status.sandbox,
                Some(crate::sandbox::Assignment::Materialized { .. })
            )
        {
            return Ok(None);
        }
        let sandbox = match self.sandboxes.open(&agent).await {
            Ok(sandbox) => sandbox,
            Err(Error::Sandbox(error)) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error),
        };
        if sandbox.snapshot().state == ::sandbox::SandboxState::Stopped {
            return Ok(None);
        }
        Ok(Some(sandbox))
    }

    /// Stops the harness of an archived session and keeps it stopped.
    ///
    /// A turn in progress is waited for, so archiving never cuts one short; a
    /// later pass retries. A turn waiting for approval is not waited for, as
    /// nobody answers an archived session. A sandbox that is gone, stopped or
    /// unmaterialized has no harness left to stop.
    async fn converge_archive(&self, session: &Session) -> Result<Lifecycle, Error> {
        if session.status.lifecycle.state == LifecycleState::Archived && session.status.lifecycle.failure.is_none() {
            return Ok(Lifecycle::archived());
        }
        if let Some(sandbox) = self.release_sandbox(session).await? {
            if self.mid_turn(session, &sandbox).await? {
                return Ok(session.status.lifecycle.clone());
            }
            self.runtime.stop(session, &sandbox).await?;
        }
        self.sessions.reset_session_launch_attempts(session.id).await?;
        Ok(Lifecycle::archived())
    }

    /// Whether the harness is visibly working on a turn: it is working and not blocked on the
    /// operator, or cannot take input yet, is still running, and its terminal or transcript
    /// moved recently. The activity alone can be stale, for example after a crash.
    ///
    /// The harness's own report decides, not the derived state, which reads
    /// Archived once an earlier archive pass has failed.
    async fn mid_turn(&self, session: &Session, sandbox: &::sandbox::SandboxHandle) -> Result<bool, Error> {
        let activity = &session.status.reported.activity;
        if !matches!(activity.phase, Phase::Working | Phase::Launching | Phase::Unknown) || activity.blocked.is_some() {
            return Ok(false);
        }
        let Observation::Alive { idle_seconds, .. } = self.runtime.observe(session, sandbox).await? else {
            return Ok(false);
        };
        Ok(moved_recently(&session.status.reported.activity, idle_seconds))
    }

    /// Settles a session unarchived before its archive could stop the harness:
    /// a harness still running is adopted, otherwise the session is Idle.
    /// Nothing is launched until the next attach.
    async fn settle_unarchived(&self, session: &Session) -> Result<Lifecycle, Error> {
        if let Some(sandbox) = self.release_sandbox(session).await?
            && matches!(
                self.runtime.observe(session, &sandbox).await?,
                Observation::Alive { .. }
            )
        {
            return Ok(Lifecycle::running());
        }
        Ok(Lifecycle::idle())
    }

    async fn converge(&self, session: &Session) -> Result<Lifecycle, Error> {
        if session.activation_generation == session.observed_activation_generation {
            // An unarchived session stays stopped, like an Idle one, until it is attached.
            match (&session.status.lifecycle.state, &session.status.lifecycle.failure) {
                (LifecycleState::Idle, _) | (LifecycleState::Archived, None) => return Ok(Lifecycle::idle()),
                (LifecycleState::Archived, Some(_)) => return self.settle_unarchived(session).await,
                _ => {}
            }
        }
        let agent = self.sandboxes.agent(session.agent_id).await?;
        // A stopped agent's harnesses stop with its VM. The session is Idle, as after
        // inactivity, so the next attach after a start resumes its conversation.
        // A recorded stop counts too: a start may already be asked for while the
        // stop waits for its sessions to see it.
        if agent.agent.spec.is_stopped() || agent.agent.status.is_stopped() {
            self.sessions.reset_session_launch_attempts(session.id).await?;
            return Ok(Lifecycle::idle());
        }
        // The hold keeps a harness from being launched. A running session is looked at first, so that
        // an agent which turns unready for a moment, such as when a version probe is slow, does not
        // take it out of Running and refuse its prompts. A resume waits for the agent, as a launch does.
        let held = launch_blocked(&agent, session);
        if let Some(held) = held
            .as_ref()
            .filter(|_| session.status.lifecycle.state != LifecycleState::Running)
        {
            return Ok(held.clone());
        }
        let sandbox = match self.sandboxes.open(&agent).await {
            Ok(sandbox) => sandbox,
            Err(error) => return held.ok_or(error),
        };
        let platform = &sandbox.snapshot().image.platform;
        // TODO: Generalize the session runtime when a concrete non-Linux driver establishes its required contract.
        if platform.os != "linux" {
            return Err(Error::Session(format!(
                "tmux sessions require a Linux sandbox, but the materialized platform is {:?}",
                platform.os
            )));
        }
        let sandbox_id = sandbox.snapshot().id.to_string();
        let launch = match self.sessions.session_launch_state(session.id).await {
            Ok(launch) => launch,
            Err(error) => return held.ok_or(error),
        };
        let now = time::OffsetDateTime::now_utc().unix_timestamp();

        let observation = match self.runtime.observe(session, &sandbox).await {
            Ok(observation) => observation,
            Err(error) => return held.ok_or(error),
        };
        if let Observation::Alive { attached, idle_seconds } = observation {
            if !attached
                && effective_idle_seconds(&session.status.reported.activity, idle_seconds, now) >= IDLE_AFTER_SECONDS
            {
                self.runtime.stop(session, &sandbox).await?;
                self.sessions.reset_session_launch_attempts(session.id).await?;
                return Ok(Lifecycle::idle());
            }
            if let Some(state) = &launch
                && state.attempts > 0
                && now - state.launched_at >= HEALTHY_AFTER_SECONDS
            {
                self.sessions.reset_session_launch_attempts(session.id).await?;
            }
            self.confirm_input(session, launch.as_ref(), &sandbox_id, &sandbox)
                .await?;
            return Ok(Lifecycle::running());
        }
        if let Some(held) = held {
            return Ok(held);
        }

        let mut attempts = 0;
        let mut resume = session.status.reported.harness_session_id.clone();
        if let Some(state) = launch {
            if state.sandbox == sandbox_id {
                attempts = state.attempts;
                let wait = backoff_seconds(attempts);
                if attempts > 0 && now < state.launched_at + wait {
                    return Ok(Lifecycle::failed(format!(
                        "harness exited; relaunching after up to {wait}s of backoff"
                    )));
                }
            } else {
                // The sandbox was replaced, and the harness conversation state
                // lived inside it. Start a fresh conversation instead of
                // resuming an ID whose files no longer exist.
                resume = None;
                attempts = 0;
                self.sessions.clear_session_report(session.id).await?;
            }
        }
        self.launch(
            session,
            &agent,
            &sandbox,
            LaunchRecord {
                token: LaunchToken::generate(),
                sandbox: sandbox_id,
                launched_at: now,
                attempts: attempts + 1,
            },
            resume.as_deref(),
        )
        .await
    }

    /// Consumes the first prompt before launch; recovery never replays it.
    async fn launch(
        &self,
        session: &Session,
        agent: &crate::control_plane::AgentRecord,
        sandbox: &::sandbox::SandboxHandle,
        record: LaunchRecord,
        resume: Option<&str>,
    ) -> Result<Lifecycle, Error> {
        let token = record.token.clone();
        let initial_prompt = self.sessions.record_session_launch(session.id, record).await?;
        if resume.is_some() {
            self.sessions
                .update_session_lifecycle(session.id, Lifecycle::resuming(), session.activation_generation)
                .await?;
        }
        self.runtime
            .start(
                session,
                sandbox,
                super::LaunchContext {
                    platform_api_url: &self.platform_api_url,
                    agent: &agent.agent.metadata.name,
                    source_directory: &agent.source_directory,
                    host: &self.host,
                    working_directory: agent.agent.spec.working_directory.as_ref().map_or(
                        crate::sandbox::platform::WORKING_DIRECTORY,
                        ::sandbox::SandboxPath::as_str,
                    ),
                },
                &token,
                resume,
                initial_prompt.as_deref().filter(|_| resume.is_none()),
            )
            .await?;
        if resume.is_some() {
            self.wait_for_resumed_input(session, sandbox).await?;
        }
        Ok(Lifecycle::running())
    }

    /// Records that the harness can take input once the runtime says so, and returns whether it
    /// can. Applied only while nothing else was applied since the activity was read.
    async fn record_input_ready(&self, id: SessionId, sandbox: &::sandbox::SandboxHandle) -> Result<bool, Error> {
        loop {
            let current = self.sessions.get_session(id).await?;
            let activity = &current.status.reported.activity;
            if activity.phase == Phase::Ready || activity.blocked.is_some() {
                return Ok(true);
            }
            if !self.runtime.input_ready(&current, sandbox).await.unwrap_or(false) {
                return Ok(false);
            }
            match self
                .sessions
                .apply_evidence_at_version(
                    id,
                    activity.version,
                    Evidence::InputReady,
                    time::OffsetDateTime::now_utc(),
                )
                .await?
            {
                Applied::Applied(_) | Applied::Duplicate => return Ok(true),
                // Something was reported since. Decide again on what it changed.
                Applied::Conflict => {}
            }
        }
    }

    /// Records whether a live harness takes input: a resumed one must, before it counts as
    /// running again, and a launch that cannot yet is looked at again soon, as `recheck` says.
    async fn confirm_input(
        &self,
        session: &Session,
        launch: Option<&LaunchState>,
        sandbox_id: &str,
        sandbox: &::sandbox::SandboxHandle,
    ) -> Result<(), Error> {
        if session.status.lifecycle.state == LifecycleState::Resuming {
            let state = launch.ok_or_else(|| Error::Session("resumed harness has no launch record".into()))?;
            if state.sandbox != sandbox_id {
                return Err(Error::Session("resumed harness belongs to a replaced sandbox".into()));
            }
            return self.wait_for_resumed_input(session, sandbox).await;
        }
        let activity = &session.status.reported.activity;
        if matches!(activity.phase, Phase::Launching | Phase::Unknown) {
            self.record_input_ready(session.id, sandbox).await?;
        }
        Ok(())
    }

    async fn wait_for_resumed_input(&self, session: &Session, sandbox: &::sandbox::SandboxHandle) -> Result<(), Error> {
        let waiting = async {
            loop {
                if self.record_input_ready(session.id, sandbox).await? {
                    return Ok(());
                }
                tokio::time::sleep(RESUME_READY_POLL).await;
            }
        };
        if let Ok(result) = tokio::time::timeout(RESUME_READY_TIMEOUT, waiting).await {
            return result;
        }
        let current = self.sessions.get_session(session.id).await?;
        self.runtime.stop(&current, sandbox).await?;
        let error = Error::Session(format!(
            "resumed harness did not become ready for input within {} seconds",
            RESUME_READY_TIMEOUT.as_secs()
        ));
        self.sessions
            .update_session_lifecycle(
                session.id,
                Lifecycle::failed(error.to_string()),
                session.activation_generation,
            )
            .await?;
        Err(error)
    }
}

impl crate::controller::Reconcile<SessionId> for Reconciler {
    fn reconcile(&self, id: SessionId) -> LocalFuture<'_, Result<Recheck, Error>> {
        Box::pin(async move { self.reconcile_session(id).await })
    }
}

impl Reconciler {
    /// When to look at a session again: soon while a recent launch cannot take input yet, since
    /// nothing wakes the reconciler when the harness's input loop comes up, and a harness that
    /// reports nothing before its first prompt would read Starting until the next
    /// periodic pass. The wait is half the launch's age, so a harness that is slow to start costs
    /// a few passes, not one a second. It ends no later than the time a launch prompt has to start
    /// its turn, since readiness counts from then on.
    async fn recheck(&self, id: SessionId) -> Result<Recheck, Error> {
        let session = self.sessions.get_session(id).await?;
        let activity = &session.status.reported.activity;
        if session.status.lifecycle.state != LifecycleState::Running || activity.phase != Phase::Launching {
            return Ok(Recheck::Periodically);
        }
        let now = time::OffsetDateTime::now_utc();
        let age = activity.phase_since.map_or(time::Duration::ZERO, |since| now - since);
        if age >= LAUNCH_READY_WINDOW {
            return Ok(Recheck::Periodically);
        }
        let half = Duration::try_from(age / 2).unwrap_or(Duration::ZERO);
        let delay = half.clamp(LAUNCH_READY_POLL, LAUNCH_READY_POLL_MAX);
        let prompt_window = activity
            .launch_prompt_window(now)
            .and_then(|window| Duration::try_from(window).ok());
        Ok(Recheck::After(prompt_window.map_or(delay, |window| delay.min(window))))
    }

    /// Converges one session and records its lifecycle.
    async fn reconcile_session(&self, id: SessionId) -> Result<Recheck, Error> {
        let session = match self.sessions.get_session(id).await {
            Ok(session) => session,
            Err(Error::NotFound) => return Ok(Recheck::Periodically),
            Err(error) => return Err(error),
        };
        if session.is_deleting() {
            return self.release(&session).await.map(|()| Recheck::Periodically);
        }
        let converged = if session.is_archived() {
            self.converge_archive(&session).await
        } else {
            self.converge(&session).await
        };
        match converged {
            Ok(lifecycle) => {
                self.sessions
                    .update_session_lifecycle(session.id, lifecycle, session.activation_generation)
                    .await?;
                self.recheck(id).await
            }
            Err(error) => {
                let current = self.sessions.get_session(session.id).await?;
                let lifecycle = if current.is_archived() {
                    // A failed archive stays archived, so unarchiving never relaunches the harness.
                    Lifecycle::archived_with(error.to_string())
                } else if current.status.lifecycle.state == LifecycleState::Resuming {
                    Lifecycle::resuming_with(error.to_string())
                } else {
                    Lifecycle::failed(error.to_string())
                };
                self.sessions
                    .update_session_lifecycle(session.id, lifecycle, session.activation_generation)
                    .await?;
                Err(error)
            }
        }
    }
}

/// Whether a running harness's terminal, transcript or reports moved recently
/// enough that a turn it reports may still be in progress.
pub(super) fn moved_recently(activity: &Activity, runtime_idle_seconds: u64) -> bool {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    effective_idle_seconds(activity, runtime_idle_seconds, now) < TURN_QUIET_SECONDS
}

/// Seconds a session has been inactive, taking the smaller of runtime
/// inactivity (terminal or transcript) and time since the last reported event.
fn effective_idle_seconds(activity: &Activity, runtime_idle_seconds: u64, now: i64) -> u64 {
    activity.last_event_at.map_or(runtime_idle_seconds, |at| {
        let since_event = u64::try_from((now - at.unix_timestamp()).max(0)).unwrap_or(u64::MAX);
        runtime_idle_seconds.min(since_event)
    })
}

/// Seconds to wait after launch attempt `attempts` before relaunching.
fn backoff_seconds(attempts: u32) -> i64 {
    if attempts == 0 {
        return 0;
    }
    let exponent = (attempts - 1).min(6);
    let wait = 10_i64 << exponent;
    if wait > MAX_BACKOFF_SECONDS {
        MAX_BACKOFF_SECONDS
    } else {
        wait
    }
}

/// This host's name, read through native OS APIs, for a launched harness to name where it runs.
fn host_name() -> String {
    match whoami::hostname() {
        Ok(name) if !name.is_empty() => name,
        Ok(_) => "unknown".to_owned(),
        Err(error) => {
            tracing::warn!(%error, "could not determine host name");
            "unknown".to_owned()
        }
    }
}

/// Holds a session short of launching while its agent cannot run it.
///
/// The image ships every harness binary, so launching one convergence never installed starts a
/// process that sits at a login prompt nobody can answer and reports the session as running.
fn launch_blocked(agent: &crate::control_plane::AgentRecord, session: &Session) -> Option<Lifecycle> {
    let installed = agent
        .agent
        .status
        .sandbox
        .as_ref()
        .and_then(crate::sandbox::Assignment::installed_harnesses);
    let name = &agent.agent.metadata.name;
    let reason = if agent.agent.metadata.deletion_timestamp.is_some() {
        format!("Agent {name:?} is being deleted")
    } else if !agent.agent.status.is_ready() {
        // Says why, such as a guest that stopped responding.
        agent.agent.status.ready_condition().map_or_else(
            || format!("Agent {name:?} is not ready"),
            |ready| format!("Agent {name:?} is not ready: {}", ready.detail().trim_end()),
        )
    } else if !installed.is_some_and(|installed| installed.contains(&session.harness)) {
        format!(
            "Agent {:?} does not carry harness {:?}; sign in on the host and the next agent \
             convergence installs it",
            agent.agent.metadata.name,
            session.harness.as_str()
        )
    } else {
        return None;
    };
    Some(if session.status.lifecycle.state == LifecycleState::Resuming {
        Lifecycle::resuming_with(reason)
    } else {
        Lifecycle::starting(reason)
    })
}

#[cfg(test)]
mod tests {
    use super::{Activity, effective_idle_seconds};

    #[test]
    fn idle_age_is_the_terminal_age_until_the_harness_reports_activity() {
        assert_eq!(effective_idle_seconds(&Activity::default(), 1_900, 10_000), 1_900);
    }

    #[test]
    fn idle_age_is_the_fresher_of_terminal_and_reported_activity() {
        let reported = Activity {
            last_event_at: Some(time::OffsetDateTime::from_unix_timestamp(9_940).expect("timestamp")),
            ..Activity::default()
        };
        assert_eq!(
            effective_idle_seconds(&reported, 1_900, 10_000),
            60,
            "a recent report counts as activity"
        );
        assert_eq!(
            effective_idle_seconds(&reported, 5, 10_000),
            5,
            "terminal output counts too"
        );
        // A report stamped ahead of the daemon clock never yields a negative age.
        assert_eq!(effective_idle_seconds(&reported, 30, 9_000), 0);
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(super::backoff_seconds(0), 0);
        assert_eq!(super::backoff_seconds(1), 10);
        assert_eq!(super::backoff_seconds(2), 20);
        assert_eq!(super::backoff_seconds(5), 160);
        assert_eq!(super::backoff_seconds(7), super::MAX_BACKOFF_SECONDS);
        assert_eq!(super::backoff_seconds(u32::MAX), super::MAX_BACKOFF_SECONDS);
    }
}
