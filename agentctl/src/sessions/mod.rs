//! Durable, runtime-driven sessions owned by the agent daemon.

mod activity;
mod controller;
mod reconciler;
mod runtime;
mod sandboxes;
mod service;
mod transcript;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{AgentId, Error, Harness, ModelSelection};

pub use crate::controller::Reconcile;
pub use activity::{Activity, Blocker, BlockerKind, Evidence, Outcome, Phase, TurnEnd};
pub use controller::{AgentNotifier, Controller, ErrorHandler, Wakeup};
pub use reconciler::Reconciler;
pub use runtime::{ConversationMark, LaunchContext, Observation, SessionRuntime, Tmux};
pub use sandboxes::AgentSandboxes;
pub use service::{Service, UpgradeReadiness};
pub use transcript::{Message, Part, Question, QuestionOption, Role, Turn, TurnSignals};

/// Immutable identity of one session incarnation.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct SessionId(Uuid);

impl SessionId {
    pub(crate) fn generate() -> Self {
        Self(Uuid::new_v4())
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::str::FromStr for SessionId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self)
    }
}

/// Validated persistent name of one session.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionName(String);

impl SessionName {
    /// Creates a validated session name.
    ///
    /// # Errors
    ///
    /// Returns an error unless the name is 1–64 portable ASCII characters.
    pub fn new(value: impl Into<String>) -> Result<Self, Error> {
        let value = value.into();
        if value.is_empty()
            || value.len() > 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(Error::Invalid(
                "Session name must be 1-64 ASCII letters, digits, '-' or '_'".into(),
            ));
        }
        Ok(Self(value))
    }

    /// Returns the name as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SessionName {
    type Error = Error;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<SessionName> for String {
    fn from(value: SessionName) -> Self {
        value.0
    }
}

impl std::fmt::Display for SessionName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Lifecycle state observed by the session reconciler: whether the harness
/// process is meant to be, and is, running.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LifecycleState {
    /// The session has not yet reached a running harness.
    #[default]
    Starting,
    /// A resumed harness is running but has not reached its input prompt.
    Resuming,
    /// The harness process is running in its sandbox.
    Running,
    /// The harness was deliberately stopped after inactivity.
    Idle,
    /// The harness is stopped and stays stopped until the session is unarchived.
    Archived,
    /// Reconciliation most recently failed.
    Failed,
}

/// The one session state operators and orchestrators read.
///
/// Derived from the reconciler's lifecycle and the harness's reports; the two
/// halves it is computed from stay available for diagnosis.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum State {
    /// The current launch has not reported in yet: not launched, or booting.
    #[default]
    Starting,
    /// The harness is mid-turn.
    Working,
    /// The harness is idle at its prompt or blocked on the operator.
    WaitingForInput,
    /// The harness was deliberately stopped after inactivity.
    Idle,
    /// The session was archived, but its harness has not stopped yet: a turn
    /// in progress is finishing, or stopping it failed and is retried.
    Archiving,
    /// The session was archived: its harness is stopped until it is unarchived.
    Archived,
    /// Reconciliation most recently failed.
    Failed,
}

/// Most recently observed session state.
///
/// Two writers own two halves: the lifecycle reconciler writes [`Lifecycle`]
/// and the harness's own reports write [`Reported`]. Persistence stores
/// them in separate columns, so a lifecycle write can never clobber a report.
/// [`Status::state`] is derived from both at read time.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Status {
    /// Derived session state; see [`State`].
    #[serde(default)]
    pub state: State,
    /// When the session entered `state`, from the half that decides it, when known.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    pub state_since: Option<time::OffsetDateTime>,
    /// Lifecycle observed by the reconciler.
    #[serde(default)]
    pub lifecycle: Lifecycle,
    /// Facts the running harness reported about itself.
    #[serde(default)]
    pub reported: Reported,
}

impl Status {
    /// Combines the two halves of a session that is not archived and whose
    /// lifecycle change time is unknown; see [`Status::observed`].
    #[must_use]
    pub const fn new(lifecycle: Lifecycle, reported: Reported) -> Self {
        Self::observed(lifecycle, reported, None, None)
    }

    /// Derives the session state, and when it was entered, from both halves,
    /// when the lifecycle state last changed and when the session was archived.
    ///
    /// An archived session is Archived once its harness has stopped and
    /// Archiving until then, since the archive was requested. An unarchived
    /// session whose harness an archive stopped is Idle, as unarchiving never
    /// launches it. One whose stop failed may still run, so its reports decide
    /// until the reconciler settles it. Any other state is entered when the
    /// activity phase changed while the harness runs and reports, otherwise
    /// when the lifecycle state changed.
    #[must_use]
    pub const fn observed(
        lifecycle: Lifecycle,
        reported: Reported,
        lifecycle_since: Option<time::OffsetDateTime>,
        archived_at: Option<time::OffsetDateTime>,
    ) -> Self {
        let lifecycle_archived = matches!(lifecycle.state, LifecycleState::Archived);
        let stop_failed = lifecycle_archived && lifecycle.failure.is_some();
        let (state, state_since) = match archived_at {
            Some(_) if lifecycle_archived && !stop_failed => (State::Archived, lifecycle_since),
            Some(since) => (State::Archiving, Some(since)),
            None if stop_failed => Self::entered(Self::running_state(&reported), &reported, lifecycle_since),
            None if lifecycle_archived => (State::Idle, lifecycle_since),
            None => Self::entered(
                Self::harness_state_of(&lifecycle, &reported),
                &reported,
                lifecycle_since,
            ),
        };
        Self {
            state,
            state_since,
            lifecycle,
            reported,
        }
    }

    /// The state the harness itself is in, whether or not the session is
    /// archived: what an upgrade must not interrupt.
    #[must_use]
    pub const fn harness_state(&self) -> State {
        Self::harness_state_of(&self.lifecycle, &self.reported)
    }

    const fn harness_state_of(lifecycle: &Lifecycle, reported: &Reported) -> State {
        match lifecycle.state {
            LifecycleState::Failed => State::Failed,
            LifecycleState::Idle => State::Idle,
            LifecycleState::Archived => State::Archived,
            LifecycleState::Starting | LifecycleState::Resuming => State::Starting,
            LifecycleState::Running => Self::running_state(reported),
        }
    }

    /// A running harness's state from its activity. A harness blocked on the operator waits for
    /// input whatever it was doing.
    const fn running_state(reported: &Reported) -> State {
        match reported.activity.phase {
            Phase::Unknown | Phase::Launching => State::Starting,
            Phase::Ready => State::WaitingForInput,
            Phase::Working if reported.activity.blocked.is_some() => State::WaitingForInput,
            Phase::Working => State::Working,
        }
    }

    const fn entered(
        state: State,
        reported: &Reported,
        lifecycle_since: Option<time::OffsetDateTime>,
    ) -> (State, Option<time::OffsetDateTime>) {
        let activity = &reported.activity;
        match (state, &activity.blocked) {
            (State::WaitingForInput, Some(blocker)) if matches!(activity.phase, Phase::Working) => {
                (state, Some(blocker.since))
            }
            (State::Working | State::WaitingForInput, _) => (state, activity.phase_since),
            (State::Starting | State::Idle | State::Archiving | State::Archived | State::Failed, _) => {
                (state, lifecycle_since)
            }
        }
    }
}

/// Lifecycle half of [`Status`], written only by the session reconciler.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Lifecycle {
    /// Normalized lifecycle state.
    #[serde(default)]
    pub state: LifecycleState,
    /// Failure from the latest reconciliation attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

impl Lifecycle {
    /// A running harness with no failure.
    #[must_use]
    pub const fn running() -> Self {
        Self {
            state: LifecycleState::Running,
            failure: None,
        }
    }

    /// A deliberately stopped harness.
    #[must_use]
    pub const fn idle() -> Self {
        Self {
            state: LifecycleState::Idle,
            failure: None,
        }
    }

    /// A stopped harness of an archived session.
    #[must_use]
    pub const fn archived() -> Self {
        Self {
            state: LifecycleState::Archived,
            failure: None,
        }
    }

    /// An archived session whose harness could not be stopped yet.
    pub fn archived_with(failure: impl Into<String>) -> Self {
        Self {
            state: LifecycleState::Archived,
            failure: Some(failure.into()),
        }
    }

    /// A resumed harness waiting to reach its input prompt.
    #[must_use]
    pub const fn resuming() -> Self {
        Self {
            state: LifecycleState::Resuming,
            failure: None,
        }
    }

    /// A resumed harness whose latest readiness attempt was interrupted.
    pub fn resuming_with(failure: impl Into<String>) -> Self {
        Self {
            state: LifecycleState::Resuming,
            failure: Some(failure.into()),
        }
    }

    /// Not yet running, with the reason.
    pub fn starting(failure: impl Into<String>) -> Self {
        Self {
            state: LifecycleState::Starting,
            failure: Some(failure.into()),
        }
    }

    /// The latest reconciliation failed, with the reason.
    pub fn failed(failure: impl Into<String>) -> Self {
        Self {
            state: LifecycleState::Failed,
            failure: Some(failure.into()),
        }
    }
}

/// Report half of [`Status`]: what the running harness said about itself.
///
/// Recorded only for the current launch (see [`SessionReports`]) and cleared
/// by the reconciler when the sandbox carrying the conversation is replaced.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Reported {
    /// Harness-native conversation ID reported by the running harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_session_id: Option<String>,
    /// Harness-native transcript location inside the sandbox, when the harness
    /// reports one. Opaque to everything but the session runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_transcript_path: Option<String>,
    /// Harness activity folded from its reports.
    #[serde(default)]
    pub activity: Activity,
}

/// Durable bookkeeping for the most recent harness launch of one session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LaunchState {
    /// Bearer token authenticating reports from this launch.
    pub(crate) token: LaunchToken,
    /// Sandbox ID the harness was launched in.
    pub sandbox: String,
    /// Launch time as Unix seconds.
    pub launched_at: i64,
    /// Consecutive launches without a sustained healthy observation.
    pub attempts: u32,
}

/// Opaque bearer token authenticating one exact harness launch.
#[derive(Clone, Eq, PartialEq)]
pub struct LaunchToken(Uuid);

impl LaunchToken {
    pub(crate) fn generate() -> Self {
        Self(Uuid::new_v4())
    }

    pub(crate) fn expose(&self) -> String {
        self.0.to_string()
    }
}

impl std::fmt::Debug for LaunchToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LaunchToken([redacted])")
    }
}

impl std::str::FromStr for LaunchToken {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self)
    }
}

/// One new harness launch to persist before its external effects begin.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LaunchRecord {
    /// Per-launch bearer token a harness report must carry to be accepted.
    pub token: LaunchToken,
    /// Sandbox ID the harness is being launched in.
    pub sandbox: String,
    /// Launch time as Unix seconds.
    pub launched_at: i64,
    /// Consecutive launches without a sustained healthy observation.
    pub attempts: u32,
}

/// Persistent identity and observed state of one named session.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Session {
    /// Immutable session identity.
    pub id: SessionId,
    /// Immutable identity of the owning agent incarnation.
    pub agent_id: AgentId,
    /// Owning agent name.
    pub agent: String,
    /// User-facing name scoped to the agent incarnation.
    pub name: SessionName,
    /// Immutable harness installation selected for this session.
    pub harness: Harness,
    /// Immutable model and effort level resolved when the session was created:
    /// the caller's request, then the installation's manifest defaults. Every
    /// launch of the harness applies it; an unselected field leaves the harness default.
    #[serde(default, skip_serializing_if = "ModelSelection::is_empty")]
    pub model_selection: ModelSelection,
    /// First time the session was requested.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// When release was requested. A marked session is no longer listed or
    /// resolvable by name; the reconciler stops its harness and then removes it.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub deletion_timestamp: Option<OffsetDateTime>,
    /// When archiving was requested. The reconciler stops the harness of an
    /// archived session and never relaunches it until it is unarchived.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub archived_at: Option<OffsetDateTime>,
    /// Most recently observed driver state.
    #[serde(default)]
    pub status: Status,
    /// Desired activation revision, written only by explicit session ensure.
    #[serde(skip)]
    pub(crate) activation_generation: u64,
    /// Activation revision observed by the lifecycle reconciler.
    #[serde(skip)]
    pub(crate) observed_activation_generation: u64,
}

impl Session {
    /// Whether release of this session has been requested.
    #[must_use]
    pub const fn is_deleting(&self) -> bool {
        self.deletion_timestamp.is_some()
    }

    /// Whether archiving this session has been requested.
    #[must_use]
    pub const fn is_archived(&self) -> bool {
        self.archived_at.is_some()
    }

    /// Describes why an operation cannot use this session's running harness.
    pub(crate) fn not_running_error(&self) -> Error {
        if self.is_archived() {
            return self.archived_error();
        }
        let detail = self
            .status
            .lifecycle
            .failure
            .as_deref()
            .unwrap_or(match self.status.lifecycle.state {
                LifecycleState::Starting => "its lifecycle is starting",
                LifecycleState::Resuming => "its harness is resuming",
                LifecycleState::Idle => "its lifecycle is idle",
                LifecycleState::Archived => "its harness was stopped when it was archived",
                LifecycleState::Failed => "its lifecycle failed without a recorded reason",
                LifecycleState::Running => "its harness has not reported readiness",
            });
        Error::Invalid(format!("Session \"{}\" is not running: {detail}", self.name))
    }

    /// Refuses an operation on an archived session, whatever its harness does.
    pub(crate) fn archived_error(&self) -> Error {
        Error::Invalid(format!("Session \"{}\" is archived", self.name))
    }
}

/// What a caller may choose when ensuring a session. Every field is optional.
///
/// The selections apply only when the call creates the session: an omitted
/// harness, model or effort falls back to the agent's default installation and
/// that installation's manifest defaults, and the resolved values become the
/// session's immutable properties. For an existing session, an explicit value
/// that differs from the recorded one is rejected; omitted ones are ignored.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionRequest {
    /// Harness installation to bind.
    pub harness: Option<Harness>,
    /// Model and effort level the harness launches with.
    pub model_selection: ModelSelection,
    /// First prompt, handed to the harness at its first launch without replay.
    pub initial_prompt: Option<String>,
}

/// Resolved, immutable selections recorded when a session is created.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NewSession {
    /// Harness installation the session binds to.
    pub harness: Harness,
    /// Model and effort level the harness launches with, as requested or defaulted.
    pub model_selection: ModelSelection,
    /// The part of [`Self::model_selection`] the caller chose explicitly. When the
    /// session already exists, only these fields may conflict with what it recorded.
    pub requested: ModelSelection,
    /// First prompt, handed to the harness at its first launch without replay.
    pub initial_prompt: Option<String>,
}

impl NewSession {
    /// A session bound to `harness` with every other selection left to the harness.
    #[must_use]
    pub const fn for_harness(harness: Harness) -> Self {
        Self {
            harness,
            model_selection: ModelSelection {
                model: None,
                effort: None,
            },
            requested: ModelSelection {
                model: None,
                effort: None,
            },
            initial_prompt: None,
        }
    }

    /// Resolves `requested` against an installation's manifest `defaults`.
    #[must_use]
    pub fn resolved(harness: Harness, requested: ModelSelection, defaults: &ModelSelection) -> Self {
        Self {
            harness,
            model_selection: requested.clone().or(defaults),
            requested,
            initial_prompt: None,
        }
    }
}

/// Persistent session operations required by reconciliation.
pub trait SessionStore: SessionReports {
    /// Creates or gets one named session for the active agent incarnation.
    ///
    /// `new` is recorded only when the session is created: its harness, model and
    /// effort become the session's immutable properties, and its initial prompt is
    /// handed to the harness at the first launch attempt, without automatic replay.
    /// An existing session is returned as recorded, unless `new` names another
    /// harness or its explicitly requested model or effort differs, so concurrent
    /// creations cannot silently drop one caller's choice.
    fn ensure_session<'a>(
        &'a self,
        agent: &'a str,
        name: &'a SessionName,
        new: NewSession,
    ) -> ::sandbox::LocalFuture<'a, Result<Session, Error>>;

    /// Gets one session by immutable identity.
    fn get_session(&self, id: SessionId) -> ::sandbox::LocalFuture<'_, Result<Session, Error>>;

    /// Gets one named session from the active incarnation of an agent.
    fn get_agent_session<'a>(
        &'a self,
        agent: &'a str,
        name: &'a SessionName,
    ) -> ::sandbox::LocalFuture<'a, Result<Session, Error>>;

    /// Lists every persistent session.
    fn list_all_sessions(&self) -> ::sandbox::LocalFuture<'_, Result<Vec<Session>, Error>>;

    /// Lists sessions for the active incarnation of one agent name.
    fn list_agent_sessions<'a>(&'a self, agent: &'a str) -> ::sandbox::LocalFuture<'a, Result<Vec<Session>, Error>>;

    /// Replaces the lifecycle half of the status for the desired activation
    /// revision observed by the reconciler; the reported half is untouched.
    fn update_session_lifecycle(
        &self,
        id: SessionId,
        lifecycle: Lifecycle,
        observed_activation_generation: u64,
    ) -> ::sandbox::LocalFuture<'_, Result<(), Error>>;

    /// Requests that an Idle session become active and returns the new desired revision.
    fn activate_session(&self, id: SessionId) -> ::sandbox::LocalFuture<'_, Result<u64, Error>>;

    /// Atomically records the first release request for one named session of an
    /// active agent incarnation, and returns it as marked.
    fn mark_session_deleting<'a>(
        &'a self,
        agent: &'a str,
        name: &'a SessionName,
    ) -> ::sandbox::LocalFuture<'a, Result<Session, Error>>;

    /// Records whether one named session of an active agent incarnation should be
    /// archived, keeping the first archive time, and returns it as recorded.
    fn set_session_archived<'a>(
        &'a self,
        agent: &'a str,
        name: &'a SessionName,
        archived: bool,
    ) -> ::sandbox::LocalFuture<'a, Result<Session, Error>>;

    /// Removes a marked session once its harness has been released. Everything
    /// keyed to the session, including its activity reports, goes with it.
    fn finalize_session_deletion(&self, id: SessionId) -> ::sandbox::LocalFuture<'_, Result<(), Error>>;

    /// Clears everything the previous harness incarnation reported: the native
    /// conversation ID, its transcript location and the folded activity.
    fn clear_session_report(&self, id: SessionId) -> ::sandbox::LocalFuture<'_, Result<(), Error>>;

    /// Durably records a new harness launch and consumes its initial prompt atomically.
    /// Returns the consumed prompt for this attempt. It is never restored, even
    /// if launch fails; recovery can therefore start an empty conversation.
    /// The launch is applied to the activity as [`Evidence::Launched`], so the session reads as
    /// [`State::Starting`] until the harness can take input; the native ID and
    /// transcript location survive because a resumed conversation keeps them.
    fn record_session_launch(
        &self,
        id: SessionId,
        launch: LaunchRecord,
    ) -> ::sandbox::LocalFuture<'_, Result<Option<String>, Error>>;

    /// Reads the most recent launch bookkeeping, when one exists.
    fn session_launch_state(&self, id: SessionId) -> ::sandbox::LocalFuture<'_, Result<Option<LaunchState>, Error>>;

    /// Resets the consecutive-launch counter after a sustained healthy observation.
    fn reset_session_launch_attempts(&self, id: SessionId) -> ::sandbox::LocalFuture<'_, Result<(), Error>>;

    /// Applies what agentd concluded from the session's activity at `version`, only while it is
    /// still at that version.
    fn apply_evidence_at_version(
        &self,
        id: SessionId,
        version: u64,
        evidence: Evidence,
        at: OffsetDateTime,
    ) -> ::sandbox::LocalFuture<'_, Result<Applied, Error>>;
}

/// Who vouches for a piece of evidence, and so whether it still applies when it arrives.
#[derive(Clone, Debug)]
pub enum Guard {
    /// A report from one launch of the harness: it applies while that launch is current, once
    /// per event ID.
    Launch {
        /// The launch's bearer token.
        token: LaunchToken,
        /// The report's own ID, the same across its retries.
        event_id: uuid::Uuid,
    },
    /// A conclusion agentd drew from the activity at this version: it applies only while nothing
    /// else has been applied since.
    Version(u64),
}

/// What became of a piece of evidence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Applied {
    /// It was applied, giving this activity.
    Applied(Activity),
    /// The same report was applied before.
    Duplicate,
    /// Other evidence was applied since the version it was concluded from.
    Conflict,
}

impl Applied {
    /// The activity the evidence gave, when it was applied.
    #[must_use]
    pub fn into_activity(self) -> Option<Activity> {
        match self {
            Self::Applied(activity) => Some(activity),
            Self::Duplicate | Self::Conflict => None,
        }
    }
}

/// What a running harness reports about itself, recorded for its exact launch.
///
/// This is the only write capability the harness-facing surface holds: it can
/// say what a launch reported, and nothing else about a session. How the
/// reports travel (today, harness hooks posting to the Platform API) is a
/// transport detail below this trait.
pub trait SessionReports {
    /// The harness of the launch `token` identifies, or `Error::NotFound` when it is not the
    /// session's current launch.
    fn launch_harness<'a>(
        &'a self,
        id: SessionId,
        token: &'a LaunchToken,
    ) -> ::sandbox::LocalFuture<'a, Result<Harness, Error>>;

    /// Applies what the launch `token` identifies reported. A start also records the conversation's
    /// ID and transcript location. A stale token returns `Error::NotFound`.
    fn apply_reported_evidence<'a>(
        &'a self,
        id: SessionId,
        token: &'a LaunchToken,
        event_id: uuid::Uuid,
        evidence: Evidence,
        at: OffsetDateTime,
    ) -> ::sandbox::LocalFuture<'a, Result<Applied, Error>>;
}

pub(crate) type SharedStore = std::rc::Rc<dyn SessionStore>;

#[cfg(test)]
mod tests {
    use super::{
        Activity, Blocker, BlockerKind, LaunchToken, Lifecycle, LifecycleState, Phase, Reported, SessionName, State,
        Status,
    };

    #[test]
    fn names_are_validated_when_deserialized_and_launch_tokens_are_redacted() {
        assert!(SessionName::new("review_1").is_ok());
        assert!(SessionName::new("contains spaces").is_err());
        assert!(serde_json::from_str::<SessionName>(r#""contains spaces""#).is_err());

        let token = LaunchToken::generate();
        assert_eq!(format!("{token:?}"), "LaunchToken([redacted])");
    }

    #[test]
    fn an_archived_session_is_refused_as_archived_whatever_its_harness_does() {
        let session = |archived_at| super::Session {
            id: "dd4cdbaf-9ea0-477e-96dd-bbd6b1e4f7dc".parse().expect("Session ID"),
            agent_id: "38f41de4-6ff7-4679-ae46-678bc61e4dcb".parse().expect("Agent ID"),
            agent: "worker".into(),
            name: "s1".to_string().try_into().expect("Session name"),
            harness: crate::harness::test_harness(),
            model_selection: crate::ModelSelection::default(),
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            deletion_timestamp: None,
            archived_at,
            status: Status::new(Lifecycle::running(), Reported::default()),
            activation_generation: 0,
            observed_activation_generation: 0,
        };
        let refused = session(Some(time::OffsetDateTime::UNIX_EPOCH))
            .not_running_error()
            .to_string();
        assert!(
            refused.ends_with("Session \"s1\" is archived"),
            "an archive that arrives while a prompt waits for input readiness: {refused}"
        );
        assert!(
            session(None)
                .not_running_error()
                .to_string()
                .contains("has not reported readiness")
        );
    }

    #[test]
    fn an_archive_decides_the_state_over_the_harness() {
        let at = |seconds| time::OffsetDateTime::from_unix_timestamp(seconds).expect("timestamp");
        let working = Reported {
            harness_session_id: Some("native".into()),
            harness_transcript_path: None,
            activity: Activity {
                phase: Phase::Working,
                phase_since: Some(at(1)),
                ..Activity::default()
            },
        };
        let status =
            |lifecycle: Lifecycle, archived_at| Status::observed(lifecycle, working.clone(), Some(at(2)), archived_at);

        let archiving = status(Lifecycle::running(), Some(at(3)));
        assert_eq!(archiving.state, State::Archiving, "the turn is finishing");
        assert_eq!(archiving.state_since, Some(at(3)), "since the archive was requested");
        assert_eq!(archiving.harness_state(), State::Working, "the harness still works");
        assert_eq!(
            status(Lifecycle::archived_with("unreachable"), Some(at(3))).state,
            State::Archiving,
            "a stop that failed is retried"
        );
        let archived = status(Lifecycle::archived(), Some(at(3)));
        assert_eq!((archived.state, archived.state_since), (State::Archived, Some(at(2))));
        for lifecycle in [Lifecycle::idle(), Lifecycle::failed("boom")] {
            assert_eq!(
                status(lifecycle, Some(at(3))).state,
                State::Archiving,
                "until a pass records the harness as stopped"
            );
        }
        assert_eq!(
            status(Lifecycle::archived(), None).state,
            State::Idle,
            "unarchived before the reconciler settles it"
        );
        let unarchived_after_failed_stop = status(Lifecycle::archived_with("unreachable"), None);
        assert_eq!(
            (
                unarchived_after_failed_stop.state,
                unarchived_after_failed_stop.state_since
            ),
            (State::Working, Some(at(1))),
            "the harness a failed stop left running reports for itself"
        );
        assert_eq!(status(Lifecycle::running(), None).state, State::Working);
    }

    #[test]
    fn a_session_entered_its_state_when_the_half_that_decides_it_changed() {
        let at = |seconds| time::OffsetDateTime::from_unix_timestamp(seconds).expect("timestamp");
        let reported = Reported {
            harness_session_id: Some("native".into()),
            harness_transcript_path: None,
            activity: Activity {
                phase: Phase::Ready,
                phase_since: Some(at(10)),
                ..Activity::default()
            },
        };
        let waiting = Status::observed(Lifecycle::running(), reported.clone(), Some(at(1)), None);
        assert_eq!(
            waiting.state_since,
            Some(at(10)),
            "a running session is in its activity phase"
        );
        let failed = Status::observed(Lifecycle::failed("boom"), reported, Some(at(20)), None);
        assert_eq!(failed.state_since, Some(at(20)), "otherwise the lifecycle decides");
    }

    #[test]
    fn state_is_derived_from_both_halves() {
        let reported = |phase: Phase| Reported {
            harness_session_id: Some("native".into()),
            harness_transcript_path: None,
            activity: Activity {
                phase,
                ..Activity::default()
            },
        };
        let blocked = |phase: Phase| {
            let mut reported = reported(phase);
            reported.activity.blocked = Some(Blocker {
                kind: BlockerKind::Permission,
                request: None,
                since: time::OffsetDateTime::UNIX_EPOCH,
            });
            reported
        };
        // A harness can name its conversation only once its first turn has started, so a session
        // that is ready, or already working, need not have reported one.
        let unnamed = |phase: Phase| Reported {
            harness_session_id: None,
            ..reported(phase)
        };
        let cases = [
            (Lifecycle::default(), Reported::default(), State::Starting),
            (Lifecycle::resuming(), Reported::default(), State::Starting),
            (Lifecycle::running(), Reported::default(), State::Starting),
            (Lifecycle::running(), reported(Phase::Launching), State::Starting),
            (Lifecycle::running(), reported(Phase::Working), State::Working),
            (Lifecycle::running(), reported(Phase::Unknown), State::Starting),
            (Lifecycle::running(), reported(Phase::Ready), State::WaitingForInput),
            (Lifecycle::running(), unnamed(Phase::Ready), State::WaitingForInput),
            (Lifecycle::running(), unnamed(Phase::Working), State::Working),
            (Lifecycle::running(), blocked(Phase::Working), State::WaitingForInput),
            (Lifecycle::running(), blocked(Phase::Ready), State::WaitingForInput),
            (Lifecycle::idle(), reported(Phase::Ready), State::Idle),
            (Lifecycle::failed("boom"), reported(Phase::Working), State::Failed),
            (
                Lifecycle::starting("not ready"),
                reported(Phase::Working),
                State::Starting,
            ),
        ];
        for (lifecycle, reported, expected) in cases {
            let status = Status::new(lifecycle.clone(), reported.clone());
            assert_eq!(status.state, expected, "{lifecycle:?} {:?}", reported.activity);
            assert_eq!(status.lifecycle, lifecycle);
        }
        assert_eq!(Lifecycle::idle().state, LifecycleState::Idle);
    }

    #[test]
    fn a_blocked_turn_waits_for_input_since_it_was_blocked() {
        let at = |seconds| time::OffsetDateTime::from_unix_timestamp(seconds).expect("timestamp");
        let mut reported = Reported {
            harness_session_id: Some("native".into()),
            harness_transcript_path: None,
            activity: Activity {
                phase: Phase::Working,
                phase_since: Some(at(10)),
                blocked: Some(Blocker {
                    kind: BlockerKind::Question,
                    request: None,
                    since: at(20),
                }),
                ..Activity::default()
            },
        };
        let status = Status::observed(Lifecycle::running(), reported.clone(), Some(at(1)), None);
        assert_eq!(
            (status.state, status.state_since),
            (State::WaitingForInput, Some(at(20)))
        );
        reported.activity.blocked = None;
        let status = Status::observed(Lifecycle::running(), reported, Some(at(1)), None);
        assert_eq!(
            (status.state, status.state_since),
            (State::Working, Some(at(10))),
            "the turn goes on from where it started"
        );
    }

    /// Red team: a harness blocked on the operator before its first turn started, such as a
    /// prompted launch whose single-attempt `UserPromptSubmit` report was lost and whose first tool
    /// call then asked for permission, or a Pi extension dialog before the launch prompt's run,
    /// waits for the operator. `running_state` says so "whatever it was doing", but a Launching
    /// phase reads Starting, so the TUI does not show it as needing anyone and an upgrade waits on
    /// it as "(starting)".
    #[test]
    fn red_team_a_blocked_launch_waits_for_input() {
        let reported = Reported {
            harness_session_id: Some("native".into()),
            harness_transcript_path: None,
            activity: Activity {
                phase: Phase::Launching,
                launch_prompt: true,
                blocked: Some(Blocker {
                    kind: BlockerKind::Permission,
                    request: Some("toolu_1".into()),
                    since: time::OffsetDateTime::UNIX_EPOCH,
                }),
                ..Activity::default()
            },
        };
        assert_eq!(
            Status::new(Lifecycle::running(), reported).state,
            State::WaitingForInput
        );
    }
}
