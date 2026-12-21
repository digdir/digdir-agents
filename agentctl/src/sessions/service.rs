//! User-facing session operations coordinated with the reconciler.

use std::{cell::RefCell, collections::HashMap, rc::Rc, time::Duration};

use ::sandbox::SandboxHandle;
use tokio::sync::Notify;

use crate::{Error, control_plane, control_plane::WaitPolicy};

use super::{
    AgentSandboxes, ConversationMark, LifecycleState, NewSession, Session, SessionId, SessionName, SessionRequest,
    SessionRuntime, SharedStore, State, Turn, TurnSignals, Wakeup,
};

/// Ceiling for completion waiting after prompt submission.
const PROMPT_TIMEOUT_MAX: Duration = Duration::from_mins(30);

/// Polls durable activity while a caller waits for completion.
const ACTIVITY_POLL: Duration = Duration::from_millis(250);

/// Reads what the conversation gained while a caller waits for completion, for a turn ending the
/// harness does not report.
const CONVERSATION_POLL: Duration = Duration::from_secs(1);
/// How many failed reads of the conversation end a wait whose completion has settled.
const CONVERSATION_READS: u32 = 2;

/// Maximum time to wait for a newly launched harness to accept input.
const INPUT_READY_TIMEOUT: Duration = Duration::from_secs(15);
const INPUT_READY_POLL: Duration = Duration::from_millis(100);
const UPGRADE_SESSION_PASS_TIMEOUT: Duration = Duration::from_mins(1);
const UPGRADE_SANDBOX_INSPECTION_TIMEOUT: Duration = Duration::from_secs(5);

/// Sessions that block an upgrade and sessions that will restart without resumption.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct UpgradeReadiness {
    /// Active work or attachments that make the transition unsafe.
    pub blockers: Vec<String>,
    /// Quiescent sessions without a harness-native conversation to resume.
    pub warnings: Vec<String>,
}

/// Durable session registry whose effects are owned by the daemon controller.
pub struct Service {
    store: SharedStore,
    sandboxes: Rc<AgentSandboxes>,
    runtime: Rc<dyn SessionRuntime>,
    convergence: control_plane::Convergence,
    wakeup: Wakeup,
    /// Sessions with a delivery in flight, each with the signal its waiters
    /// sleep on. Two concurrent prompts would interleave their keystrokes in
    /// the harness's single input line, so deliveries are serialized per session.
    deliveries: RefCell<HashMap<SessionId, Rc<Notify>>>,
}

/// Marks one session busy delivering for as long as it lives; dropping it,
/// including on cancellation, releases the session and wakes the next sender.
struct Delivering<'a> {
    deliveries: &'a RefCell<HashMap<SessionId, Rc<Notify>>>,
    session: SessionId,
}

impl<'a> Delivering<'a> {
    async fn acquire(deliveries: &'a RefCell<HashMap<SessionId, Rc<Notify>>>, session: SessionId) -> Self {
        loop {
            let busy = {
                let mut map = deliveries.borrow_mut();
                if let Some(released) = map.get(&session) {
                    released.clone()
                } else {
                    map.insert(session, Rc::new(Notify::new()));
                    break;
                }
            };
            busy.notified().await;
        }
        Self { deliveries, session }
    }
}

impl Drop for Delivering<'_> {
    fn drop(&mut self) {
        if let Some(released) = self.deliveries.borrow_mut().remove(&self.session) {
            released.notify_waiters();
        }
    }
}

impl Service {
    /// Creates a session service over durable storage, agent sandboxes,
    /// agent convergence and the session controller.
    #[must_use]
    pub fn new(
        store: SharedStore,
        sandboxes: Rc<AgentSandboxes>,
        runtime: Rc<dyn SessionRuntime>,
        convergence: control_plane::Convergence,
        wakeup: Wakeup,
    ) -> Self {
        Self {
            store,
            sandboxes,
            runtime,
            convergence,
            wakeup,
            deliveries: RefCell::default(),
        }
    }

    /// Creates or gets one named session and waits until its driver is ready.
    ///
    /// `request` applies only when this call creates the session. Its harness,
    /// model and effort resolve in that order of precedence: the explicit
    /// request, then the selected installation's manifest defaults, then the
    /// harness's own defaults; the resolved values are recorded with the
    /// session. The initial prompt is handed to the harness at its first
    /// launch, so the harness starts working before this call returns.
    ///
    /// # Errors
    ///
    /// Returns an error when persistence fails, the agent is invalid, or an
    /// explicit selection conflicts with an existing session; with
    /// [`WaitPolicy::FirstPass`] also when the single agent pass fails.
    pub async fn ensure(
        &self,
        agent: &str,
        name: &SessionName,
        request: SessionRequest,
        wait: WaitPolicy,
    ) -> Result<Session, Error> {
        let (owner, session) = self.prepare(agent, name, request).await?;
        let converged = self.convergence.converge(agent, wait).await?;
        if converged.id != owner.id {
            // The agent was deleted and its name reused while this request waited.
            return Err(Error::Conflict);
        }
        converged.reject_stopped()?;
        // On a brand-new agent this is the first moment the answer exists.
        Self::reject_omitted_optional_harness(&converged, session.harness)?;
        self.wakeup.reconcile(session.id).await?;
        let session = self.store.get_session(session.id).await?;
        if session.status.lifecycle.state != LifecycleState::Running {
            return Err(session.not_running_error());
        }
        Ok(session)
    }

    /// Delivers a prompt to a session's harness, resuming it first when the session is Idle, and
    /// waiting for the resume when it is Resuming.
    ///
    /// With `wait`, snapshots the completed-turn counter before delivery and
    /// waits for it to advance with identical waiting activity in two consecutive
    /// polls, 250 ms apart. Work observed during settling requires another
    /// completion. This is a timing heuristic, not identification of an answer
    /// to this prompt. What the conversation gained since delivery adds what some
    /// harnesses do not report: a turn the operator interrupted, or that ended on
    /// an error, ends the wait, and a completion settled while input waits to start
    /// a turn of its own does not. It is read about once a second, and once more as
    /// a completion settles.
    /// Read the conversation separately with [`Self::turns`].
    ///
    /// In both modes delivery waits for input readiness. The runtime may establish
    /// readiness before the harness reports its first conversation. The completion
    /// timeout starts after submission; queuing, readiness and delivery are excluded.
    /// Activity is polled from the local database every 250 ms.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is archived, cannot be resumed, the harness has not
    /// become ready for input within a short grace period, the input cannot be
    /// delivered, the session fails mid-turn, or the wait exceeds `timeout`.
    pub async fn prompt(
        &self,
        agent: &str,
        name: &SessionName,
        prompt: &str,
        wait: bool,
        timeout: Option<Duration>,
    ) -> Result<(), Error> {
        if timeout.is_some_and(|timeout| timeout > PROMPT_TIMEOUT_MAX) {
            return Err(Error::Invalid(format!(
                "completion timeout must not exceed {}m",
                PROMPT_TIMEOUT_MAX.as_secs() / 60
            )));
        }
        let (session, sandbox) = self.open_running(agent, name).await?;
        let id = session.id;
        let delivering = Delivering::acquire(&self.deliveries, id).await;
        let session = self.ready_to_prompt(id, name, &sandbox).await?;
        let completed_before = session.status.reported.activity.turns;
        // Marked before delivery, so that the wait reads all the prompt adds and nothing before it.
        // Without a mark the wait still follows the harness's reports.
        let mark = if wait {
            self.runtime
                .mark_conversation(&session, &sandbox, prompt)
                .await
                .unwrap_or_else(|error| {
                    tracing::debug!(%error, session = %id, "could not mark the conversation to follow");
                    ConversationMark::default()
                })
        } else {
            ConversationMark::default()
        };
        self.runtime.prompt(&session, &sandbox, prompt).await?;
        drop(delivering);
        if !wait {
            return Ok(());
        }
        tokio::time::timeout(
            timeout.unwrap_or(PROMPT_TIMEOUT_MAX),
            self.wait_for_completion(id, name, &sandbox, completed_before, mark),
        ).await.map_err(|_| Error::Session(format!(
            "timed out waiting for session \"{name}\" to complete; the prompt was submitted; inspect turns before retrying"
        )))?
    }

    async fn wait_for_completion(
        &self,
        id: SessionId,
        name: &SessionName,
        sandbox: &SandboxHandle,
        mut completed_before: u64,
        mut mark: ConversationMark,
    ) -> Result<(), Error> {
        let mut settling = None;
        let mut follow_at = tokio::time::Instant::now() + CONVERSATION_POLL;
        // Reads of the conversation that failed since the completion settled.
        let mut unread = 0;
        loop {
            let current = self.store.get_session(id).await?;
            let activity = &current.status.reported.activity;
            // The harness's own report decides whether the turn ended, not the derived state: a
            // session whose agent turns unready for a moment reads Starting while its harness goes
            // on and finishes the turn.
            let waiting = match current.status.state {
                State::Failed => {
                    return Err(Error::Session(format!(
                        "Session \"{name}\" failed while waiting for turn completion: {}",
                        current.status.lifecycle.failure.as_deref().unwrap_or("unknown error")
                    )));
                }
                State::Idle => {
                    return Err(Error::Session(format!(
                        "Session \"{name}\" was stopped while waiting for turn completion"
                    )));
                }
                State::Archived => {
                    return Err(Error::Session(format!(
                        "Session \"{name}\" was archived while waiting for turn completion"
                    )));
                }
                State::Starting | State::Working | State::WaitingForInput | State::Archiving => {
                    activity.phase == super::Phase::Ready || activity.blocked.is_some()
                }
            };
            let now = tokio::time::Instant::now();
            if activity.turns > completed_before && waiting {
                if settling.as_ref() != Some(activity) {
                    settling = Some(activity.clone());
                    // Read again as soon as the completion has settled.
                    follow_at = now;
                } else if now >= follow_at {
                    // A harness can report input it queued behind the running turn as submitted at
                    // once, so the completion may be the running turn's. The conversation shows
                    // whether the input's own turn follows, and then when it ends.
                    follow_at = now + CONVERSATION_POLL;
                    match self.follow(&current, sandbox, &mut mark).await {
                        Some(signals) if !signals.pending => return Ok(()),
                        Some(_) => unread = 0,
                        // A read that failed, such as an exec into the sandbox, says nothing of
                        // queued input. It is tried once more before the report decides alone.
                        None => {
                            unread += 1;
                            if unread >= CONVERSATION_READS {
                                return Ok(());
                            }
                        }
                    }
                }
            } else {
                // A new turn can already be running when the previous completion
                // is observed. Its permission waits must not satisfy this wait.
                completed_before = completed_before.max(activity.turns);
                settling = None;
                unread = 0;
                if now >= follow_at {
                    follow_at = now + CONVERSATION_POLL;
                    // A turn that ended unreported, but that queued input follows, is not the end of
                    // the prompt's.
                    let signals = self.follow(&current, sandbox, &mut mark).await.unwrap_or_default();
                    if (signals.interrupted || signals.failed) && !signals.pending {
                        return Ok(());
                    }
                }
            }
            tokio::time::sleep(ACTIVITY_POLL).await;
        }
    }

    /// What the conversation shows about turns the harness may not report, or nothing when it
    /// cannot be read.
    async fn follow(
        &self,
        session: &Session,
        sandbox: &SandboxHandle,
        mark: &mut ConversationMark,
    ) -> Option<TurnSignals> {
        self.runtime
            .follow_conversation(session, sandbox, mark)
            .await
            .inspect_err(|error| {
                tracing::debug!(%error, session = %session.id, "could not follow the conversation");
            })
            .ok()
    }

    /// Waits for a report or runtime-observed input readiness. A harness may
    /// create its conversation only after input arrives, so the first prompt
    /// cannot depend on that conversation's start report.
    async fn ready_to_prompt(
        &self,
        id: SessionId,
        name: &SessionName,
        sandbox: &SandboxHandle,
    ) -> Result<Session, Error> {
        tokio::time::timeout(INPUT_READY_TIMEOUT, async {
            loop {
                let session = self.store.get_session(id).await?;
                match session.status.state {
                    State::Working | State::WaitingForInput => return Ok(session),
                    State::Idle | State::Archiving | State::Archived | State::Failed => {
                        return Err(session.not_running_error());
                    }
                    State::Starting => {
                        if self.runtime.input_ready(&session, sandbox).await? {
                            return self.record_input_ready(session).await;
                        }
                    }
                }
                tokio::time::sleep(INPUT_READY_POLL).await;
            }
        })
        .await
        .map_err(|_| Error::Session(format!("timed out waiting for session \"{name}\" to accept input")))?
    }

    /// Records that a starting session can take input, unless something else was applied since it
    /// was read, and returns the session as it is now. Either way the prompt goes ahead.
    async fn record_input_ready(&self, session: Session) -> Result<Session, Error> {
        // A conflict means the harness reported since the screen was read; the session read back
        // has what it reported, which the wait decides on as on any other turn.
        self.store
            .apply_evidence_at_version(
                session.id,
                session.status.reported.activity.version,
                super::Evidence::InputReady,
                time::OffsetDateTime::now_utc(),
            )
            .await?;
        self.store.get_session(session.id).await
    }

    /// Reads the session's conversation as ordered turns, optionally the last `last`.
    ///
    /// # Errors
    ///
    /// Returns an error when the session or its sandbox is unavailable or the
    /// conversation cannot be read.
    pub async fn turns(&self, agent: &str, name: &SessionName, last: Option<usize>) -> Result<Vec<Turn>, Error> {
        let session = self.visible(agent, name).await?;
        let owner = self.sandboxes.agent(session.agent_id).await?;
        owner.reject_stopped()?;
        let sandbox = self.sandboxes.open(&owner).await?;
        let session = self.store.get_session(session.id).await?;
        self.runtime.turns(&session, &sandbox, last).await
    }

    /// Starts a terminal showing a session, for agentd to relay to a client. An Idle session is resumed first and a
    /// resuming one waited for, as a prompt does. It never creates a session. Returns the session as it is then, and
    /// the sandbox the terminal runs in.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is archived, its agent is stopped, it cannot be resumed or the terminal
    /// cannot start.
    pub async fn attach(
        &self,
        agent: &str,
        name: &SessionName,
        size: ::sandbox::terminal::TerminalSize,
    ) -> Result<(Session, SandboxHandle, ::sandbox::terminal::StartedTerminalExecution), Error> {
        let (session, sandbox) = self.open_running(agent, name).await?;
        let terminal = self.runtime.terminal(&session, &sandbox, size).await?;
        Ok((session, sandbox, terminal))
    }

    /// Opens a session's sandbox to take input. An Idle session's harness is resumed first, as an
    /// attach resumes it, so a client without a terminal can go on with the conversation. A
    /// session already resuming is waited for: the controller runs one pass at a time per session,
    /// so the pass asked for here follows the one resuming the harness, whoever started it.
    async fn open_running(&self, agent: &str, name: &SessionName) -> Result<(Session, SandboxHandle), Error> {
        let mut session = self.visible(agent, name).await?;
        if session.is_archived() {
            return Err(session.archived_error());
        }
        let owner = self.sandboxes.agent(session.agent_id).await?;
        owner.reject_stopped()?;
        let state = session.status.lifecycle.state;
        if state == LifecycleState::Idle {
            self.store.activate_session(session.id).await?;
        }
        if matches!(state, LifecycleState::Idle | LifecycleState::Resuming) {
            self.wakeup.reconcile(session.id).await?;
            session = self.store.get_session(session.id).await?;
        }
        if session.status.lifecycle.state != LifecycleState::Running {
            return Err(session.not_running_error());
        }
        let sandbox = self.sandboxes.open(&owner).await?;
        Ok((session, sandbox))
    }

    /// Refuses a session on an optional installation this agent's sandbox does not carry.
    ///
    /// Reports the reason to the caller; the session reconciler enforces it. Before the sandbox is
    /// materialized nothing is known, so the decision is deferred to the next attach.
    fn reject_omitted_optional_harness(
        owner: &control_plane::AgentRecord,
        harness: crate::Harness,
    ) -> Result<(), Error> {
        let Some(installation) = owner.agent.spec.harness(harness) else {
            return Ok(());
        };
        let Some(crate::sandbox::Assignment::Materialized { harnesses, .. }) = &owner.agent.status.sandbox else {
            return Ok(());
        };
        if !installation.optional || harnesses.contains(&harness) {
            return Ok(());
        }
        Err(Error::Invalid(format!(
            "Agent {:?} declares harness {:?} as optional and it is not installed, because its \
             host login is absent; sign in on the host and the next agent convergence installs it",
            owner.agent.metadata.name,
            installation.kind.as_str()
        )))
    }

    async fn prepare(
        &self,
        agent: &str,
        name: &SessionName,
        request: SessionRequest,
    ) -> Result<(control_plane::AgentRecord, Session), Error> {
        let owner = self.sandboxes.agent_by_name(agent).await?;
        if owner.agent.metadata.deletion_timestamp.is_some() {
            return Err(Error::Conflict);
        }
        owner.reject_stopped()?;
        if let Some(harness) = request.harness
            && owner.agent.spec.harness(harness).is_none()
        {
            return Err(Error::Invalid(format!(
                "Agent {agent:?} does not declare harness {:?}",
                harness.as_str()
            )));
        }
        let existing = match self.visible(agent, name).await {
            Ok(session) => {
                if session.is_archived() {
                    return Err(Error::Invalid(format!(
                        "Session \"{name}\" is archived; unarchive it before attaching or prompting"
                    )));
                }
                reject_conflicting_selections(name, &session, &request)?;
                Some(session)
            }
            Err(Error::NotFound) => None,
            Err(error) => return Err(error),
        };
        let harness = match (&existing, request.harness) {
            (Some(session), _) => session.harness,
            (None, Some(harness)) => harness,
            (None, None) => {
                let spec = &owner.agent.spec;
                if spec.harnesses.is_empty() {
                    return Err(Error::Invalid(format!(
                        "Agent {agent:?} declares no harness, so it runs no sessions"
                    )));
                }
                spec.default_harness()
                    .ok_or_else(|| Error::Invalid(format!("Agent {agent:?} has no default harness")))?
                    .kind
            }
        };
        // Validated before the session is persisted: a session name is bound to its harness for the
        // life of the session, so a refused attempt must not leave the name claimed.
        Self::reject_omitted_optional_harness(&owner, harness)?;
        let session = if let Some(session) = existing {
            session
        } else {
            let installation = owner.agent.spec.harness(harness).ok_or_else(|| {
                Error::Invalid(format!(
                    "Agent {agent:?} does not declare harness {:?}",
                    harness.as_str()
                ))
            })?;
            if let Some(initial_prompt) = &request.initial_prompt {
                crate::harness::validate_initial_prompt(initial_prompt)?;
            }
            let new = NewSession {
                initial_prompt: request.initial_prompt,
                ..NewSession::resolved(installation.kind, request.model_selection, &installation.defaults)
            };
            self.store.ensure_session(agent, name, new).await?
        };
        if session.agent_id != owner.id {
            return Err(Error::Conflict);
        }
        self.store.activate_session(session.id).await?;
        Ok((owner, session))
    }

    /// Gets one durable session from the active agent incarnation.
    ///
    /// # Errors
    ///
    /// Returns an error when either resource is missing or persistent state cannot be read.
    pub async fn get(&self, agent: &str, name: &SessionName) -> Result<Session, Error> {
        self.visible(agent, name).await
    }

    /// Lists durable sessions, optionally scoped to one active agent incarnation.
    ///
    /// # Errors
    ///
    /// Returns an error when the scoped agent is missing or persistent state cannot be read.
    pub async fn list(&self, agent: Option<&str>) -> Result<Vec<Session>, Error> {
        let Some(agent) = agent else {
            return self.live_sessions().await;
        };
        self.sandboxes.agent_by_name(agent).await?;
        Ok(live(self.store.list_agent_sessions(agent).await?))
    }

    /// Releases one session: its harness is stopped and the session is removed.
    ///
    /// The request is recorded first, so a session that cannot be released yet
    /// stays marked and is retried by the session controller instead of leaving
    /// a harness running with nothing tracking it. The session is no longer
    /// listed or resolvable by name from the moment it is marked, and its name
    /// becomes available again once the harness is gone. Repeating the request
    /// while the release is still pending is safe.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent or session is missing, the request
    /// cannot be recorded, or the release pass fails; the marker survives a
    /// failed pass.
    pub async fn delete(&self, agent: &str, name: &SessionName) -> Result<(), Error> {
        let session = self.store.mark_session_deleting(agent, name).await?;
        self.wakeup.reconcile(session.id).await.map_err(|error| {
            Error::Session(format!(
                "Session \"{name}\" is marked for deletion and will be retried; stopping its harness failed: {error}"
            ))
        })
    }

    /// Archives or unarchives one session and returns it as recorded.
    ///
    /// Archiving stops the harness and keeps it stopped, once any turn in
    /// progress has ended; the session keeps its name and conversation.
    /// Unarchiving leaves it Idle, so the next attach resumes it. Repeating
    /// either is safe.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent or session is missing, the request
    /// cannot be recorded, or the pass fails; the request survives a failed pass.
    pub async fn set_archived(&self, agent: &str, name: &SessionName, archived: bool) -> Result<Session, Error> {
        let session = self.store.set_session_archived(agent, name, archived).await?;
        self.wakeup.reconcile(session.id).await?;
        self.store.get_session(session.id).await
    }

    /// Every session that is not being deleted. One already on its way out
    /// is gone as far as listings and upgrades are concerned.
    async fn live_sessions(&self) -> Result<Vec<Session>, Error> {
        Ok(live(self.store.list_all_sessions().await?))
    }

    /// Resolves a session a caller may still act on. A session marked for
    /// release is already gone as far as its name is concerned.
    async fn visible(&self, agent: &str, name: &SessionName) -> Result<Session, Error> {
        let session = self.store.get_agent_session(agent, name).await?;
        if session.is_deleting() {
            return Err(Error::NotFound);
        }
        Ok(session)
    }

    /// Lists active work and terminal attachments that must finish before an upgrade.
    ///
    /// # Errors
    ///
    /// Returns an error when the durable session or sandbox state cannot be inspected.
    pub async fn upgrade_readiness(&self) -> Result<UpgradeReadiness, Error> {
        tokio::time::timeout(UPGRADE_SESSION_PASS_TIMEOUT, self.inspect_upgrade_readiness())
            .await
            .map_err(|_| Error::Session("timed out checking sessions before upgrade".into()))?
    }

    async fn inspect_upgrade_readiness(&self) -> Result<UpgradeReadiness, Error> {
        let mut readiness = UpgradeReadiness::default();
        for session in self.live_sessions().await? {
            let label = format!("session/{}/{}", session.agent, session.name);
            // The harness's own state, so an archive waiting for a turn to end
            // still holds the upgrade back until it has.
            let state = session.status.harness_state();
            if state == State::Starting && session.status.reported.harness_session_id.is_some() {
                readiness.blockers.push(format!("{label} (starting)"));
                continue;
            }
            let Some(sandbox) = self.upgrade_sandbox(&session).await? else {
                if state == State::Starting {
                    readiness
                        .warnings
                        .push(format!("{label} will start a new conversation"));
                }
                continue;
            };
            let observation = self.runtime.observe(&session, &sandbox).await?;
            // A report of Working can outlast its turn, such as one that failed
            // without the harness saying so, so a quiet harness does not count.
            if state == State::Working
                && let super::runtime::Observation::Alive { idle_seconds, .. } = observation
                && super::reconciler::moved_recently(&session.status.reported.activity, idle_seconds)
            {
                readiness.blockers.push(format!("{label} (working)"));
                continue;
            }
            match observation {
                super::runtime::Observation::Alive { attached: true, .. } => {
                    readiness.blockers.push(format!("{label} (terminal attached)"));
                }
                super::runtime::Observation::Alive { attached: false, .. }
                    if session.status.reported.harness_session_id.is_none() =>
                {
                    readiness
                        .warnings
                        .push(format!("{label} will start a new conversation"));
                }
                super::runtime::Observation::Missing if state == State::Starting => {
                    readiness
                        .warnings
                        .push(format!("{label} will start a new conversation"));
                }
                super::runtime::Observation::Missing | super::runtime::Observation::Alive { .. } => {}
            }
        }
        Ok(readiness)
    }

    /// Stops quiescent session runtimes once after a software upgrade so normal
    /// reconciliation relaunches them with the current harness hooks.
    ///
    /// # Errors
    ///
    /// Returns an error, without clearing the caller-owned marker, when a
    /// running sandbox cannot be inspected or a session becomes attached.
    pub async fn relaunch_after_upgrade(&self) -> Result<(), Error> {
        tokio::time::timeout(UPGRADE_SESSION_PASS_TIMEOUT, self.relaunch_sessions())
            .await
            .map_err(|_| Error::Session("timed out relaunching sessions after upgrade".into()))?
    }

    async fn relaunch_sessions(&self) -> Result<(), Error> {
        // An archived session stays stopped, even one still finishing its last turn.
        for session in self
            .live_sessions()
            .await?
            .into_iter()
            .filter(|session| !session.is_archived())
        {
            let Some(sandbox) = self.upgrade_sandbox(&session).await? else {
                self.store.reset_session_launch_attempts(session.id).await?;
                continue;
            };
            match self.runtime.observe(&session, &sandbox).await? {
                super::runtime::Observation::Missing => {
                    self.store.activate_session(session.id).await?;
                }
                super::runtime::Observation::Alive { attached: true, .. } => {
                    return Err(Error::Session(format!(
                        "Session \"{}/{}\" became attached during upgrade",
                        session.agent, session.name
                    )));
                }
                super::runtime::Observation::Alive { attached: false, .. } => {
                    // Persist the relaunch request before removing an Idle runtime.
                    self.store.activate_session(session.id).await?;
                    self.runtime.stop(&session, &sandbox).await?;
                }
            }
            self.store.reset_session_launch_attempts(session.id).await?;
        }
        Ok(())
    }

    async fn upgrade_sandbox(&self, session: &Session) -> Result<Option<SandboxHandle>, Error> {
        let owner = self.sandboxes.agent(session.agent_id).await?;
        if !matches!(
            owner.agent.status.sandbox,
            Some(crate::sandbox::Assignment::Materialized { .. })
        ) {
            return Ok(None);
        }
        let opened = tokio::time::timeout(UPGRADE_SANDBOX_INSPECTION_TIMEOUT, self.sandboxes.open(&owner))
            .await
            .map_err(|_| {
                Error::Session(format!(
                    "timed out inspecting the sandbox for session \"{}\"",
                    session.name
                ))
            })?;
        let sandbox = match opened {
            Ok(sandbox) => sandbox,
            Err(Error::Sandbox(error)) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error),
        };
        if sandbox.snapshot().state == ::sandbox::SandboxState::Stopped {
            return Ok(None);
        }
        Ok(Some(sandbox))
    }
}

/// Leaves out sessions that are being deleted.
fn live(sessions: Vec<Session>) -> Vec<Session> {
    sessions.into_iter().filter(|session| !session.is_deleting()).collect()
}

/// An existing session keeps its recorded harness, model and effort; only an
/// explicit, differing request is an error, so a manifest default that changed
/// after creation never conflicts with relaunching or attaching.
fn reject_conflicting_selections(name: &SessionName, session: &Session, request: &SessionRequest) -> Result<(), Error> {
    if let Some(harness) = request.harness
        && harness != session.harness
    {
        return Err(Error::Invalid(format!(
            "Session \"{name}\" already uses harness {:?}, not {:?}",
            session.harness.as_str(),
            harness.as_str()
        )));
    }
    if let Some(conflict) = session.model_selection.conflict_with(&request.model_selection) {
        return Err(Error::Invalid(format!("Session \"{name}\" {conflict}")));
    }
    Ok(())
}
