//! What the page and the tray show of agentd's agents and sessions.
//!
//! The page gets this rather than agentd's resources, so it never sees an agent's whole spec and its types stay
//! small. The tray reads the same words, so both say the same thing about an agent. The page's TypeScript types are
//! generated from these by `cargo test`.

use agent::{
    Agent, AgentPhase, Condition, ConditionStatus,
    gui::{Forward, Snapshot},
    launch::Editor,
    phase::Detail,
    sessions::{Session, State as SessionState},
};
use sandbox::progress::Progress;
use serde::Serialize;
use ts_rs::TS;

/// Everything the page shows of agentd, sent again each time it changes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase", tag = "state")]
#[ts(export, export_to = "../web/src/generated/")]
pub(crate) enum State {
    /// The server has not reached agentd yet.
    Connecting,
    /// agentd could not be reached, and why.
    #[serde(rename_all = "camelCase")]
    Unavailable { reason: String },
    /// agentd's agents, each with its sessions.
    #[serde(rename_all = "camelCase")]
    Current {
        agents: Vec<AgentView>,
        host_disk: Option<HostDisk>,
        forwards: Vec<ForwardView>,
    },
}

/// One agent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../web/src/generated/")]
pub(crate) struct AgentView {
    pub(crate) name: String,
    pub(crate) phase: PhaseView,
    /// The phase as a person reads it.
    pub(crate) label: String,
    pub(crate) tone: Tone,
    /// What the agent is doing or why it failed, when there is something to say.
    pub(crate) detail: String,
    /// How far the step in progress is, when it measures that.
    pub(crate) percent: Option<u8>,
    /// Whether the agent is meant to run, which decides whether Start or Stop applies.
    pub(crate) wants_running: bool,
    /// The manifest the agent was applied from, when agentd knows it.
    pub(crate) definition: Option<String>,
    /// How much of its disk the agent uses.
    pub(crate) disk: Option<DiskUse>,
    /// The coding agents a session can run, the default first.
    pub(crate) harnesses: Vec<HarnessView>,
    /// What the open menu offers.
    pub(crate) views: Vec<ViewKind>,
    pub(crate) sessions: Vec<SessionView>,
}

/// The agent's phase, for the page to decide what applies.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../web/src/generated/")]
pub(crate) enum PhaseView {
    Terminating,
    Stopped,
    Stopping,
    Restarting,
    Starting,
    Unresponsive,
    Waiting,
    Failed,
    Retrying,
    Provisioning,
    Pending,
    Ready,
    /// One a newer agentd reports, which this build does not know.
    Unknown,
}

/// How a state is coloured, by the design system's colour names.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../web/src/generated/")]
pub(crate) enum Tone {
    Success,
    Info,
    Warning,
    Danger,
    Neutral,
}

/// How much of its disk an agent uses.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../web/src/generated/")]
pub(crate) struct DiskUse {
    #[ts(type = "number")]
    pub(crate) used: u64,
    #[ts(type = "number")]
    pub(crate) capacity: u64,
}

/// The space on the disk holding the agents' disks.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../web/src/generated/")]
pub(crate) struct HostDisk {
    #[ts(type = "number")]
    pub(crate) available: u64,
    #[ts(type = "number")]
    pub(crate) total: u64,
    /// agentd's warning while the disk is below its threshold, which also refuses to start agents.
    pub(crate) low: Option<String>,
}

/// A coding agent a session can run.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../web/src/generated/")]
pub(crate) struct HarnessView {
    /// The name the API takes.
    pub(crate) id: String,
    pub(crate) label: String,
}

/// An application the open menu offers.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, TS, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../web/src/generated/")]
pub(crate) enum ViewKind {
    Desktop,
    VsCode,
    Zed,
    Terminal,
}

impl ViewKind {
    /// The name the page and the API know the view by.
    pub(crate) fn id(self) -> String {
        serde_json::to_value(self)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Desktop => "Desktop",
            Self::VsCode => "VS Code",
            Self::Zed => "Zed",
            Self::Terminal => "Terminal",
        }
    }

    pub(crate) const fn view(self) -> agent::gui::View {
        match self {
            Self::Desktop => agent::gui::View::Desktop,
            Self::VsCode => agent::gui::View::Editor(Editor::VsCode),
            Self::Zed => agent::gui::View::Editor(Editor::Zed),
            Self::Terminal => agent::gui::View::Terminal,
        }
    }
}

/// One session of an agent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../web/src/generated/")]
pub(crate) struct SessionView {
    pub(crate) name: String,
    pub(crate) harness: String,
    /// The session's state as a person reads it.
    pub(crate) label: String,
    pub(crate) tone: Tone,
    pub(crate) archived: bool,
    /// Why the session's lifecycle last failed, when it did.
    pub(crate) failure: Option<String>,
}

/// A port forward the GUI holds open.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../web/src/generated/")]
pub(crate) struct ForwardView {
    pub(crate) agent: String,
    pub(crate) label: String,
    pub(crate) url: String,
}

/// What the page and the tray need to know about this machine, found once at start.
#[derive(Clone, Debug, Default)]
pub(crate) struct Local {
    /// Whether Zed's launcher is installed. VS Code opens through its URL handler without one.
    pub(crate) zed: bool,
}

impl Local {
    pub(crate) fn detect() -> Self {
        Self {
            zed: Editor::Zed.locate(std::env::var_os("PATH").as_deref()).is_some(),
        }
    }
}

impl State {
    pub(crate) fn of(snapshot: &Snapshot, forwards: &[Forward], local: &Local) -> Self {
        match snapshot {
            Snapshot::Connecting => Self::Connecting,
            Snapshot::Unavailable(reason) => Self::Unavailable { reason: reason.clone() },
            Snapshot::Current(resources) => {
                let low = host_disk_low(&resources.agents);
                Self::Current {
                    agents: resources
                        .agents
                        .iter()
                        .map(|agent| AgentView::of(agent, &resources.sessions, local, low.as_deref()))
                        .collect(),
                    host_disk: resources.host_disk.map(|space| HostDisk {
                        available: space.available,
                        total: space.total,
                        low,
                    }),
                    forwards: forwards
                        .iter()
                        .map(|forward| ForwardView {
                            agent: forward.agent.clone(),
                            label: forward.label.clone(),
                            url: forward.url.clone(),
                        })
                        .collect(),
                }
            }
        }
    }

    /// The agents, or none while agentd cannot be reached.
    pub(crate) fn agents(&self) -> &[AgentView] {
        match self {
            Self::Current { agents, .. } => agents,
            Self::Connecting | Self::Unavailable { .. } => &[],
        }
    }
}

/// agentd's warning while the host disk is low, which every agent carries.
fn host_disk_low(agents: &[Agent]) -> Option<String> {
    agents.iter().find_map(|agent| {
        agent
            .status
            .conditions
            .iter()
            .find(|condition| condition.kind == Condition::HOST_DISK_LOW && condition.status == ConditionStatus::True)
            .map(|condition| condition.message.clone())
    })
}

impl AgentView {
    /// The agent as the page shows it. `host_disk_low` is agentd's warning that the host disk is low, which the page
    /// shows once rather than with every agent.
    fn of(agent: &Agent, sessions: &[Session], local: &Local, host_disk_low: Option<&str>) -> Self {
        let mut reading = agent::phase::read(agent);
        if let Detail::Shortfalls(shortfalls) = &mut reading.detail {
            shortfalls.retain(|shortfall| Some(*shortfall) != host_disk_low);
            if shortfalls.is_empty() {
                reading.detail = Detail::None;
            }
        }
        let (phase, label, tone) = phase(reading.phase, &reading.detail);
        let (detail, percent) = match reading.detail {
            Detail::None => (String::new(), None),
            Detail::Message(message) => (message, None),
            Detail::Progress(progress) => step(progress),
            Detail::Shortfalls(shortfalls) => (shortfalls.join(" "), None),
        };
        let mut harnesses = agent.spec.harnesses.iter().collect::<Vec<_>>();
        let default = agent.spec.default_harness().map(|harness| harness.kind);
        harnesses.sort_by_key(|harness| Some(harness.kind) != default);
        let mut views = Vec::new();
        if agent.spec.vnc_access() {
            views.push(ViewKind::Desktop);
        }
        if agent.spec.ssh_access() {
            views.push(ViewKind::VsCode);
            if local.zed {
                views.push(ViewKind::Zed);
            }
        }
        views.push(ViewKind::Terminal);
        Self {
            name: agent.metadata.name.clone(),
            phase,
            label: label.to_owned(),
            tone,
            detail,
            percent,
            wants_running: !agent.spec.is_stopped(),
            definition: agent
                .status
                .provenance
                .as_ref()
                .and_then(|provenance| provenance.manifest_path.as_ref())
                .map(|path| path.display().to_string()),
            disk: agent.status.root_filesystem.map(|usage| DiskUse {
                used: usage.allocated_bytes(),
                capacity: usage.capacity_bytes(),
            }),
            harnesses: harnesses
                .into_iter()
                .map(|harness| HarnessView {
                    id: harness.kind.as_str().to_owned(),
                    label: harness.kind.display_name().to_owned(),
                })
                .collect(),
            views,
            sessions: sessions
                .iter()
                .filter(|session| session.agent == agent.metadata.name && !session.is_deleting())
                .map(SessionView::of)
                .collect(),
        }
    }
}

/// The library's phase in the page's words and colours.
const fn phase(phase: AgentPhase, detail: &Detail<'_>) -> (PhaseView, &'static str, Tone) {
    match phase {
        AgentPhase::Terminating => (PhaseView::Terminating, "Deleting", Tone::Warning),
        AgentPhase::Stopped => (PhaseView::Stopped, "Stopped", Tone::Neutral),
        AgentPhase::Stopping => (PhaseView::Stopping, "Stopping", Tone::Neutral),
        AgentPhase::Restarting => (PhaseView::Restarting, "Restarting", Tone::Info),
        AgentPhase::Starting => (PhaseView::Starting, "Starting", Tone::Info),
        AgentPhase::Unresponsive => (PhaseView::Unresponsive, "Not responding", Tone::Danger),
        AgentPhase::Waiting => (PhaseView::Waiting, "Waiting", Tone::Warning),
        AgentPhase::Failed => (PhaseView::Failed, "Needs attention", Tone::Danger),
        AgentPhase::Retrying => (PhaseView::Retrying, "Retrying", Tone::Warning),
        AgentPhase::Provisioning => (PhaseView::Provisioning, "Setting up", Tone::Info),
        AgentPhase::Pending => (PhaseView::Pending, "Pending", Tone::Neutral),
        AgentPhase::Unknown => (PhaseView::Unknown, "Unknown", Tone::Neutral),
        AgentPhase::Ready => match detail {
            Detail::Shortfalls(_) => (PhaseView::Ready, "Ready", Tone::Warning),
            _ => (PhaseView::Ready, "Ready", Tone::Success),
        },
    }
}

/// The step in progress, and how far it is when it measures that.
fn step(progress: &Progress) -> (String, Option<u8>) {
    let phase = progress.current().map(|phase| phase.phase.label.to_string());
    let Some(step) = progress.current_step() else {
        return (phase.unwrap_or_default(), None);
    };
    let percent = step.measurement.and_then(|measurement| {
        let total = measurement.total.filter(|total| *total > 0)?;
        u8::try_from(u128::from(measurement.completed.min(total)) * 100 / u128::from(total)).ok()
    });
    let text = phase.map_or_else(|| step.name.clone(), |phase| format!("{phase}: {}", step.name));
    (text, percent)
}

impl SessionView {
    fn of(session: &Session) -> Self {
        let (label, tone) = match session.status.state {
            SessionState::Starting => ("Starting", Tone::Info),
            SessionState::Working => ("Working", Tone::Info),
            SessionState::WaitingForInput => ("Waiting for you", Tone::Success),
            SessionState::Idle => ("Idle", Tone::Neutral),
            SessionState::Archiving => ("Archiving", Tone::Neutral),
            SessionState::Archived => ("Archived", Tone::Neutral),
            SessionState::Failed => ("Failed", Tone::Danger),
        };
        Self {
            name: session.name.to_string(),
            harness: session.harness.display_name().to_owned(),
            label: label.to_owned(),
            tone,
            archived: session.is_archived(),
            failure: session.status.lifecycle.failure.clone(),
        }
    }
}
