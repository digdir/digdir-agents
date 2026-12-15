use std::{
    cell::Cell,
    collections::{BTreeSet, HashSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use agent::{
    Agent, Condition, ConditionStatus, Effort, FailureKind, Harness, HarnessSpec, Model, ModelSelection, RunState,
    sessions::{Session, SessionName, State, Turn},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use sandbox::progress::{OperationStatus, Progress};
use time::OffsetDateTime;

use super::open::{Environment, MenuEntry, OpenMenu, OpenTarget, SshSetup};
use super::session_names;
use crate::{format, forward::ForwardSpec};

/// Output lines of a failed pass the agent side panel shows.
const AGENT_PANEL_OUTPUT_LINES: usize = 10;

/// How long the header shows the outcome of a session change.
const NOTICE_DURATION: Duration = Duration::from_secs(5);

/// A displayed key hint and, when unambiguous, the key emitted by a click.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Hint {
    pub(crate) label: &'static str,
    pub(crate) description: &'static str,
    pub(crate) key: Option<(KeyCode, KeyModifiers)>,
}

impl Hint {
    pub(crate) const fn key(label: &'static str, description: &'static str, code: KeyCode) -> Self {
        Self {
            label,
            description,
            key: Some((code, KeyModifiers::NONE)),
        }
    }

    pub(crate) const fn modified(
        label: &'static str,
        description: &'static str,
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> Self {
        Self {
            label,
            description,
            key: Some((code, modifiers)),
        }
    }

    pub(crate) const fn display(label: &'static str, description: &'static str) -> Self {
        Self {
            label,
            description,
            key: None,
        }
    }
}

/// Key hints of the new session form, shared by the modal and the footer.
pub(crate) const NEW_SESSION_HINTS: [Hint; 4] = [
    Hint::key("enter", "create", KeyCode::Enter),
    Hint::display("tab/↑/↓", "field"),
    Hint::display("←/→", "harness"),
    Hint::key("esc", "cancel", KeyCode::Esc),
];

/// Key hints of the create agent form, shared by the modal and the footer.
pub(crate) const CREATE_AGENT_HINTS: [Hint; 4] = [
    Hint::key("enter", "create", KeyCode::Enter),
    Hint::display("tab/↑/↓", "field"),
    Hint::display("←/→", "select"),
    Hint::key("esc", "cancel", KeyCode::Esc),
];

pub(crate) const CONFIRM_HINTS: [Hint; 2] = [
    Hint::key("y", "confirm", KeyCode::Char('y')),
    Hint::key("n", "cancel", KeyCode::Char('n')),
];

/// Key hints while a prompt is typed in the footer.
pub(crate) const PROMPT_HINTS: [Hint; 2] = [
    Hint::key("enter", "send", KeyCode::Enter),
    Hint::key("esc", "cancel", KeyCode::Esc),
];

/// Key hints while the filter is edited in the footer.
pub(crate) const FILTER_HINTS: [Hint; 2] = [
    Hint::key("enter", "keep", KeyCode::Enter),
    Hint::key("esc", "clear", KeyCode::Esc),
];

/// Key hints of the open menu, shared by the modal and the footer.
pub(crate) const OPEN_HINTS: [Hint; 3] = [
    Hint::key("enter", "open", KeyCode::Enter),
    Hint::display("↑/↓", "select"),
    Hint::key("esc", "cancel", KeyCode::Esc),
];

/// Adding the line takes Enter, not `y`: in the open menu `y` copies the alias,
/// so a repeated `y` must not write the user's configuration.
pub(crate) const CONFIRM_SSH_SETUP_HINTS: [Hint; 2] = [
    Hint::key("enter", "add", KeyCode::Enter),
    Hint::key("esc", "back", KeyCode::Esc),
];

/// The SSH setup question for something waiting to open, which can also open
/// without the line: an editor may reach agents through a configuration of its own.
pub(crate) const CONFIRM_SSH_SETUP_THEN_HINTS: [Hint; 3] = [
    Hint::key("enter", "add", KeyCode::Enter),
    Hint::key("o", "open anyway", KeyCode::Char('o')),
    Hint::key("esc", "back", KeyCode::Esc),
];

pub(crate) const PORT_FORWARD_HINTS: [Hint; 3] = [
    Hint::key("enter", "forward", KeyCode::Enter),
    Hint::key("tab", "field", KeyCode::Tab),
    Hint::key("esc", "cancel", KeyCode::Esc),
];

const DETAIL_HINTS: [Hint; 2] = [
    Hint::display("j/k", "scroll"),
    Hint::key("q", "back", KeyCode::Char('q')),
];

const FORWARD_VIEW_HINTS: [Hint; 4] = [
    Hint::key("o", "open", KeyCode::Char('o')),
    Hint::key("e", "edit", KeyCode::Char('e')),
    Hint::modified("ctrl-d", "delete", KeyCode::Char('d'), KeyModifiers::CONTROL),
    Hint::key("q", "back", KeyCode::Char('q')),
];

const VOLUME_VIEW_HINTS: [Hint; 5] = [
    Hint::key("c", "new volume", KeyCode::Char('c')),
    Hint::key("a", "apply again", KeyCode::Char('a')),
    Hint::key("s", "describe", KeyCode::Char('s')),
    Hint::modified("ctrl-d", "delete", KeyCode::Char('d'), KeyModifiers::CONTROL),
    Hint::key("q", "back", KeyCode::Char('q')),
];

/// Key hints of the apply volume form, shared by the modal and the footer.
pub(crate) const APPLY_VOLUME_HINTS: [Hint; 3] = [
    Hint::key("enter", "apply", KeyCode::Enter),
    Hint::display("↑/↓", "select"),
    Hint::key("esc", "cancel", KeyCode::Esc),
];

// Selection hints come most used first, so a footer too narrow for all of
// them drops the rarest.
const AGENT_HINTS: [Hint; 12] = [
    Hint::key("enter", "fold", KeyCode::Enter),
    Hint::key("n", "new session", KeyCode::Char('n')),
    Hint::key("o", "open…", KeyCode::Char('o')),
    Hint::key("e", "exec", KeyCode::Char('e')),
    Hint::key("f", "forward", KeyCode::Char('f')),
    Hint::key("d", "delete", KeyCode::Char('d')),
    Hint::key("p", "provisioning", KeyCode::Char('p')),
    Hint::key("s", "describe", KeyCode::Char('s')),
    Hint::key("y", "yaml", KeyCode::Char('y')),
    Hint::key("x", "stop", KeyCode::Char('x')),
    Hint::key("z", "all", KeyCode::Char('z')),
    Hint::key("c", "new agent", KeyCode::Char('c')),
];

/// An agent whose stop is not recorded yet: starting it now would cancel the stop.
const STOPPING_AGENT_HINTS: [Hint; 7] = [
    Hint::key("enter", "fold", KeyCode::Enter),
    Hint::key("d", "delete", KeyCode::Char('d')),
    Hint::key("p", "provisioning", KeyCode::Char('p')),
    Hint::key("s", "describe", KeyCode::Char('s')),
    Hint::key("y", "yaml", KeyCode::Char('y')),
    Hint::key("z", "all", KeyCode::Char('z')),
    Hint::key("c", "new agent", KeyCode::Char('c')),
];

/// A stopped agent runs nothing, so only what works without its sandbox is offered.
const STOPPED_AGENT_HINTS: [Hint; 8] = [
    Hint::key("x", "start", KeyCode::Char('x')),
    Hint::key("enter", "fold", KeyCode::Enter),
    Hint::key("d", "delete", KeyCode::Char('d')),
    Hint::key("p", "provisioning", KeyCode::Char('p')),
    Hint::key("s", "describe", KeyCode::Char('s')),
    Hint::key("y", "yaml", KeyCode::Char('y')),
    Hint::key("z", "all", KeyCode::Char('z')),
    Hint::key("c", "new agent", KeyCode::Char('c')),
];

const SESSION_HINTS: [Hint; 9] = [
    Hint::key("enter", "attach", KeyCode::Enter),
    Hint::key("p", "prompt", KeyCode::Char('p')),
    Hint::key("o", "open…", KeyCode::Char('o')),
    Hint::key("a", "archive", KeyCode::Char('a')),
    Hint::key("d", "delete", KeyCode::Char('d')),
    Hint::key("s", "describe", KeyCode::Char('s')),
    Hint::key("y", "yaml", KeyCode::Char('y')),
    Hint::key("n", "new session", KeyCode::Char('n')),
    Hint::key("c", "new agent", KeyCode::Char('c')),
];

const ARCHIVED_SESSION_HINTS: [Hint; 7] = [
    Hint::key("a", "unarchive", KeyCode::Char('a')),
    Hint::key("o", "open…", KeyCode::Char('o')),
    Hint::key("d", "delete", KeyCode::Char('d')),
    Hint::key("s", "describe", KeyCode::Char('s')),
    Hint::key("y", "yaml", KeyCode::Char('y')),
    Hint::key("n", "new session", KeyCode::Char('n')),
    Hint::key("c", "new agent", KeyCode::Char('c')),
];

/// A stopped agent's session can only be put away or inspected until the agent starts.
const STOPPED_SESSION_HINTS: [Hint; 5] = [
    Hint::key("a", "archive", KeyCode::Char('a')),
    Hint::key("d", "delete", KeyCode::Char('d')),
    Hint::key("s", "describe", KeyCode::Char('s')),
    Hint::key("y", "yaml", KeyCode::Char('y')),
    Hint::key("c", "new agent", KeyCode::Char('c')),
];

const STOPPED_ARCHIVED_SESSION_HINTS: [Hint; 5] = [
    Hint::key("a", "unarchive", KeyCode::Char('a')),
    Hint::key("d", "delete", KeyCode::Char('d')),
    Hint::key("s", "describe", KeyCode::Char('s')),
    Hint::key("y", "yaml", KeyCode::Char('y')),
    Hint::key("c", "new agent", KeyCode::Char('c')),
];

const EMPTY_HINTS: [Hint; 1] = [Hint::key("c", "new agent", KeyCode::Char('c'))];

/// Every hint set the tree shows for its selection. The footer is sized for
/// the widest, so moving the selection never moves the tree.
pub(crate) const SELECTION_HINTS: [&[Hint]; 8] = [
    &AGENT_HINTS,
    &STOPPING_AGENT_HINTS,
    &STOPPED_AGENT_HINTS,
    &SESSION_HINTS,
    &ARCHIVED_SESSION_HINTS,
    &STOPPED_SESSION_HINTS,
    &STOPPED_ARCHIVED_SESSION_HINTS,
    &EMPTY_HINTS,
];

pub(crate) const HELP_HINTS: [Hint; 1] = [Hint::key("esc", "close", KeyCode::Esc)];

/// A titled group of keys in the help overlay.
pub(crate) type HelpSection = (&'static str, &'static [(&'static str, &'static str)]);

/// Every key the terminal UI accepts, in the help overlay's two columns.
pub(crate) const HELP: [&[HelpSection]; 2] = [
    &[
        (
            "Fleet",
            &[
                ("tab", "next session needing you"),
                ("j / k", "move"),
                ("enter", "fold, or attach a session"),
                ("z", "fold or unfold all"),
                ("X", "stop every agent at once"),
                ("A", "show or hide archived sessions"),
                ("/", "filter by name or state"),
                ("c", "create an agent"),
                ("F", "port forwards"),
                ("V", "volumes"),
                ("q", "quit"),
            ],
        ),
        (
            "Views and forms",
            &[
                ("j / k", "scroll a detail view"),
                ("o", "open, in forwards"),
                ("q / esc", "back, or close a form"),
                ("ctrl-b d", "detach from a session"),
            ],
        ),
    ],
    &[
        (
            "Selected agent",
            &[
                ("p", "follow provisioning"),
                ("s / y", "describe, or show YAML"),
                ("n", "new session"),
                ("o", "open in editor, desktop…"),
                ("e", "shell in its sandbox"),
                ("f", "forward a port"),
                ("x", "stop, or start"),
                ("r", "restart"),
                ("d", "delete"),
            ],
        ),
        (
            "Selected session",
            &[
                ("p", "prompt without attaching"),
                ("s / y", "describe, or show YAML"),
                ("n", "new session on its agent"),
                ("o", "open its agent"),
                ("a", "archive, or unarchive"),
                ("d", "delete"),
            ],
        ),
    ],
];

#[allow(
    clippy::struct_excessive_bools,
    reason = "independent display switches of one screen, not a state machine"
)]
pub(crate) struct App {
    pub(crate) agents: Vec<Agent>,
    pub(crate) sessions: Vec<Session>,
    pub(crate) groups: Vec<Group>,
    pub(crate) rows: Vec<Row>,
    pub(crate) collapsed: HashSet<String>,
    /// Shows only agents and sessions whose name, state, harness or model
    /// contains it, ignoring case; an agent that matches keeps all its sessions.
    pub(crate) filter: String,
    /// Selected tree row, kept by identity so a snapshot that reorders or
    /// reshapes the tree leaves it on the same agent or session.
    pub(crate) selection: Option<TreeRowId>,
    pub(crate) loaded: bool,
    /// Why the daemon cannot be watched; the last state it reported stays shown.
    pub(crate) connection_error: Option<String>,
    /// A failed action, shown until dismissed.
    pub(crate) error: Option<String>,
    pub(crate) detail: Option<Detail>,
    pub(crate) modal: Option<Modal>,
    pub(crate) forwards: Vec<ForwardEntry>,
    pub(crate) view: View,
    pub(crate) forward_selected: usize,
    /// Volumes, by name, as last reported.
    pub(crate) volumes: Vec<agent::volumes::Volume>,
    pub(crate) volume_selected: usize,
    /// How many ephemeral agents agentd left out of the last state, which belong to the clients
    /// that ran them, so the status line can say they exist.
    pub(crate) ephemeral_agents: usize,
    /// The space on the host filesystem holding the agents' disks, as agentd last reported it.
    pub(crate) host_disk: Option<agent::local::disk::DiskSpace>,
    pub(crate) creating: usize,
    /// Prompts being sent.
    pub(crate) prompting: usize,
    pub(crate) transcript: Option<Transcript>,
    /// The session whose turns are being loaded and its turn count when they
    /// were requested; one load runs at a time.
    turns_loading: Option<(String, SessionName, u64)>,
    /// The terminal is wide enough for the panel beside the tree, which shows
    /// the selected session's turns or the selected agent's status.
    pub(crate) side_panel: bool,
    /// Lists archived sessions, which are hidden otherwise.
    pub(crate) show_archived: bool,
    /// The outcome of a session change and when it was shown.
    pub(crate) notice: Option<(String, Instant)>,
    pub(crate) discovering: bool,
    /// Candidates found while another view was open, or why the definitions could not be listed.
    pub(crate) queued_candidates: Option<(Vec<ManifestCandidate>, Option<String>)>,
    pub(crate) discovering_volumes: bool,
    /// Editors and whether the terminal is remote, which the open menu depends on.
    pub(crate) environment: Environment,
    /// Whether OpenSSH reaches agents through the generated configuration, as
    /// it resolved the alias of the agent checked last.
    pub(crate) ssh_setup: SshSetup,
    /// Whether the SSH setup is to be checked again once an agent can be.
    pub(crate) ssh_check_due: bool,
    /// Whether an SSH setup check is running.
    pub(crate) ssh_checking: bool,
    /// The `Include` SSH setup adds, when the user's home is known.
    pub(crate) ssh_include: Option<agent::ssh::UserInclude>,
    /// Opens waiting in the background, at most one per agent and target.
    pub(crate) opening: Vec<(String, OpenTarget)>,
}

/// Display state of one process-owned port forward.
pub(crate) struct ForwardEntry {
    pub(crate) id: u64,
    pub(crate) agent: String,
    pub(crate) local: String,
    pub(crate) guest_port: u16,
    pub(crate) status: Option<String>,
    /// The forward stopped serving, so its address no longer works.
    pub(crate) finished: bool,
}

impl ForwardEntry {
    /// Renders the mapping as `LOCAL:GUEST`, keeping a non-loopback address.
    pub(crate) fn mapping(&self) -> String {
        let local = self.local.strip_prefix("127.0.0.1:").unwrap_or(&self.local);
        let mapping = format!("{local}:{}", self.guest_port);
        match self.label() {
            Some(label) => format!("{label} {mapping}"),
            None => mapping,
        }
    }

    /// Names a forward to the desktop.
    pub(crate) const fn label(&self) -> Option<&'static str> {
        agent::launch::forward_label(self.guest_port)
    }

    /// The address that opens the forward: a VNC client for the RFB port, a browser otherwise.
    pub(crate) fn url(&self) -> String {
        agent::launch::forward_url(&self.local, self.guest_port)
    }
}

/// Which main screen the TUI is showing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum View {
    Tree,
    Forwards,
    Volumes,
}

pub(crate) struct Group {
    pub(crate) agent: usize,
    pub(crate) sessions: Vec<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Row {
    Agent(usize),
    Session { group: usize, position: usize },
}

pub(crate) struct Detail {
    pub(crate) title: String,
    pub(crate) lines: Vec<String>,
    pub(crate) scroll: usize,
    /// Agent whose provisioning the detail follows; its lines are replaced as
    /// progress arrives.
    pub(crate) follows: Option<String>,
    /// Furthest scroll that still fills the view, recorded by the last draw,
    /// which wraps long lines into more rows than `lines` has.
    pub(crate) scroll_limit: Cell<Option<usize>>,
}

impl Detail {
    /// Moves the scroll by `delta` rows within what the last draw can show.
    /// Before the first draw, every line may start the view.
    fn scroll_by(&mut self, delta: isize) {
        let limit = self
            .scroll_limit
            .get()
            .unwrap_or_else(|| self.lines.len().saturating_sub(1));
        self.scroll = offset_clamped(self.scroll.min(limit), limit, delta);
    }

    pub(crate) const fn text(title: String, lines: Vec<String>) -> Self {
        Self {
            title,
            lines,
            scroll: 0,
            follows: None,
            scroll_limit: Cell::new(None),
        }
    }

    fn provisioning(agent: String) -> Self {
        Self {
            title: format!("agent/{agent} provisioning"),
            lines: vec!["Waiting for agentd…".to_owned()],
            scroll: 0,
            follows: Some(agent),
            scroll_limit: Cell::new(None),
        }
    }
}

pub(crate) enum Modal {
    ConfirmDelete {
        agent: String,
        sessions: usize,
    },
    ConfirmStop {
        agent: String,
    },
    ConfirmRestart {
        agent: String,
    },
    /// The emergency stop: every running agent, ended at once.
    ConfirmStopAll {
        agents: Vec<String>,
    },
    ConfirmDeleteSession {
        agent: String,
        session: SessionName,
    },
    /// Names the agents still using the volume, which it goes after.
    ConfirmDeleteVolume {
        volume: String,
        agents: Vec<String>,
    },
    NewSession(SessionForm),
    CreateAgent(CreateForm),
    ApplyVolume(VolumeForm),
    PortForward(ForwardForm),
    Filter,
    Prompt(PromptForm),
    Help,
    Open(OpenMenu),
    /// Asks before quitting closes the forwards this TUI holds open.
    ConfirmQuit,
    /// Asks before adding `include` to the user's OpenSSH configuration, then
    /// opens `then` in `agent`.
    ConfirmSshSetup {
        agent: String,
        include: agent::ssh::UserInclude,
        then: Option<OpenTarget>,
    },
    /// Asks before letting agents read files that may hold real keys, then does `then` again,
    /// naming them.
    ConfirmExposedFiles {
        /// Who would read them, such as `agent/reviewer`.
        reader: String,
        /// What agentd does with them once the person agrees, such as `Mount`.
        action: &'static str,
        files: Vec<agent::exposed::ExposedFile>,
        then: Box<Action>,
    },
}

impl Modal {
    /// What answering yes to a question does. Other modals ask none.
    fn confirmed(self) -> Action {
        match self {
            Self::ConfirmDelete { agent, .. } => Action::Delete { agent },
            Self::ConfirmStop { agent } => Action::SetRunState {
                agent,
                state: RunState::Stopped,
            },
            Self::ConfirmRestart { agent } => Action::Restart { agent },
            Self::ConfirmStopAll { agents } => Action::StopAll { agents },
            Self::ConfirmDeleteSession { agent, session } => Action::DeleteSession { agent, session },
            Self::ConfirmDeleteVolume { volume, .. } => Action::DeleteVolume { volume },
            Self::ConfirmQuit => Action::Quit,
            Self::ConfirmExposedFiles { then, .. } => *then,
            _ => Action::None,
        }
    }
}

/// A prompt for a running session, sent without attaching to it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PromptForm {
    pub(crate) agent: String,
    pub(crate) session: SessionName,
    pub(crate) input: String,
    /// Why the last attempt to send the input failed.
    pub(crate) error: Option<String>,
}

impl PromptForm {
    /// Applies one key press; a submitted or cancelled form returns its Action.
    fn key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::Esc => return Some(Action::None),
            KeyCode::Enter if self.input.trim().is_empty() => self.error = Some("type a prompt to send".into()),
            KeyCode::Enter => return Some(Action::Prompt(self.clone())),
            KeyCode::Backspace => {
                self.input.pop();
                self.error = None;
            }
            KeyCode::Char(character)
                if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() && !character.is_control() =>
            {
                self.input.push(character);
                self.error = None;
            }
            _ => {}
        }
        None
    }
}

/// The selected session's most recent turns, shown beside the tree.
pub(crate) struct Transcript {
    pub(crate) agent: String,
    pub(crate) session: SessionName,
    /// The session's turn count when the turns were last requested, if they
    /// were; a change reloads them.
    requested_at: Option<u64>,
    pub(crate) turns: Vec<Turn>,
    pub(crate) loading: bool,
    pub(crate) error: Option<String>,
    /// The session's agent is stopped, so its turns, which live in the guest, are not read.
    pub(crate) stopped: bool,
}

/// Text field of the new session form that typing edits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SessionField {
    Name,
    Model,
    Effort,
}

impl SessionField {
    const ORDER: [Self; 3] = [Self::Name, Self::Model, Self::Effort];

    fn next(self) -> Self {
        let index = Self::ORDER.iter().position(|field| *field == self).unwrap_or_default();
        Self::ORDER[(index + 1) % Self::ORDER.len()]
    }

    fn previous(self) -> Self {
        let index = Self::ORDER.iter().position(|field| *field == self).unwrap_or_default();
        Self::ORDER[(index + Self::ORDER.len() - 1) % Self::ORDER.len()]
    }
}

/// New session form state: a name, optional model and effort, and a harness picker.
///
/// An empty name field stands for a generated name. Empty model and effort fields
/// leave the choice to the daemon, which applies the selected installation's
/// manifest defaults and then the harness's own.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SessionForm {
    pub(crate) agent: String,
    pub(crate) name: String,
    /// The name the session gets while the name field is empty, free when the form opened.
    pub(crate) generated: Option<SessionName>,
    pub(crate) model: String,
    pub(crate) effort: String,
    pub(crate) field: SessionField,
    pub(crate) harnesses: Vec<HarnessSpec>,
    pub(crate) harness: usize,
    pub(crate) error: Option<String>,
}

impl SessionForm {
    /// The installation the harness picker currently selects.
    pub(crate) fn installation(&self) -> Option<&HarnessSpec> {
        self.harnesses.get(self.harness)
    }

    /// Manifest default that applies while the model field is empty.
    pub(crate) fn model_default(&self) -> Option<&str> {
        self.installation()
            .and_then(|installation| installation.defaults.model_str())
    }

    /// Manifest default that applies while the effort field is empty.
    pub(crate) fn effort_default(&self) -> Option<&str> {
        self.installation()
            .and_then(|installation| installation.defaults.effort_str())
    }

    /// Applies one key; `Some` closes the form with the returned action.
    fn key(&mut self, key: KeyEvent, sessions: &[Session]) -> Option<Action> {
        match key.code {
            KeyCode::Esc => return Some(Action::None),
            KeyCode::Enter => match self.submit(sessions) {
                Ok(action) => return Some(action),
                Err(invalid) => self.error = Some(invalid),
            },
            KeyCode::Tab | KeyCode::Down => self.field = self.field.next(),
            KeyCode::BackTab | KeyCode::Up => self.field = self.field.previous(),
            KeyCode::Right => self.harness = (self.harness + 1) % self.harnesses.len().max(1),
            KeyCode::Left => {
                self.harness = self
                    .harness
                    .checked_sub(1)
                    .unwrap_or_else(|| self.harnesses.len().saturating_sub(1));
            }
            KeyCode::Backspace => {
                self.value_mut().pop();
                self.error = None;
            }
            KeyCode::Char(character)
                if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() && self.accepts(character) =>
            {
                self.value_mut().push(character);
                self.error = None;
            }
            _ => {}
        }
        None
    }

    /// Validates the form. An existing name is rejected, because ensuring it
    /// would attach to that session instead of creating one.
    fn submit(&self, sessions: &[Session]) -> Result<Action, String> {
        let session = match &self.generated {
            Some(generated) if self.name.is_empty() => generated.clone(),
            _ => SessionName::new(self.name.clone()).map_err(|invalid| invalid.to_string())?,
        };
        if sessions
            .iter()
            .any(|existing| existing.agent == self.agent && existing.name == session)
        {
            return Err(format!("session {:?} already exists", session.as_str()));
        }
        let Some(installation) = self.installation() else {
            return Ok(Action::None);
        };
        let model = (!self.model.is_empty())
            .then(|| Model::new(self.model.clone()))
            .transpose()
            .map_err(|invalid| invalid.to_string())?;
        let effort = (!self.effort.is_empty())
            .then(|| Effort::new(self.effort.clone()))
            .transpose()
            .map_err(|invalid| invalid.to_string())?;
        Ok(Action::CreateSession {
            agent: self.agent.clone(),
            session,
            harness: installation.kind,
            model_selection: ModelSelection { model, effort },
        })
    }

    const fn value_mut(&mut self) -> &mut String {
        match self.field {
            SessionField::Name => &mut self.name,
            SessionField::Model => &mut self.model,
            SessionField::Effort => &mut self.effort,
        }
    }

    /// Whether typing `character` into the focused field is accepted. The name
    /// field admits only valid characters; a model or effort keeps whatever was
    /// typed, so an invalid value is reported on submission instead of being
    /// silently reshaped into a different valid one.
    fn accepts(&self, character: char) -> bool {
        match self.field {
            SessionField::Name => {
                (character.is_ascii_alphanumeric() || matches!(character, '-' | '_')) && self.name.len() < 64
            }
            SessionField::Model => !character.is_control() && self.model.chars().count() < 128,
            SessionField::Effort => !character.is_control() && self.effort.chars().count() < 128,
        }
    }
}

/// One manifest source offered by the create-agent picker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ManifestCandidate {
    /// Full path of the manifest file.
    pub(crate) path: PathBuf,
    /// Decoded `metadata.name`, or why the manifest cannot be used.
    pub(crate) name: Result<String, String>,
    /// The reference agentd runs it by, for one of agentd's definitions, whose manifest is
    /// agentd's copy of it.
    pub(crate) reference: Option<String>,
    /// How many of its bind mounts name no source, so an agent needs a folder for each.
    pub(crate) slots: usize,
    /// The folder an agent made from it works on: the working directory, when it needs one.
    pub(crate) folder: Option<PathBuf>,
    /// Other path spellings discovered for the same canonical file.
    equivalent_paths: Vec<PathBuf>,
}

impl ManifestCandidate {
    pub(crate) const fn new(path: PathBuf, name: Result<String, String>) -> Self {
        Self {
            path,
            name,
            reference: None,
            slots: 0,
            folder: None,
            equivalent_paths: Vec::new(),
        }
    }

    /// The candidate for agentd's definition `reference`, whose manifest is at `self.path`.
    pub(crate) fn referenced_as(mut self, reference: String) -> Self {
        self.reference = Some(reference);
        self
    }

    pub(crate) fn add_equivalent_path(&mut self, path: PathBuf) {
        if self.path != path && !self.equivalent_paths.contains(&path) {
            self.equivalent_paths.push(path);
        }
    }

    pub(crate) fn matches_path(&self, path: &Path) -> bool {
        self.path == path || self.equivalent_paths.iter().any(|candidate| candidate == path)
    }
}

/// One agent's default manifest and variant leaves.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AgentDefinition {
    /// Directory containing the agent's `agent.yaml`.
    pub(crate) directory: PathBuf,
    /// Manifest leaves in picker order, with `agent.yaml` first.
    pub(crate) variants: Vec<ManifestCandidate>,
}

impl AgentDefinition {
    /// The reference agentd runs it by, for one of agentd's definitions.
    pub(crate) fn reference(&self) -> Option<&str> {
        self.variants.first()?.reference.as_deref()
    }

    /// User-facing agent label: the reference of one of agentd's definitions, else taken from the
    /// expanded default when possible.
    pub(crate) fn label(&self) -> String {
        if let Some(reference) = self.reference() {
            return reference.to_owned();
        }
        self.variants
            .iter()
            .find(|candidate| {
                candidate
                    .path
                    .file_name()
                    .is_some_and(|name| name == agent::manifest::MANIFEST_FILE)
            })
            .or_else(|| self.variants.first())
            .and_then(|candidate| candidate.name.as_ref().ok())
            .cloned()
            .or_else(|| {
                self.directory
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| self.directory.display().to_string())
    }
}

/// Focused field of the create-agent form.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CreateField {
    Agent,
    Variant,
    Name,
    EnvironmentFile,
}

impl CreateField {
    const ORDER: [Self; 4] = [Self::Agent, Self::Variant, Self::Name, Self::EnvironmentFile];

    fn next(self) -> Self {
        let index = Self::ORDER.iter().position(|field| *field == self).unwrap_or_default();
        Self::ORDER[(index + 1) % Self::ORDER.len()]
    }

    fn previous(self) -> Self {
        let index = Self::ORDER.iter().position(|field| *field == self).unwrap_or_default();
        Self::ORDER[(index + Self::ORDER.len() - 1) % Self::ORDER.len()]
    }
}

/// Create-agent form state: independent agent and variant pickers plus apply overrides.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CreateForm {
    pub(crate) agents: Vec<AgentDefinition>,
    pub(crate) agent: usize,
    pub(crate) variant: usize,
    pub(crate) field: CreateField,
    pub(crate) name: String,
    pub(crate) env_file: String,
    pub(crate) error: Option<String>,
}

impl CreateForm {
    /// Groups discovered leaves by sibling directory and preselects exact provenance.
    pub(crate) fn new(candidates: Vec<ManifestCandidate>, selected_path: Option<&Path>) -> Self {
        let mut agents = Vec::<AgentDefinition>::new();
        for candidate in candidates {
            let directory = candidate.path.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
            if let Some(agent) = agents.iter_mut().find(|agent| agent.directory == directory) {
                agent.variants.push(candidate);
            } else {
                agents.push(AgentDefinition {
                    directory,
                    variants: vec![candidate],
                });
            }
        }
        for agent in &mut agents {
            agent.variants.sort_by_key(|candidate| {
                (
                    candidate
                        .path
                        .file_name()
                        .is_none_or(|name| name != agent::manifest::MANIFEST_FILE),
                    candidate.path.clone(),
                )
            });
        }
        let selected = selected_path.and_then(|selected| {
            agents.iter().enumerate().find_map(|(agent_index, agent)| {
                agent
                    .variants
                    .iter()
                    .position(|candidate| candidate.matches_path(selected))
                    .map(|variant| (agent_index, variant))
            })
        });
        let (agent, variant) = selected.unwrap_or_default();
        Self {
            agents,
            agent,
            variant,
            field: CreateField::Agent,
            name: String::new(),
            env_file: String::new(),
            error: None,
        }
    }

    pub(crate) fn agent(&self) -> Option<&AgentDefinition> {
        self.agents.get(self.agent)
    }

    pub(crate) fn candidate(&self) -> Option<&ManifestCandidate> {
        self.agent()?.variants.get(self.variant)
    }

    pub(crate) fn variant_label(&self) -> Option<String> {
        let path = &self.candidate()?.path;
        if path
            .file_name()
            .is_some_and(|name| name == agent::manifest::MANIFEST_FILE)
        {
            Some("default".into())
        } else {
            agent::manifest::variant_from_filename(path)
                .map(String::from)
                .or_else(|| path.file_name().map(|name| name.to_string_lossy().into_owned()))
        }
    }

    /// Suggests the selected manifest's name with the first free number, such as `worker-1`, shown grayed while
    /// nothing is typed.
    pub(crate) fn placeholder(&self, agents: &[Agent]) -> Option<String> {
        let name = self.candidate()?.name.as_deref().ok()?;
        Some(numbered_name(name, agents))
    }

    /// Applies one key press; a submitted or cancelled form returns its Action.
    fn key(&mut self, key: KeyEvent, agents: &[Agent]) -> Option<Action> {
        match key.code {
            KeyCode::Esc => return Some(Action::None),
            KeyCode::Enter => match self.submission(agents) {
                Ok(action) => return Some(action),
                Err(invalid) => self.error = Some(invalid),
            },
            KeyCode::Tab | KeyCode::Down => {
                self.field = self.field.next();
                self.error = None;
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.field = self.field.previous();
                self.error = None;
            }
            KeyCode::Right => self.select(1),
            KeyCode::Left => self.select(-1),
            KeyCode::Backspace if matches!(self.field, CreateField::Name | CreateField::EnvironmentFile) => {
                match self.field {
                    CreateField::Name => {
                        self.name.pop();
                    }
                    CreateField::EnvironmentFile => {
                        self.env_file.pop();
                    }
                    CreateField::Agent | CreateField::Variant => {}
                }
                self.error = None;
            }
            KeyCode::Char(character)
                if self.field == CreateField::Name
                    && key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
                    && ::sandbox::SandboxName::accepts(character)
                    && self.name.len() < ::sandbox::MAX_SANDBOX_NAME_BYTES =>
            {
                self.name.push(character);
                self.error = None;
            }
            KeyCode::Char(character)
                if self.field == CreateField::EnvironmentFile
                    && key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
                    && !character.is_control()
                    && self.env_file.len() < 4096 =>
            {
                self.env_file.push(character);
                self.error = None;
            }
            _ => {}
        }
        None
    }

    fn select(&mut self, delta: isize) {
        match self.field {
            CreateField::Agent => {
                self.agent = wrapped_index(self.agent, self.agents.len(), delta);
                self.variant = 0;
            }
            CreateField::Variant => {
                let length = self.agent().map_or(0, |agent| agent.variants.len());
                self.variant = wrapped_index(self.variant, length, delta);
            }
            CreateField::Name | CreateField::EnvironmentFile => return,
        }
        self.error = None;
    }

    fn submission(&self, agents: &[Agent]) -> Result<Action, String> {
        let candidate = self
            .candidate()
            .ok_or_else(|| "no agent manifests found; apply one with agentctl apply".to_owned())?;
        let manifest_name = candidate.name.as_ref().map_err(Clone::clone)?;
        if candidate.reference.is_some() && !self.env_file.is_empty() {
            return Err("agentd's definitions read no environment file".to_owned());
        }
        match (candidate.slots, &candidate.folder) {
            (0, _) | (1, Some(_)) => {}
            (1, None) => return Err("this definition works on a folder; start the TUI in it".to_owned()),
            (slots, _) => {
                return Err(format!(
                    "this definition needs {slots} folders; run it with agentctl run --mount SOURCE:TARGET"
                ));
            }
        }
        let name = if self.name.is_empty() {
            numbered_name(manifest_name, agents)
        } else {
            self.name.clone()
        };
        ::sandbox::SandboxName::new(name.clone()).map_err(|invalid| format!("name: {invalid}"))?;
        if agents.iter().any(|agent| agent.metadata.name == name) {
            return Err(format!("agent {name:?} already exists"));
        }
        Ok(Action::CreateAgent {
            manifest: candidate.path.clone(),
            name,
            env_file: (!self.env_file.is_empty()).then(|| PathBuf::from(&self.env_file)),
            folder: candidate.folder.clone().filter(|_| candidate.slots == 1),
            allow_exposed_files: BTreeSet::new(),
            form: self.clone(),
        })
    }
}

/// Returns `name-N` for the lowest N from 1 that no agent uses, or `name` itself when no numbered name fits.
fn numbered_name(name: &str, agents: &[Agent]) -> String {
    (1..=u32::MAX)
        .map(|number| format!("{name}-{number}"))
        .take_while(|numbered| numbered.len() <= ::sandbox::MAX_SANDBOX_NAME_BYTES)
        .find(|numbered| agents.iter().all(|agent| agent.metadata.name != *numbered))
        .unwrap_or_else(|| name.to_owned())
}

fn wrapped_index(current: usize, length: usize, delta: isize) -> usize {
    if length == 0 {
        return 0;
    }
    let length = isize::try_from(length).unwrap_or(1);
    let current = isize::try_from(current).unwrap_or_default();
    usize::try_from((current + delta).rem_euclid(length)).unwrap_or_default()
}

/// Apply-volume form state: a picker over the volume manifests discovered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct VolumeForm {
    pub(crate) candidates: Vec<ManifestCandidate>,
    pub(crate) selected: usize,
    pub(crate) error: Option<String>,
}

impl VolumeForm {
    /// Preselects the first manifest declaring a volume that does not exist yet, since the form is
    /// opened to add one.
    pub(crate) fn new(candidates: Vec<ManifestCandidate>, volumes: &[agent::volumes::Volume]) -> Self {
        let selected = candidates
            .iter()
            .position(|candidate| {
                candidate
                    .name
                    .as_ref()
                    .is_ok_and(|name| volumes.iter().all(|volume| volume.metadata.name != *name))
            })
            .unwrap_or_default();
        Self {
            candidates,
            selected,
            error: None,
        }
    }

    pub(crate) fn candidate(&self) -> Option<&ManifestCandidate> {
        self.candidates.get(self.selected)
    }

    /// Applies one key press; a submitted or cancelled form returns its Action.
    fn key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::Esc => return Some(Action::None),
            KeyCode::Enter => match self.submission() {
                Ok(action) => return Some(action),
                Err(invalid) => self.error = Some(invalid),
            },
            KeyCode::Down | KeyCode::Right | KeyCode::Tab | KeyCode::Char('j') => self.select(1),
            KeyCode::Up | KeyCode::Left | KeyCode::BackTab | KeyCode::Char('k') => self.select(-1),
            _ => {}
        }
        None
    }

    fn select(&mut self, delta: isize) {
        self.selected = wrapped_index(self.selected, self.candidates.len(), delta);
        self.error = None;
    }

    fn submission(&self) -> Result<Action, String> {
        let candidate = self.candidate().ok_or_else(|| {
            "no volume manifests found under agents/; write one with kind: Volume, or apply one with agentctl apply -f"
                .to_owned()
        })?;
        candidate.name.as_ref().map_err(Clone::clone)?;
        Ok(Action::ApplyVolume {
            manifest: candidate.path.clone(),
            name: None,
            allow_exposed_files: BTreeSet::new(),
            form: Some(self.clone()),
        })
    }
}

/// k9s-style port-forward form state.
pub(crate) struct ForwardForm {
    pub(crate) agent: String,
    pub(crate) address: String,
    pub(crate) local: String,
    pub(crate) guest: String,
    pub(crate) field: ForwardField,
    pub(crate) error: Option<String>,
    pub(crate) replace: Option<u64>,
}

impl ForwardForm {
    /// Reopens the form for a mapping the runtime rejected, keeping its values.
    pub(crate) fn rejected(agent: String, spec: &ForwardSpec, replace: Option<u64>, error: String) -> Self {
        Self {
            agent,
            address: spec.address.to_string(),
            local: if spec.local_port == 0 {
                String::new()
            } else {
                spec.local_port.to_string()
            },
            guest: spec.guest_port.to_string(),
            field: ForwardField::Address,
            error: Some(bind_hint(spec, error)),
            replace,
        }
    }

    /// Applies one key press; a submitted or cancelled form returns its Action.
    fn key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::Esc => return Some(Action::None),
            KeyCode::Enter => {
                let local = if self.local.is_empty() {
                    &self.guest
                } else {
                    &self.local
                };
                match ForwardSpec::parse(&format!("{}:{local}:{}", self.address, self.guest)) {
                    Ok(spec) => {
                        return Some(Action::CreateForward {
                            agent: self.agent.clone(),
                            spec,
                            replace: self.replace,
                        });
                    }
                    Err(invalid) => self.error = Some(invalid),
                }
            }
            KeyCode::Tab | KeyCode::Down => self.field = self.field.next(),
            KeyCode::BackTab | KeyCode::Up => self.field = self.field.previous(),
            KeyCode::Backspace => {
                self.field_text().pop();
                self.error = None;
            }
            KeyCode::Char(character)
                if key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
                    && forward_field_accepts(self.field, character) =>
            {
                let text = self.field_text();
                if text.len() < 45 {
                    text.push(character);
                    self.error = None;
                }
            }
            _ => {}
        }
        None
    }

    const fn field_text(&mut self) -> &mut String {
        match self.field {
            ForwardField::Address => &mut self.address,
            ForwardField::LocalPort => &mut self.local,
            ForwardField::GuestPort => &mut self.guest,
        }
    }
}

/// One editable field of the port-forward form.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ForwardField {
    Address,
    LocalPort,
    GuestPort,
}

/// A semantic interaction emitted by the renderer's hit map.
///
/// Mouse input uses these instead of terminal coordinates so layout remains
/// entirely owned by the renderer. Keyboard-shaped controls deliberately flow
/// back through `on_key` to keep both input methods equivalent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MouseAction {
    Key(KeyCode, KeyModifiers),
    Select(RowTarget),
    Primary(RowTarget),
    FoldTree(String),
    MoveTree(isize),
    MoveForward(isize),
    MoveVolume(isize),
    ScrollDetail(isize),
    FocusSessionField(SessionField),
    SelectHarness(usize),
    FocusCreateField(CreateField),
    SelectCreate {
        field: CreateField,
        delta: isize,
    },
    FocusForwardField(ForwardField),
    /// Moves the apply volume form's picker by this many manifests.
    SelectVolumeManifest(isize),
    /// Chooses the open menu's item at this index.
    ChooseOpen(usize),
}

/// A rendered row whose selection is owned by the application.
///
/// Targets name the resource rather than its position, so a click acts on the
/// row that was drawn even when a newer snapshot has moved it since.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum RowTarget {
    Tree(TreeRowId),
    /// A port forward by its stable ID.
    Forward(u64),
    /// A volume by its name.
    Volume(String),
}

/// Identity of one tree row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TreeRowId {
    Agent(String),
    Session { agent: String, session: SessionName },
}

impl ForwardField {
    const fn next(self) -> Self {
        match self {
            Self::Address => Self::LocalPort,
            Self::LocalPort => Self::GuestPort,
            Self::GuestPort => Self::Address,
        }
    }

    const fn previous(self) -> Self {
        match self {
            Self::Address => Self::GuestPort,
            Self::LocalPort => Self::Address,
            Self::GuestPort => Self::LocalPort,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Action {
    None,
    Quit,
    /// Ends every listed agent's VM at once, keeping its disk.
    StopAll {
        agents: Vec<String>,
    },
    Attach {
        agent: String,
        session: SessionName,
    },
    CreateSession {
        agent: String,
        session: SessionName,
        harness: Harness,
        model_selection: ModelSelection,
    },
    OpenCreate,
    CreateAgent {
        manifest: PathBuf,
        name: String,
        env_file: Option<PathBuf>,
        /// The folder for the definition's one bind mount without a source.
        folder: Option<PathBuf>,
        /// The files that may hold real keys the person agreed to let the agent read.
        allow_exposed_files: BTreeSet<PathBuf>,
        form: CreateForm,
    },
    Exec {
        agent: String,
    },
    Prompt(PromptForm),
    Delete {
        agent: String,
    },
    SetRunState {
        agent: String,
        state: RunState,
    },
    Restart {
        agent: String,
    },
    DeleteVolume {
        volume: String,
    },
    /// Discovers volume manifests to offer in the apply volume form.
    OpenApplyVolume,
    /// Applies a volume manifest, as the volume `name` when given rather than the manifest's. A
    /// rejection reopens `form`, when it came from one.
    ApplyVolume {
        manifest: PathBuf,
        name: Option<String>,
        /// The files that may hold real keys the person agreed to let the volume's agents read.
        allow_exposed_files: BTreeSet<PathBuf>,
        form: Option<VolumeForm>,
    },
    DeleteSession {
        agent: String,
        session: SessionName,
    },
    SetArchived {
        agent: String,
        session: SessionName,
        archived: bool,
    },
    CreateForward {
        agent: String,
        spec: ForwardSpec,
        replace: Option<u64>,
    },
    DeleteForward {
        id: u64,
    },
    Open {
        agent: String,
        target: OpenTarget,
    },
    /// Adds `include`, then opens `then`.
    SetUpSsh {
        include: agent::ssh::UserInclude,
        then: Option<(String, OpenTarget)>,
    },
    /// Opens an address on this machine.
    OpenUrl(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Tone {
    Green,
    Yellow,
    Cyan,
    Gray,
    Red,
}

/// One tree row as the renderer draws it.
pub(crate) struct RowView {
    pub(crate) agent: bool,
    /// A session waits for input, or an agent has one that does.
    pub(crate) attention: bool,
    /// An agent's fold marker or a session's state glyph, readable without color.
    pub(crate) marker: &'static str,
    pub(crate) name: String,
    pub(crate) state: &'static str,
    pub(crate) tone: Tone,
    /// How long the row has been in its state, when known.
    pub(crate) since: String,
    pub(crate) detail: String,
    /// The detail is a failure message; when it does not fit, its end, where
    /// the cause is, is kept.
    pub(crate) detail_keeps_end: bool,
    pub(crate) age: String,
}

/// Sessions by state and agents provisioning, for the header.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct TriageCounts {
    pub(crate) needs_you: usize,
    pub(crate) working: usize,
    pub(crate) starting: usize,
    pub(crate) idle: usize,
    pub(crate) failed: usize,
    pub(crate) provisioning: usize,
    pub(crate) archived: usize,
}

impl App {
    pub(crate) fn new() -> Self {
        Self {
            agents: Vec::new(),
            sessions: Vec::new(),
            groups: Vec::new(),
            rows: Vec::new(),
            collapsed: HashSet::new(),
            filter: String::new(),
            selection: None,
            loaded: false,
            connection_error: None,
            error: None,
            detail: None,
            modal: None,
            forwards: Vec::new(),
            view: View::Tree,
            forward_selected: 0,
            volumes: Vec::new(),
            volume_selected: 0,
            ephemeral_agents: 0,
            host_disk: None,
            creating: 0,
            prompting: 0,
            transcript: None,
            turns_loading: None,
            side_panel: false,
            show_archived: false,
            notice: None,
            discovering: false,
            discovering_volumes: false,
            queued_candidates: None,
            environment: Environment::default(),
            ssh_setup: SshSetup::Unknown,
            ssh_check_due: true,
            ssh_checking: false,
            ssh_include: None,
            opening: Vec::new(),
        }
    }

    pub(crate) fn apply_snapshot(&mut self, mut agents: Vec<Agent>, mut sessions: Vec<Session>) {
        agents.sort_by(|left, right| left.metadata.name.cmp(&right.metadata.name));
        sessions.sort_by(|left, right| left.agent.cmp(&right.agent).then_with(|| left.name.cmp(&right.name)));
        // The selection's position is read before the rows it indexes are replaced.
        let fallback = self.selected_index().unwrap_or_default();
        self.agents = agents;
        self.sessions = sessions;
        self.loaded = true;
        self.rebuild_from(fallback);
    }

    /// Rebuilds the tree. A selected session hidden by folding its agent leaves
    /// the selection on that agent; any other selection whose row disappeared
    /// falls back to the row now at its former position.
    pub(crate) fn rebuild(&mut self) {
        self.rebuild_from(self.selected_index().unwrap_or_default());
    }

    fn rebuild_from(&mut self, fallback: usize) {
        self.groups = self
            .agents
            .iter()
            .enumerate()
            .map(|(index, agent)| Group {
                agent: index,
                sessions: self
                    .sessions
                    .iter()
                    .enumerate()
                    .filter(|(_, session)| session.agent == agent.metadata.name)
                    .map(|(session_index, _)| session_index)
                    .collect(),
            })
            .collect();
        self.rows = self
            .groups
            .iter()
            .enumerate()
            .flat_map(|(group_index, group)| {
                let Some(agent) = self.agents.get(group.agent) else {
                    return Vec::new();
                };
                let agent_matches = self.agent_matches(agent);
                let sessions = self.listed_positions(group, agent_matches);
                if !agent_matches && sessions.is_empty() {
                    return Vec::new();
                }
                let mut rows = vec![Row::Agent(group_index)];
                // Folding hides sessions only while nothing is filtered, so a match is never hidden.
                if self.filter.is_empty() && self.collapsed.contains(&agent.metadata.name) {
                    return rows;
                }
                rows.extend(sessions.into_iter().map(|position| Row::Session {
                    group: group_index,
                    position,
                }));
                rows
            })
            .collect();
        if self.selected_index().is_none() {
            let agent = match &self.selection {
                Some(TreeRowId::Session { agent, session }) => self.session_or_agent_near(agent, session),
                _ => None,
            };
            self.selection = agent.or_else(|| self.tree_id_at(fallback.min(self.rows.len().saturating_sub(1))));
        }
    }

    /// Where the selection goes when its session's row disappeared: the listed
    /// session of the same agent that follows it by name, the one before it
    /// when it was the last, or else the agent. Archiving or deleting one
    /// session after another then needs no move between them, however many
    /// rows a snapshot, the filter or showing archived sessions removed.
    fn session_or_agent_near(&self, agent: &str, name: &SessionName) -> Option<TreeRowId> {
        let listed = (0..self.rows.len())
            .filter_map(|index| match self.tree_id_at(index)? {
                TreeRowId::Session { agent: owner, session } if owner == agent => Some(session),
                _ => None,
            })
            .collect::<Vec<_>>();
        listed
            .iter()
            .find(|session| *session > name)
            .or_else(|| listed.iter().rev().find(|session| *session < name))
            .map(|session| TreeRowId::Session {
                agent: agent.to_owned(),
                session: session.clone(),
            })
            .or_else(|| Some(TreeRowId::Agent(agent.to_owned())).filter(|id| self.tree_index(id).is_some()))
    }

    fn agent_matches(&self, agent: &Agent) -> bool {
        self.matches(&agent.metadata.name) || self.matches(agent_state(agent).label)
    }

    /// Positions of the group's sessions the tree lists, folded or not: the
    /// shown ones, and while filtered, those matching or of a matching agent.
    fn listed_positions(&self, group: &Group, agent_matches: bool) -> Vec<usize> {
        (0..group.sessions.len())
            .filter(|position| {
                self.sessions
                    .get(group.sessions[*position])
                    .is_some_and(|session| self.lists(session) && (agent_matches || self.session_matches(session)))
            })
            .collect()
    }

    /// Whether the tree lists this session when nothing is filtered or folded.
    const fn lists(&self, session: &Session) -> bool {
        self.show_archived || !session.is_archived()
    }

    fn matches(&self, value: &str) -> bool {
        value.to_lowercase().contains(&self.filter.to_lowercase())
    }

    fn session_matches(&self, session: &Session) -> bool {
        let (_, _, state) = session_state(session.status.state);
        [
            session.name.as_str(),
            state,
            harness_label(session.harness),
            session.model_selection.model_str().unwrap_or_default(),
        ]
        .into_iter()
        .any(|value| self.matches(value))
    }

    /// Selects the next session waiting for input in tree order, after the
    /// selection and wrapping around. The header counts every such session, so
    /// one in a folded agent is unfolded and one the filter hides clears it.
    /// An archived session is neither counted nor selected, as nobody answers it.
    fn select_next_needing_input(&mut self) {
        let order = self
            .groups
            .iter()
            .filter_map(|group| {
                let agent = self.agents.get(group.agent)?;
                let sessions = group.sessions.iter().filter_map(|index| self.sessions.get(*index));
                Some(
                    std::iter::once((TreeRowId::Agent(agent.metadata.name.clone()), None)).chain(sessions.map(
                        |session| {
                            (
                                TreeRowId::Session {
                                    agent: session.agent.clone(),
                                    session: session.name.clone(),
                                },
                                Some(session),
                            )
                        },
                    )),
                )
            })
            .flatten()
            .collect::<Vec<_>>();
        let start = self
            .selection
            .as_ref()
            .and_then(|selection| order.iter().position(|(id, _)| id == selection))
            .map_or(0, |index| index + 1);
        let Some((target, session)) = (0..order.len())
            .map(|step| &order[(start + step) % order.len()])
            .find(|(_, session)| session.is_some_and(needs_you))
        else {
            return;
        };
        if let Some(session) = session {
            if !self.session_matches(session) && !self.matches(&session.agent) {
                self.filter.clear();
            }
            self.collapsed.remove(&session.agent);
        }
        self.selection = Some(target.clone());
        self.rebuild();
    }

    pub(crate) fn selected_row(&self) -> Option<Row> {
        self.rows.get(self.selected_index()?).copied()
    }

    pub(crate) fn selected_index(&self) -> Option<usize> {
        self.tree_index(self.selection.as_ref()?)
    }

    /// Identity of the row at `index`.
    pub(crate) fn tree_id_at(&self, index: usize) -> Option<TreeRowId> {
        match *self.rows.get(index)? {
            Row::Agent(group) => Some(TreeRowId::Agent(self.group_agent(group)?.metadata.name.clone())),
            Row::Session { group, position } => {
                let session = self.group_session(group, position)?;
                Some(TreeRowId::Session {
                    agent: session.agent.clone(),
                    session: session.name.clone(),
                })
            }
        }
    }

    fn tree_index(&self, target: &TreeRowId) -> Option<usize> {
        (0..self.rows.len()).find(|index| self.tree_id_at(*index).as_ref() == Some(target))
    }

    pub(crate) fn select_index(&mut self, index: usize) {
        if let Some(target) = self.tree_id_at(index) {
            self.selection = Some(target);
        }
    }

    pub(crate) fn triage_counts(&self) -> TriageCounts {
        let mut counts = TriageCounts {
            provisioning: self
                .agents
                .iter()
                .filter(|agent| agent_state(agent).label == "Provisioning")
                .count(),
            ..TriageCounts::default()
        };
        for session in &self.sessions {
            let count = match session.status.state {
                State::WaitingForInput => &mut counts.needs_you,
                State::Working => &mut counts.working,
                State::Starting => &mut counts.starting,
                State::Idle => &mut counts.idle,
                State::Failed => &mut counts.failed,
                State::Archiving | State::Archived => &mut counts.archived,
            };
            *count += 1;
        }
        counts
    }

    pub(crate) const fn idle(&self) -> bool {
        self.modal.is_none() && self.detail.is_none()
    }

    pub(crate) fn on_key(&mut self, key: KeyEvent) -> Action {
        if self.modal.is_some() {
            return self.modal_key(key);
        }
        if self.detail.is_some() {
            self.detail_key(key);
            return Action::None;
        }
        if self.error.is_some() {
            return self.error_key(key);
        }
        match self.view {
            View::Forwards => self.forwards_key(key),
            View::Volumes => self.volumes_key(key),
            View::Tree => self.main_key(key),
        }
    }

    /// The error screen renders over the tree or forwards view until dismissed.
    fn error_key(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => self.error = None,
            KeyCode::Char('q') => return self.quit(),
            _ => {}
        }
        Action::None
    }

    /// Quits, asking first while forwards would close with the TUI.
    fn quit(&mut self) -> Action {
        if self.forwards.is_empty() {
            return Action::Quit;
        }
        self.modal = Some(Modal::ConfirmQuit);
        Action::None
    }

    pub(crate) fn on_mouse(&mut self, action: MouseAction) -> Action {
        match action {
            MouseAction::Key(code, modifiers) => self.on_key(KeyEvent::new(code, modifiers)),
            MouseAction::Select(target) => {
                self.select_row(&target);
                Action::None
            }
            MouseAction::Primary(target) => {
                if !self.select_row(&target) {
                    return Action::None;
                }
                let code = match target {
                    RowTarget::Tree(_) => KeyCode::Enter,
                    RowTarget::Forward(_) => KeyCode::Char('e'),
                    RowTarget::Volume(_) => return Action::None,
                };
                self.on_key(KeyEvent::new(code, KeyModifiers::NONE))
            }
            MouseAction::FoldTree(agent) => {
                if !self.select_row(&RowTarget::Tree(TreeRowId::Agent(agent))) {
                    return Action::None;
                }
                self.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            }
            MouseAction::MoveTree(delta) => {
                self.move_selection_clamped(delta);
                Action::None
            }
            MouseAction::MoveVolume(delta) => {
                if !self.volumes.is_empty() {
                    self.volume_selected = offset_clamped(self.volume_selected, self.volumes.len() - 1, delta);
                }
                Action::None
            }
            MouseAction::MoveForward(delta) => {
                self.move_forward_selection_clamped(delta);
                Action::None
            }
            MouseAction::ScrollDetail(delta) => {
                let Some(detail) = self.detail.as_mut() else {
                    return Action::None;
                };
                detail.scroll_by(delta);
                Action::None
            }
            MouseAction::FocusSessionField(field) => {
                if let Some(Modal::NewSession(form)) = &mut self.modal {
                    form.field = field;
                }
                Action::None
            }
            MouseAction::SelectHarness(index) => {
                if let Some(Modal::NewSession(form)) = &mut self.modal
                    && index < form.harnesses.len()
                {
                    form.harness = index;
                }
                Action::None
            }
            MouseAction::FocusCreateField(field) => {
                if let Some(Modal::CreateAgent(form)) = &mut self.modal {
                    form.field = field;
                    form.error = None;
                }
                Action::None
            }
            MouseAction::SelectCreate { field, delta } => {
                if let Some(Modal::CreateAgent(form)) = &mut self.modal {
                    form.field = field;
                    form.select(delta);
                }
                Action::None
            }
            MouseAction::SelectVolumeManifest(delta) => {
                if let Some(Modal::ApplyVolume(form)) = &mut self.modal {
                    form.select(delta);
                }
                Action::None
            }
            MouseAction::FocusForwardField(field) => {
                if let Some(Modal::PortForward(form)) = &mut self.modal {
                    form.field = field;
                }
                Action::None
            }
            MouseAction::ChooseOpen(index) => {
                let Some(Modal::Open(menu)) = self.modal.take() else {
                    return Action::None;
                };
                let chosen = menu
                    .items
                    .get(index)
                    .filter(|item| item.unavailable.is_none())
                    .map(|item| item.entry);
                if let Some(entry) = chosen {
                    return self.choose(menu.agent, entry);
                }
                self.modal = Some(Modal::Open(menu));
                Action::None
            }
        }
    }

    /// Selects the targeted row; `false` when it no longer exists.
    fn select_row(&mut self, target: &RowTarget) -> bool {
        match target {
            RowTarget::Tree(target) => {
                if self.tree_index(target).is_none() {
                    return false;
                }
                self.selection = Some(target.clone());
            }
            RowTarget::Forward(id) => {
                let Some(index) = self.forwards.iter().position(|entry| entry.id == *id) else {
                    return false;
                };
                self.forward_selected = index;
            }
            RowTarget::Volume(name) => {
                let Some(index) = self.volumes.iter().position(|volume| volume.metadata.name == *name) else {
                    return false;
                };
                self.volume_selected = index;
            }
        }
        true
    }

    fn main_key(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.rebuild();
            }
            KeyCode::Esc | KeyCode::Char('q') => return self.quit(),
            KeyCode::Char('/') => self.modal = Some(Modal::Filter),
            KeyCode::Char('?') => self.modal = Some(Modal::Help),
            KeyCode::Tab => self.select_next_needing_input(),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Char('z') => self.toggle_all(),
            KeyCode::Char('A') => {
                self.show_archived = !self.show_archived;
                // Showing or hiding archived sessions answers a notice about
                // archiving, "A to show" included; any other is short-lived.
                self.notice = None;
                self.rebuild();
            }
            KeyCode::Char('F') => self.view = View::Forwards,
            KeyCode::Char('V') => self.view = View::Volumes,
            KeyCode::Char('c') => return Action::OpenCreate,
            KeyCode::Char('X') => {
                let agents: Vec<String> = self
                    .agents
                    .iter()
                    // One still stopping counts, so this can cut short a graceful stop.
                    .filter(|agent| {
                        agent.metadata.deletion_timestamp.is_none()
                            && !(agent.spec.is_stopped() && agent.status.is_stopped())
                    })
                    .map(|agent| agent.metadata.name.clone())
                    .collect();
                if agents.is_empty() {
                    self.notice = Some(("no agent is running".to_owned(), Instant::now()));
                } else {
                    self.modal = Some(Modal::ConfirmStopAll { agents });
                }
            }
            _ => {
                return match self.selected_row() {
                    Some(Row::Agent(group)) => self.agent_key(key, group),
                    Some(Row::Session { group, position }) => self.session_key(key, group, position),
                    None => Action::None,
                };
            }
        }
        Action::None
    }

    fn forwards_key(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 'F') => self.view = View::Tree,
            KeyCode::Char('?') => self.modal = Some(Modal::Help),
            KeyCode::Down | KeyCode::Char('j') => self.move_forward_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_forward_selection(-1),
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(entry) = self.forwards.get(self.forward_selected) {
                    return Action::DeleteForward { id: entry.id };
                }
            }
            KeyCode::Char('o') => {
                if let Some(entry) = self.forwards.get(self.forward_selected) {
                    return Action::OpenUrl(entry.url());
                }
            }
            KeyCode::Char('e') => {
                if let Some(entry) = self.forwards.get(self.forward_selected) {
                    let (address, local) = entry
                        .local
                        .rsplit_once(':')
                        .map_or((String::new(), String::new()), |(address, local)| {
                            (address.to_owned(), local.to_owned())
                        });
                    self.modal = Some(Modal::PortForward(ForwardForm {
                        agent: entry.agent.clone(),
                        address,
                        local,
                        guest: entry.guest_port.to_string(),
                        field: ForwardField::LocalPort,
                        error: None,
                        replace: Some(entry.id),
                    }));
                }
            }
            _ => {}
        }
        Action::None
    }

    fn volumes_key(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 'V') => self.view = View::Tree,
            KeyCode::Char('?') => self.modal = Some(Modal::Help),
            KeyCode::Down | KeyCode::Char('j') if !self.volumes.is_empty() => {
                self.volume_selected = wrapped_index(self.volume_selected, self.volumes.len(), 1);
            }
            KeyCode::Up | KeyCode::Char('k') if !self.volumes.is_empty() => {
                self.volume_selected = wrapped_index(self.volume_selected, self.volumes.len(), -1);
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(volume) = self.volumes.get(self.volume_selected) {
                    self.modal = Some(Modal::ConfirmDeleteVolume {
                        volume: volume.metadata.name.clone(),
                        agents: volume.status.agents().into_iter().map(str::to_owned).collect(),
                    });
                }
            }
            KeyCode::Char('c') => return Action::OpenApplyVolume,
            KeyCode::Char('a') => {
                if let Some(volume) = self.volumes.get(self.volume_selected) {
                    let name = &volume.metadata.name;
                    match volume.status.manifest_path() {
                        Some(manifest) => {
                            // The volume may have been applied under another name than its manifest's.
                            return Action::ApplyVolume {
                                manifest: manifest.to_path_buf(),
                                name: Some(name.clone()),
                                allow_exposed_files: BTreeSet::new(),
                                form: None,
                            };
                        }
                        None => {
                            self.error = Some(format!(
                                "volume/{name} was applied without its manifest's path; apply it with agentctl apply -f"
                            ));
                        }
                    }
                }
            }
            KeyCode::Char('s') | KeyCode::Enter => {
                if let Some(volume) = self.volumes.get(self.volume_selected) {
                    self.detail = Some(Detail::text(
                        format!("volume/{}", volume.metadata.name),
                        format::describe_volume_lines(volume),
                    ));
                }
            }
            _ => {}
        }
        Action::None
    }

    /// Opens the apply volume form for finished discovery, unless the volumes view was left meanwhile.
    /// `unlisted` says why the manifests could not be listed, which the form shows as its error.
    pub(crate) fn volume_manifests_discovered(&mut self, candidates: Vec<ManifestCandidate>, unlisted: Option<String>) {
        if std::mem::take(&mut self.discovering_volumes) && self.idle() && self.view == View::Volumes {
            let mut form = VolumeForm::new(candidates, &self.volumes);
            form.error = unlisted;
            self.modal = Some(Modal::ApplyVolume(form));
        }
    }

    /// Shows a volume this TUI just applied, ahead of the watch reply that will report it, selects
    /// it and says whether applying took a new copy.
    pub(crate) fn volume_applied(&mut self, volume: agent::volumes::Volume, now: Instant) {
        let name = volume.metadata.name.clone();
        let previous = self
            .volumes
            .iter()
            .find(|known| known.metadata.name == name)
            .and_then(|known| known.status.latest())
            .map(|revision| revision.number);
        let notice = match (volume.status.copying(), volume.status.latest()) {
            (Some(copy), _) => format!("volume/{name} is copying revision {}", copy.number),
            (None, Some(revision)) if previous == Some(revision.number) => {
                format!("volume/{name} is unchanged since revision {}", revision.number)
            }
            _ => format!("volume/{name} applied"),
        };
        let mut volumes = std::mem::take(&mut self.volumes);
        volumes.retain(|known| known.metadata.name != name);
        volumes.push(volume);
        volumes.sort_by(|left, right| left.metadata.name.cmp(&right.metadata.name));
        self.volume_selected = volumes
            .iter()
            .position(|known| known.metadata.name == name)
            .unwrap_or_default();
        self.volumes = volumes;
        self.notice = Some((notice, now));
    }

    /// Replaces the volumes, keeping the selected one by its name.
    pub(crate) fn set_volumes(&mut self, volumes: Vec<agent::volumes::Volume>) {
        let selected = self
            .volumes
            .get(self.volume_selected)
            .map(|volume| volume.metadata.name.clone());
        self.volumes = volumes;
        self.volume_selected = selected
            .and_then(|name| self.volumes.iter().position(|volume| volume.metadata.name == name))
            .unwrap_or_else(|| self.volume_selected.min(self.volumes.len().saturating_sub(1)));
    }

    fn agent_key(&mut self, key: KeyEvent, group: usize) -> Action {
        let Some(agent) = self.group_agent(group) else {
            return Action::None;
        };
        let name = agent.metadata.name.clone();
        // Nothing runs in a stopped agent until it is started.
        if agent.spec.is_stopped() && matches!(key.code, KeyCode::Char('n' | 'o' | 'e' | 'f')) {
            return Action::None;
        }
        match key.code {
            KeyCode::Enter | KeyCode::Char(' ') => self.toggle_fold(&name),
            KeyCode::Right => {
                if self.collapsed.remove(&name) {
                    self.rebuild();
                }
            }
            KeyCode::Left => {
                if self.collapsed.insert(name) {
                    self.rebuild();
                }
            }
            KeyCode::Char('p') => self.detail = Some(Detail::provisioning(name)),
            KeyCode::Char('s') => {
                self.detail = Some(Detail::text(
                    format!("agent/{name}"),
                    format::describe_agent_lines(agent),
                ));
            }
            KeyCode::Char('y') => self.detail = Some(Detail::text(format!("agent/{name} yaml"), yaml_lines(agent))),
            KeyCode::Char('d') => {
                let sessions = self.groups.get(group).map_or(0, |group| group.sessions.len());
                self.modal = Some(Modal::ConfirmDelete { agent: name, sessions });
            }
            // Starting before the stop is recorded would cancel it, so wait for it.
            KeyCode::Char('x') if stop_pending(agent) => {}
            KeyCode::Char('x') if agent.spec.is_stopped() => {
                return Action::SetRunState {
                    agent: name,
                    state: RunState::Running,
                };
            }
            KeyCode::Char('x') => self.modal = Some(Modal::ConfirmStop { agent: name }),
            // A stopped agent is started with x; a stopping one would have its stop undone.
            KeyCode::Char('r') if !agent.spec.is_stopped() => self.modal = Some(Modal::ConfirmRestart { agent: name }),
            KeyCode::Char('n') => self.open_new_session(group),
            KeyCode::Char('o') => self.open_menu(&name),
            KeyCode::Char('e') => return Action::Exec { agent: name },
            KeyCode::Char('f') => {
                self.modal = Some(Modal::PortForward(ForwardForm {
                    agent: name,
                    address: "127.0.0.1".into(),
                    local: String::new(),
                    guest: String::new(),
                    field: ForwardField::GuestPort,
                    error: None,
                    replace: None,
                }));
            }
            _ => {}
        }
        Action::None
    }

    fn session_key(&mut self, key: KeyEvent, group: usize, position: usize) -> Action {
        let Some(session) = self.group_session(group, position) else {
            return Action::None;
        };
        // An archived session cannot be attached or prompted until it is unarchived.
        if session.is_archived() && matches!(key.code, KeyCode::Enter | KeyCode::Char('p')) {
            return Action::None;
        }
        // Nothing runs in a stopped agent until it is started.
        if self.group_agent(group).is_some_and(|agent| agent.spec.is_stopped())
            && matches!(key.code, KeyCode::Enter | KeyCode::Char('p' | 'n' | 'o'))
        {
            return Action::None;
        }
        match key.code {
            KeyCode::Enter => {
                return Action::Attach {
                    agent: session.agent.clone(),
                    session: session.name.clone(),
                };
            }
            KeyCode::Left => {
                let agent = session.agent.clone();
                self.collapsed.insert(agent.clone());
                self.selection = Some(TreeRowId::Agent(agent));
                self.rebuild();
            }
            KeyCode::Char('s') => self.detail = Some(session_detail(session)),
            KeyCode::Char('y') => {
                self.detail = Some(Detail::text(
                    format!("session/{}/{} yaml", session.agent, session.name.as_str()),
                    yaml_lines(session),
                ));
            }
            KeyCode::Char('a') => {
                return Action::SetArchived {
                    agent: session.agent.clone(),
                    session: session.name.clone(),
                    archived: !session.is_archived(),
                };
            }
            KeyCode::Char('d') => {
                self.modal = Some(Modal::ConfirmDeleteSession {
                    agent: session.agent.clone(),
                    session: session.name.clone(),
                });
            }
            KeyCode::Char('n') => self.open_new_session(group),
            KeyCode::Char('o') => {
                let agent = session.agent.clone();
                self.open_menu(&agent);
            }
            KeyCode::Char('p') => {
                self.modal = Some(Modal::Prompt(PromptForm {
                    agent: session.agent.clone(),
                    session: session.name.clone(),
                    input: String::new(),
                    error: None,
                }));
            }
            _ => {}
        }
        Action::None
    }

    fn detail_key(&mut self, key: KeyEvent) {
        let Some(detail) = self.detail.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.detail = None,
            KeyCode::Down | KeyCode::Char('j') => detail.scroll_by(1),
            KeyCode::Up | KeyCode::Char('k') => detail.scroll_by(-1),
            KeyCode::PageDown => detail.scroll_by(10),
            KeyCode::PageUp => detail.scroll_by(-10),
            _ => {}
        }
    }

    /// Answers a confirmation: `y` takes `yes`, `esc`, `n` and `q` decline, and any other key
    /// keeps `modal` open.
    fn confirm(&mut self, key: KeyEvent, modal: Modal) -> Action {
        match key.code {
            KeyCode::Char('y') => modal.confirmed(),
            KeyCode::Esc | KeyCode::Char('n' | 'q') => Action::None,
            _ => {
                self.modal = Some(modal);
                Action::None
            }
        }
    }

    fn modal_key(&mut self, key: KeyEvent) -> Action {
        match self.modal.take() {
            Some(Modal::Help) => {
                if !matches!(key.code, KeyCode::Esc | KeyCode::Char('q' | '?')) {
                    self.modal = Some(Modal::Help);
                }
                Action::None
            }
            Some(
                modal @ (Modal::ConfirmDelete { .. }
                | Modal::ConfirmStop { .. }
                | Modal::ConfirmRestart { .. }
                | Modal::ConfirmStopAll { .. }
                | Modal::ConfirmDeleteSession { .. }
                | Modal::ConfirmDeleteVolume { .. }
                | Modal::ConfirmExposedFiles { .. }
                | Modal::ConfirmQuit),
            ) => self.confirm(key, modal),
            Some(Modal::NewSession(mut form)) => {
                if let Some(action) = form.key(key, &self.sessions) {
                    return action;
                }
                self.modal = Some(Modal::NewSession(form));
                Action::None
            }
            Some(Modal::CreateAgent(mut form)) => {
                if let Some(action) = form.key(key, &self.agents) {
                    return action;
                }
                self.modal = Some(Modal::CreateAgent(form));
                Action::None
            }
            Some(Modal::ApplyVolume(mut form)) => {
                if let Some(action) = form.key(key) {
                    return action;
                }
                self.modal = Some(Modal::ApplyVolume(form));
                Action::None
            }
            Some(Modal::PortForward(mut form)) => {
                if let Some(action) = form.key(key) {
                    return action;
                }
                self.modal = Some(Modal::PortForward(form));
                Action::None
            }
            Some(Modal::Prompt(mut form)) => {
                if let Some(action) = form.key(key) {
                    return action;
                }
                self.modal = Some(Modal::Prompt(form));
                Action::None
            }
            Some(Modal::Open(menu)) => self.open_menu_key(menu, key),
            Some(Modal::ConfirmSshSetup { agent, include, then }) => {
                self.confirm_ssh_setup_key(agent, include, then, key)
            }
            Some(Modal::Filter) => {
                match key.code {
                    KeyCode::Enter => return Action::None,
                    KeyCode::Esc => {
                        self.filter.clear();
                        self.rebuild();
                        return Action::None;
                    }
                    KeyCode::Backspace => {
                        self.filter.pop();
                        self.rebuild();
                    }
                    KeyCode::Char(character)
                        if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() && !character.is_control() =>
                    {
                        self.filter.push(character);
                        self.rebuild();
                    }
                    _ => {}
                }
                self.modal = Some(Modal::Filter);
                Action::None
            }
            None => Action::None,
        }
    }

    /// Opens the create-agent modal for finished discovery, or queues the
    /// candidates while another view is open. `unlisted` says why the definitions could not be
    /// listed, which the form shows as its error.
    pub(crate) fn manifests_discovered(&mut self, candidates: Vec<ManifestCandidate>, unlisted: Option<String>) {
        if !std::mem::take(&mut self.discovering) {
            return;
        }
        if self.idle() {
            self.open_discovered(candidates, unlisted);
        } else {
            self.queued_candidates = Some((candidates, unlisted));
        }
    }

    /// Opens the create-agent modal for candidates queued behind another view once it closes.
    pub(crate) fn open_queued_create(&mut self) {
        if self.idle()
            && let Some((candidates, unlisted)) = self.queued_candidates.take()
        {
            self.open_discovered(candidates, unlisted);
        }
    }

    fn open_discovered(&mut self, candidates: Vec<ManifestCandidate>, unlisted: Option<String>) {
        self.open_create(candidates);
        if let Some(Modal::CreateAgent(form)) = &mut self.modal {
            form.error = unlisted;
        }
    }

    /// Opens the create-agent modal, preselecting the highlighted agent's manifest.
    pub(crate) fn open_create(&mut self, candidates: Vec<ManifestCandidate>) {
        let manifest = match self.selected_row() {
            Some(Row::Agent(group) | Row::Session { group, .. }) => self
                .group_agent(group)
                .and_then(|agent| agent.status.provenance.as_ref())
                .map(agent::Provenance::manifest_or_default),
            None => None,
        };
        self.modal = Some(Modal::CreateAgent(CreateForm::new(candidates, manifest.as_deref())));
    }

    /// Shows an agent this TUI just created, ahead of the watch reply that will
    /// report it, selects it and follows its provisioning.
    pub(crate) fn agent_applied(&mut self, agent: Agent) {
        let name = agent.metadata.name.clone();
        let mut agents = std::mem::take(&mut self.agents);
        agents.retain(|existing| existing.metadata.name != name);
        agents.push(agent);
        let sessions = std::mem::take(&mut self.sessions);
        self.apply_snapshot(agents, sessions);
        self.selection = Some(TreeRowId::Agent(name.clone()));
        self.detail = Some(Detail::provisioning(name));
    }

    /// The selected session whose turns need loading: newly selected, or with
    /// more turns than when they were last requested.
    /// The selected session whose turns the side panel needs loaded, if any.
    ///
    /// Turns are read from the session's sandbox, so they load only while the
    /// panel is shown, one load at a time: moving through sessions loads the one
    /// the selection rests on. They reload when the session finishes a turn.
    pub(crate) fn transcript_request(&mut self) -> Option<(String, SessionName)> {
        let Some(TreeRowId::Session { agent, session }) = self.selection.as_ref().filter(|_| self.side_panel) else {
            self.transcript = None;
            return None;
        };
        let turns = self
            .sessions
            .iter()
            .find(|candidate| candidate.agent == *agent && candidate.name == *session)
            .map_or(0, |session| session.status.reported.activity.turns);
        let stopped = self
            .agents
            .iter()
            .any(|candidate| candidate.metadata.name == *agent && candidate.spec.is_stopped());
        let transcript = match &mut self.transcript {
            Some(transcript) if transcript.agent == *agent && transcript.session == *session => transcript,
            _ => self.transcript.insert(Transcript {
                agent: agent.clone(),
                session: session.clone(),
                requested_at: None,
                turns: Vec::new(),
                loading: true,
                error: None,
                stopped,
            }),
        };
        transcript.stopped = stopped;
        if stopped || self.turns_loading.is_some() || transcript.requested_at == Some(turns) {
            return None;
        }
        transcript.requested_at = Some(turns);
        self.turns_loading = Some((agent.clone(), session.clone(), turns));
        Some((agent.clone(), session.clone()))
    }

    pub(crate) fn transcript_loaded(&mut self, agent: &str, session: &SessionName, turns: Result<Vec<Turn>, String>) {
        let requested_at = self.turns_loading.take().map(|(_, _, turns)| turns);
        let Some(transcript) = self
            .transcript
            .as_mut()
            .filter(|transcript| transcript.agent == agent && transcript.session == *session)
        else {
            return;
        };
        // The selection may have left the session and come back while it loaded.
        transcript.requested_at = requested_at;
        transcript.loading = false;
        match turns {
            Ok(turns) => {
                transcript.turns = turns;
                transcript.error = None;
            }
            Err(error) => transcript.error = Some(error),
        }
    }

    /// Reopens a prompt that could not be sent with its input and the reason,
    /// unless another form is open by now.
    pub(crate) fn prompt_failed(&mut self, mut form: PromptForm, error: String) {
        if self.modal.is_some() {
            self.error = Some(error);
        } else {
            form.error = Some(error);
            self.modal = Some(Modal::Prompt(form));
        }
    }

    /// Applies an archive or unarchive as the daemon recorded it, so the tree
    /// changes with the notice instead of on the next watch reply, which
    /// confirms it. The notice tells what happened, since an archived session
    /// leaves the tree while archived sessions are hidden. It is kept short to
    /// fit the header; the row reads Archiving while the harness still runs.
    pub(crate) fn archive_changed(&mut self, session: Session, now: Instant) {
        let name = session.name.as_str();
        let notice = match (session.is_archived(), self.show_archived) {
            (false, _) => format!("{name} unarchived"),
            (true, true) => format!("{name} archived"),
            (true, false) => format!("{name} archived · A to show"),
        };
        self.notice = Some((notice, now));
        if let Some(listed) = self
            .sessions
            .iter_mut()
            .find(|listed| listed.agent == session.agent && listed.name == session.name)
        {
            *listed = session;
            self.rebuild();
        }
    }

    pub(crate) fn expire_notice(&mut self, now: Instant) {
        if self
            .notice
            .as_ref()
            .is_some_and(|(_, shown)| now.saturating_duration_since(*shown) >= NOTICE_DURATION)
        {
            self.notice = None;
        }
    }

    /// The selected agent's status for the side panel: readiness, and the pass
    /// in progress or the one that failed with its last output.
    pub(crate) fn agent_panel_lines(&self, name: &str) -> Vec<String> {
        let Some(agent) = self.agents.iter().find(|agent| agent.metadata.name == name) else {
            return Vec::new();
        };
        let mut lines = format::readiness_lines(&agent.status);
        if let Some(usage) = agent.status.root_filesystem {
            lines.push(format!("Disk:       {}", format::root_filesystem_usage(usage)));
        }
        if let Some(provisioning) = &agent.status.progress {
            let progress = &provisioning.progress;
            lines.extend(format::provisioning_lines(
                progress,
                progress
                    .output()
                    .tail(AGENT_PANEL_OUTPUT_LINES)
                    .map(|line| line.text.as_str()),
            ));
        }
        let volumes = agent
            .spec
            .sandbox
            .mounts
            .iter()
            .filter_map(|mount| match mount {
                agent::MountSpec::Volume {
                    volume,
                    target,
                    read_only,
                    ..
                } => Some(self.volume_mount_lines(agent, volume, target, *read_only)),
                _ => None,
            })
            .collect::<Vec<_>>();
        if !volumes.is_empty() {
            lines.push(String::new());
            lines.push("Volumes · V manage".to_owned());
            lines.extend(volumes.into_iter().flatten());
        }
        lines.extend([String::new(), "Connect · o open…".to_owned()]);
        let desktop = self
            .forwards
            .iter()
            .find(|entry| entry.agent == name && entry.label().is_some() && !entry.finished)
            .map(ForwardEntry::url);
        lines.extend(super::open::connect_lines(
            agent,
            &self.environment,
            self.ssh_setup,
            desktop.as_deref(),
        ));
        lines
    }

    /// The volume an agent mounts at `target`, with the revision it uses once agentd has chosen it.
    fn volume_mount_lines(
        &self,
        agent: &Agent,
        volume: &str,
        target: &sandbox::SandboxPath,
        read_only: bool,
    ) -> [String; 2] {
        let mounted = agent.status.volumes.iter().find(|mounted| mounted.target == *target);
        let revision = match mounted.map(|mounted| mounted.revision) {
            Some(Some(revision)) if !read_only => format!("revision {revision}, writable"),
            Some(Some(revision)) => format!("revision {revision}"),
            Some(None) => "left out until the agent is recreated".to_owned(),
            None if self.volumes.iter().any(|candidate| candidate.metadata.name == volume) => {
                "no revision yet".to_owned()
            }
            None => "does not exist yet".to_owned(),
        };
        [format!("  {volume}, {revision}"), format!("    at {}", target.as_str())]
    }

    /// The agent whose provisioning the open detail follows.
    pub(crate) fn followed_agent(&self) -> Option<&str> {
        self.detail.as_ref()?.follows.as_deref()
    }

    /// Replaces the lines of the detail following `agent`'s provisioning.
    pub(crate) fn provisioning_followed(&mut self, agent: &str, lines: Vec<String>) {
        if let Some(detail) = self
            .detail
            .as_mut()
            .filter(|detail| detail.follows.as_deref() == Some(agent))
        {
            detail.scroll = detail.scroll.min(lines.len().saturating_sub(1));
            detail.lines = lines;
            // The next draw measures the new lines.
            detail.scroll_limit.set(None);
        }
    }

    /// Applies one key to the open menu: moving, choosing by row or by the item's own key.
    fn open_menu_key(&mut self, mut menu: OpenMenu, key: KeyEvent) -> Action {
        let chosen = match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Action::None,
            KeyCode::Enter => menu.chosen(),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                menu.move_selection(1);
                None
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                menu.move_selection(-1);
                None
            }
            KeyCode::Char(character) => menu.by_key(character),
            _ => None,
        };
        if let Some(entry) = chosen {
            return self.choose(menu.agent, entry);
        }
        self.modal = Some(Modal::Open(menu));
        Action::None
    }

    /// Applies one key to the SSH setup question; declining returns to the
    /// menu, and `o` opens what waits without the line.
    fn confirm_ssh_setup_key(
        &mut self,
        agent: String,
        include: agent::ssh::UserInclude,
        then: Option<OpenTarget>,
        key: KeyEvent,
    ) -> Action {
        match (key.code, then) {
            (KeyCode::Enter, then) => Action::SetUpSsh {
                include,
                then: then.map(|target| (agent, target)),
            },
            (KeyCode::Char('o'), Some(target)) => Action::Open { agent, target },
            (KeyCode::Esc | KeyCode::Char('n' | 'q'), _) => {
                self.open_menu(&agent);
                Action::None
            }
            _ => {
                self.modal = Some(Modal::ConfirmSshSetup { agent, include, then });
                Action::None
            }
        }
    }

    /// Opens the open menu for the named agent, and checks the SSH setup
    /// again, since the user may have changed their configuration since.
    fn open_menu(&mut self, agent: &str) {
        if let Some(agent) = self.agents.iter().find(|candidate| candidate.metadata.name == agent) {
            self.modal = Some(Modal::Open(OpenMenu::new(agent, &self.environment, self.ssh_setup)));
            self.ssh_check_due = true;
        }
    }

    /// The agent whose alias the SSH setup is to be checked with next, when a
    /// check is due and none is running: the open menu's agent, or else any
    /// agent with SSH access, since OpenSSH resolves only aliases it has.
    pub(crate) fn ssh_check_request(&mut self) -> Option<String> {
        if self.ssh_checking || !self.ssh_check_due {
            return None;
        }
        let menu = match &self.modal {
            Some(Modal::Open(menu)) => Some(menu.agent.as_str()),
            _ => None,
        };
        let agent = self
            .agents
            .iter()
            .filter(|agent| agent.spec.ssh_access())
            .min_by_key(|agent| Some(agent.metadata.name.as_str()) != menu)?
            .metadata
            .name
            .clone();
        self.ssh_check_due = false;
        self.ssh_checking = true;
        Some(agent)
    }

    /// Records how OpenSSH resolved `agent`'s alias, and updates the open
    /// menu, whose SSH setup row follows it.
    pub(crate) fn ssh_checked(&mut self, agent: &str, setup: SshSetup) {
        self.ssh_checking = false;
        self.ssh_setup = setup;
        let Some(Modal::Open(menu)) = &self.modal else {
            return;
        };
        if menu.agent != agent {
            return;
        }
        let chosen = menu.chosen();
        let Some(listed) = self.agents.iter().find(|candidate| candidate.metadata.name == agent) else {
            return;
        };
        let mut rebuilt = OpenMenu::new(listed, &self.environment, setup);
        if let Some(index) = rebuilt
            .items
            .iter()
            .position(|item| Some(item.entry) == chosen && item.unavailable.is_none())
        {
            rebuilt.selected = index;
        }
        self.modal = Some(Modal::Open(rebuilt));
    }

    /// Chooses `entry` for `agent`, asking first for the SSH setup the entry
    /// needs while it is missing. Setup is only ever missing once the
    /// include is known, so there is always a line to ask about.
    fn choose(&mut self, agent: String, entry: MenuEntry) -> Action {
        let (target, missing) = match entry {
            MenuEntry::SetUpSsh => (None, true),
            MenuEntry::Open(target) => (
                Some(target),
                target.needs_include() && self.ssh_setup == SshSetup::Missing,
            ),
        };
        match (target, self.ssh_include.clone().filter(|_| missing)) {
            (target, Some(include)) => {
                self.modal = Some(Modal::ConfirmSshSetup {
                    agent,
                    include,
                    then: target,
                });
                Action::None
            }
            (Some(target), None) => Action::Open { agent, target },
            (None, None) => Action::None,
        }
    }

    /// Records the SSH setup's outcome, the configuration it wrote or why it
    /// could not, and continues to what it was set up for.
    pub(crate) fn ssh_set_up(
        &mut self,
        result: Result<PathBuf, String>,
        then: Option<(String, OpenTarget)>,
        now: Instant,
    ) -> Option<Action> {
        match result {
            Ok(user_config) => {
                self.ssh_setup = SshSetup::Installed;
                // A check still running began before the line was added.
                self.ssh_check_due = true;
                self.notice = Some((format!("SSH set up in {}", user_config.display()), now));
                then.map(|(agent, target)| Action::Open { agent, target })
            }
            Err(error) => {
                self.error = Some(error);
                None
            }
        }
    }

    /// Starts waiting for `target` in `agent`, unless it already waits.
    pub(crate) fn start_opening(&mut self, agent: &str, target: OpenTarget, now: Instant) -> bool {
        if self
            .opening
            .iter()
            .any(|(listed, waiting)| listed == agent && *waiting == target)
        {
            self.notice = Some((format!("already opening {} on {agent}", target.name()), now));
            return false;
        }
        self.opening.push((agent.to_owned(), target));
        true
    }

    /// Shows how a background open ended, ending the wait for what it opened.
    pub(crate) fn opened(
        &mut self,
        waiting: Option<(String, OpenTarget)>,
        result: Result<String, String>,
        now: Instant,
    ) {
        if let Some(waiting) = waiting {
            self.opening.retain(|listed| *listed != waiting);
        }
        match result {
            Ok(notice) => self.notice = Some((notice, now)),
            Err(error) => self.error = Some(error),
        }
    }

    fn open_new_session(&mut self, group: usize) {
        let Some(agent) = self.group_agent(group) else {
            return;
        };
        if agent.spec.harnesses.is_empty() {
            self.error = Some(format!(
                "{} declares no harness, so it runs no sessions",
                agent.metadata.name
            ));
            return;
        }
        let harness = agent
            .spec
            .harnesses
            .iter()
            .position(|spec| spec.default)
            .unwrap_or_default();
        let generated = session_names::random(|name| {
            self.sessions
                .iter()
                .any(|session| session.agent == agent.metadata.name && session.name.as_str() == name)
        });
        self.modal = Some(Modal::NewSession(SessionForm {
            agent: agent.metadata.name.clone(),
            name: String::new(),
            generated,
            model: String::new(),
            effort: String::new(),
            field: SessionField::Name,
            harnesses: agent.spec.harnesses.clone(),
            harness,
            error: None,
        }));
    }

    fn toggle_fold(&mut self, name: &str) {
        if !self.collapsed.remove(name) {
            self.collapsed.insert(name.to_owned());
        }
        self.rebuild();
    }

    fn toggle_all(&mut self) {
        if self.collapsed.len() == self.agents.len() {
            self.collapsed.clear();
        } else {
            self.collapsed = self.agents.iter().map(|agent| agent.metadata.name.clone()).collect();
        }
        self.rebuild();
    }

    fn move_forward_selection(&mut self, delta: isize) {
        if self.forwards.is_empty() {
            return;
        }
        let length = isize::try_from(self.forwards.len()).unwrap_or(1);
        let current = isize::try_from(self.forward_selected).unwrap_or_default();
        self.forward_selected = usize::try_from((current + delta).rem_euclid(length)).unwrap_or_default();
    }

    fn move_forward_selection_clamped(&mut self, delta: isize) {
        if !self.forwards.is_empty() {
            self.forward_selected = offset_clamped(self.forward_selected, self.forwards.len() - 1, delta);
        }
    }

    /// Replaces the forward display list, keeping the selected forward by its ID.
    pub(crate) fn set_forwards(&mut self, forwards: Vec<ForwardEntry>) {
        let selected = self.forwards.get(self.forward_selected).map(|entry| entry.id);
        self.forwards = forwards;
        self.forward_selected = selected
            .and_then(|id| self.forwards.iter().position(|entry| entry.id == id))
            .unwrap_or(self.forward_selected)
            .min(self.forwards.len().saturating_sub(1));
    }

    fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let length = self.rows.len();
        let current = isize::try_from(self.selected_index().unwrap_or_default()).unwrap_or_default();
        let next = (current + delta).rem_euclid(isize::try_from(length).unwrap_or(1));
        self.select_index(usize::try_from(next).unwrap_or_default());
    }

    fn move_selection_clamped(&mut self, delta: isize) {
        if !self.rows.is_empty() {
            let current = self.selected_index().unwrap_or_default();
            self.select_index(offset_clamped(current, self.rows.len() - 1, delta));
        }
    }

    fn group_agent(&self, group: usize) -> Option<&Agent> {
        self.agents.get(self.groups.get(group)?.agent)
    }

    fn group_session(&self, group: usize, position: usize) -> Option<&Session> {
        self.sessions.get(*self.groups.get(group)?.sessions.get(position)?)
    }

    pub(crate) fn render_rows(&self) -> Vec<RowView> {
        self.rows
            .iter()
            .filter_map(|row| match *row {
                Row::Agent(group) => {
                    let agent = self.group_agent(group)?;
                    let attention = self
                        .groups
                        .get(group)?
                        .sessions
                        .iter()
                        .filter_map(|index| self.sessions.get(*index))
                        .any(needs_you);
                    let marker = if self.collapsed.contains(&agent.metadata.name) {
                        "▸"
                    } else {
                        "▾"
                    };
                    let AgentState {
                        tone,
                        label: state,
                        detail: status,
                        failure,
                        since,
                    } = agent_state(agent);
                    // The sessions listed under it, as unfolding would show them.
                    let listed = self.listed_positions(self.groups.get(group)?, self.agent_matches(agent));
                    let count = match listed.len() {
                        0 => String::new(),
                        1 => "1 session".to_owned(),
                        count => format!("{count} sessions"),
                    };
                    let forwards = self
                        .forwards
                        .iter()
                        .filter(|entry| entry.agent == agent.metadata.name)
                        .map(ForwardEntry::mapping)
                        .collect::<Vec<_>>();
                    let ports = if forwards.is_empty() {
                        String::new()
                    } else {
                        format!("ports: {}", forwards.join(" "))
                    };
                    let detail = [status, count, ports]
                        .into_iter()
                        .filter(|part| !part.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · ");
                    Some(RowView {
                        agent: true,
                        attention,
                        marker,
                        name: agent.metadata.name.clone(),
                        state,
                        tone,
                        since: since.map_or_else(String::new, format::format_age),
                        detail,
                        detail_keeps_end: failure,
                        age: String::new(),
                    })
                }
                Row::Session { group, position } => {
                    let session = self.group_session(group, position)?;
                    let (tone, marker, state) = session_state(session.status.state);
                    let harness = harness_label(session.harness);
                    let identity = session
                        .model_selection
                        .model_str()
                        .map_or_else(|| harness.to_owned(), |model| format!("{harness} · {model}"));
                    // A session held or failed says why, such as an agent whose guest stalled.
                    let detail = match (&session.status.state, &session.status.lifecycle.failure) {
                        (State::Starting | State::Failed, Some(reason)) => format!("{identity} · {reason}"),
                        _ => identity,
                    };
                    Some(RowView {
                        agent: false,
                        attention: needs_you(session),
                        marker,
                        name: session.name.as_str().to_owned(),
                        state,
                        tone,
                        since: session.status.state_since.map_or_else(String::new, format::format_age),
                        detail,
                        detail_keeps_end: false,
                        age: format::format_age(session.created_at),
                    })
                }
            })
            .collect()
    }

    pub(crate) fn hints(&self) -> &'static [Hint] {
        if let Some(modal) = &self.modal {
            return match modal {
                Modal::ConfirmDelete { .. }
                | Modal::ConfirmStop { .. }
                | Modal::ConfirmRestart { .. }
                | Modal::ConfirmStopAll { .. }
                | Modal::ConfirmDeleteSession { .. }
                | Modal::ConfirmDeleteVolume { .. }
                | Modal::ConfirmExposedFiles { .. }
                | Modal::ConfirmQuit => &CONFIRM_HINTS,
                Modal::NewSession(_) => &NEW_SESSION_HINTS,
                Modal::CreateAgent { .. } => &CREATE_AGENT_HINTS,
                Modal::ApplyVolume(_) => &APPLY_VOLUME_HINTS,
                Modal::PortForward { .. } => &PORT_FORWARD_HINTS,
                Modal::Filter => &FILTER_HINTS,
                Modal::Prompt(_) => &PROMPT_HINTS,
                Modal::Help => &HELP_HINTS,
                Modal::Open(_) => &OPEN_HINTS,
                Modal::ConfirmSshSetup { then: Some(_), .. } => &CONFIRM_SSH_SETUP_THEN_HINTS,
                Modal::ConfirmSshSetup { then: None, .. } => &CONFIRM_SSH_SETUP_HINTS,
            };
        }
        if self.detail.is_some() {
            return &DETAIL_HINTS;
        }
        match self.view {
            View::Forwards => return &FORWARD_VIEW_HINTS,
            View::Volumes => return &VOLUME_VIEW_HINTS,
            View::Tree => {}
        }
        match self.selected_row() {
            Some(Row::Agent(group)) => match self.group_agent(group) {
                Some(agent) if stop_pending(agent) => &STOPPING_AGENT_HINTS,
                Some(agent) if agent.spec.is_stopped() => &STOPPED_AGENT_HINTS,
                _ => &AGENT_HINTS,
            },
            Some(Row::Session { group, position }) => {
                let archived = self.group_session(group, position).is_some_and(Session::is_archived);
                let stopped = self.group_agent(group).is_some_and(|agent| agent.spec.is_stopped());
                match (stopped, archived) {
                    (false, false) => &SESSION_HINTS,
                    (false, true) => &ARCHIVED_SESSION_HINTS,
                    (true, false) => &STOPPED_SESSION_HINTS,
                    (true, true) => &STOPPED_ARCHIVED_SESSION_HINTS,
                }
            }
            None => &EMPTY_HINTS,
        }
    }
}

fn offset_clamped(current: usize, limit: usize, delta: isize) -> usize {
    if delta.is_negative() {
        current.saturating_sub(delta.unsigned_abs())
    } else {
        current.saturating_add(delta.unsigned_abs()).min(limit)
    }
}

/// An agent row's state, the detail beside it and when it entered the state.
struct AgentState {
    tone: Tone,
    label: &'static str,
    detail: String,
    /// The detail is a failure, whose cause is at its end.
    failure: bool,
    since: Option<OffsetDateTime>,
}

/// Reads an agent's state from its typed status: deletion first, then the
/// class of the last failure, the pass in progress and readiness.
///
/// A failure holds while its generation is current, so an agent that is
/// retrying stays Retrying through each retry, and time in state is how long
/// `Ready` has been in its current state. A pass for a newer generation is
/// provisioning the change, and its time in state is the pass's own.
fn agent_state(agent: &Agent) -> AgentState {
    let state = |tone, label, detail, since| AgentState {
        tone,
        label,
        detail,
        failure: false,
        since,
    };
    let failed = |tone, label, detail, since| AgentState {
        failure: true,
        ..state(tone, label, detail, since)
    };
    if let Some(deleted) = agent.metadata.deletion_timestamp {
        return state(Tone::Red, "Terminating", String::new(), Some(deleted));
    }
    let ready = agent.status.ready_condition();
    let entered = ready.and_then(|ready| ready.last_transition_time);
    let message = || ready.map_or_else(String::new, |ready| ready.detail().trim_end().to_owned());
    let failure = agent
        .status
        .failure
        .filter(|_| agent.status.observed_generation == agent.metadata.generation);
    let changing = if agent.spec.is_stopped() {
        if !stop_pending(agent) {
            return state(Tone::Gray, "Stopped", String::new(), entered);
        }
        // A failed stop reads as Retrying below, like any other failed pass.
        failure.is_none().then_some("Stopping")
    } else if agent.restart_pending() {
        // Until its sandbox has stopped; a failed stop reads as Retrying below.
        failure.is_none().then_some("Restarting")
    } else {
        // A running agent recorded stopped, as a start or a restart leaves it, starts next.
        ready
            .is_some_and(|ready| {
                [Condition::REASON_STARTING, Condition::REASON_STOPPED].contains(&ready.reason.as_str())
            })
            .then_some("Starting")
    };
    if let Some(label) = changing {
        let detail = provisioning(agent).map_or_else(String::new, progress_summary);
        return state(Tone::Cyan, label, detail, entered);
    }
    // Retried like any transient failure, but nothing reaches the guest until it responds again.
    if agent.status.unresponsive().is_some() {
        return failed(Tone::Red, "Unresponsive", message(), entered);
    }
    // Nothing is provisioned until the volumes it mounts have a copy, so it says which and why.
    if failure.is_none() && ready.is_some_and(|ready| ready.reason == Condition::REASON_WAITING_FOR_VOLUMES) {
        return state(Tone::Yellow, "Waiting", message(), entered);
    }
    match (failure, provisioning(agent)) {
        (Some(FailureKind::Invalid), _) => failed(Tone::Red, "Failed", message(), entered),
        (Some(FailureKind::Transient), Some(progress)) => {
            state(Tone::Yellow, "Retrying", progress_summary(progress), entered)
        }
        (Some(FailureKind::Transient), None) => failed(Tone::Yellow, "Retrying", message(), entered),
        (None, Some(progress)) => state(
            Tone::Cyan,
            "Provisioning",
            progress_summary(progress),
            Some(pass_started(progress)),
        ),
        (None, None) => match ready.map(|ready| ready.status) {
            None => state(Tone::Gray, "Pending", String::new(), None),
            Some(ConditionStatus::True) => {
                let shortfalls = Condition::shortfalls(&agent.status.conditions)
                    .map(|condition| condition.message.as_str())
                    .collect::<Vec<_>>();
                if shortfalls.is_empty() {
                    state(Tone::Green, "Ready", String::new(), entered)
                } else {
                    state(Tone::Yellow, "Ready", shortfalls.join(" · "), entered)
                }
            }
            Some(_) => failed(Tone::Cyan, "Starting", message(), entered),
        },
    }
}

/// Whether the agent was asked to stop and no pass for that generation has
/// recorded it stopped yet.
fn stop_pending(agent: &Agent) -> bool {
    agent.spec.is_stopped()
        && !(agent.status.observed_generation == agent.metadata.generation && agent.status.is_stopped())
}

/// When a pass started: before the phase in progress by the time its
/// finished phases took.
fn pass_started(progress: &Progress) -> OffsetDateTime {
    let finished = progress.finished().iter().map(|phase| phase.elapsed_ms).sum::<u64>();
    let end = progress
        .current()
        .map_or_else(OffsetDateTime::now_utc, |phase| phase.started_at);
    end - time::Duration::milliseconds(i64::try_from(finished).unwrap_or(i64::MAX))
}

/// The agent's pass while it is running.
fn provisioning(agent: &Agent) -> Option<&Progress> {
    let progress = &agent.status.progress.as_ref()?.progress;
    (*progress.status() == OperationStatus::Running).then_some(progress)
}

/// The phase in progress and its current step, with the step's measurement.
fn progress_summary(progress: &Progress) -> String {
    let Some(phase) = progress.current() else {
        return String::new();
    };
    let mut summary = phase.phase.label.to_string();
    if let Some(step) = progress.current_step() {
        summary.push_str(" · ");
        summary.push_str(&step.name);
        if let Some(measurement) = step.measurement {
            summary.push_str(": ");
            summary.push_str(&crate::progress::format_measurement(measurement));
        }
    }
    summary
}

/// Whether a session waits for its user. An archived one never does: it reads
/// Archiving until its harness stops, as nobody answers it.
const fn needs_you(session: &Session) -> bool {
    matches!(session.status.state, State::WaitingForInput)
}

/// A session state's tone, glyph and label.
const fn session_state(state: State) -> (Tone, &'static str, &'static str) {
    match state {
        State::WaitingForInput => (Tone::Yellow, "!", "Needs you"),
        State::Working => (Tone::Green, "*", "Working"),
        State::Starting => (Tone::Cyan, "~", "Starting"),
        State::Idle => (Tone::Gray, "-", "Idle"),
        State::Archiving => (Tone::Gray, "_", "Archiving"),
        State::Archived => (Tone::Gray, "_", "Archived"),
        State::Failed => (Tone::Red, "x", "Failed"),
    }
}

pub(crate) const fn harness_label(harness: Harness) -> &'static str {
    match harness {
        Harness::ClaudeCode => "Claude Code",
        Harness::Codex => "Codex",
        Harness::Pi => "Pi",
    }
}

fn bind_hint(spec: &ForwardSpec, error: String) -> String {
    let low_port_on_specific_address = spec.local_port != 0 && spec.local_port < 1024 && !spec.address.is_unspecified();
    if cfg!(target_os = "macos") && low_port_on_specific_address && error.contains("Permission denied") {
        format!("{error} — macOS allows ports below 1024 only on 0.0.0.0")
    } else {
        error
    }
}

const fn forward_field_accepts(field: ForwardField, character: char) -> bool {
    match field {
        ForwardField::Address => character.is_ascii_digit() || character == '.',
        ForwardField::LocalPort | ForwardField::GuestPort => character.is_ascii_digit(),
    }
}

fn yaml_lines<T: serde::Serialize>(value: &T) -> Vec<String> {
    serde_yaml_ng::to_string(value).map_or_else(
        |error| vec![format!("failed to render YAML: {error}")],
        |yaml| yaml.lines().map(str::to_owned).collect(),
    )
}

fn session_detail(session: &Session) -> Detail {
    let lines = vec![
        format!("Name:       {}", session.name.as_str()),
        format!("Agent:      {}", session.agent),
        format!("Harness:    {}", session.harness.as_str()),
        format!("Model:      {}", session.model_selection.model_str().unwrap_or("-")),
        format!("Effort:     {}", session.model_selection.effort_str().unwrap_or("-")),
        format!("State:      {}", format::session_state(session.status.state)),
        format!("Turns:      {}", session.status.reported.activity.turns),
        format!("Age:        {}", format::format_age(session.created_at)),
        format!(
            "Failure:    {}",
            session.status.lifecycle.failure.as_deref().unwrap_or("-")
        ),
        format!(
            "Harness ID: {}",
            session.status.reported.harness_session_id.as_deref().unwrap_or("-")
        ),
        format!("ID:         {}", session.id),
    ];
    Detail::text(format!("session/{}/{}", session.agent, session.name.as_str()), lines)
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    pub(crate) fn volume(name: &str, agents: &[&str]) -> agent::volumes::Volume {
        agent::volumes::Volume {
            api_version: agent::API_VERSION.into(),
            kind: agent::volumes::KIND.into(),
            metadata: agent::Metadata {
                name: name.into(),
                agent_id: None,
                generation: 1,
                deletion_timestamp: None,
                restart_timestamp: None,
            },
            spec: agent::volumes::VolumeSpec::Copy {
                source: PathBuf::from("/data/apps"),
            },
            status: agent::volumes::VolumeStatus {
                provenance: None,
                revisions: vec![agent::volumes::Revision {
                    number: 2,
                    created: OffsetDateTime::now_utc(),
                    fingerprint: "applied".into(),
                    source: PathBuf::from("/data/apps"),
                    files: 83_200,
                    bytes: 712_000_000,
                    storage: agent::volumes::RevisionStorage {
                        provider: agent::sandbox::ProviderId::new("memory").expect("Provider ID"),
                        volume: "1c9e3f6a-0b2d-4c8e-9a7f-5d4e3c2b1a00"
                            .parse()
                            .expect("Provider Volume ID"),
                    },
                    agents: agents.iter().map(|agent| (*agent).to_owned()).collect(),
                    progress: None,
                    exposed_files: std::collections::BTreeSet::new(),
                }],
                copy: None,
            },
        }
    }

    /// A copy of revision `number` being taken.
    pub(crate) fn copying(number: u64) -> agent::volumes::CopyStatus {
        agent::volumes::CopyStatus {
            number,
            created: OffsetDateTime::now_utc(),
            fingerprint: "changed".into(),
            files: 83_200,
            bytes: 712_000_000,
            failure: None,
            progress: None,
            exposed_files: std::collections::BTreeSet::new(),
        }
    }

    /// `volume` as last applied from `manifest`.
    pub(crate) fn applied_from(mut volume: agent::volumes::Volume, manifest: &Path) -> agent::volumes::Volume {
        volume.status.provenance = Some(agent::Provenance {
            source_directory: manifest.parent().expect("manifest directory").to_path_buf(),
            manifest_path: Some(manifest.to_path_buf()),
            env_file: None,
        });
        volume
    }

    #[test]
    fn the_volumes_view_lists_volumes_and_deletes_the_selected_one() {
        let mut app = App::new();
        app.apply_snapshot(vec![agent("worker")], Vec::new());
        app.set_volumes(vec![volume("apps", &["worker"]), volume("docs", &[])]);
        app.on_key(key(KeyCode::Char('V')));
        assert_eq!(app.view, View::Volumes);
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(
            app.on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Action::None,
            "deleting asks first"
        );
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Action::DeleteVolume { volume: "docs".into() }
        );
        app.set_volumes(vec![volume("docs", &[])]);
        assert_eq!(app.volume_selected, 0, "the selection follows the volume by name");
        app.on_key(key(KeyCode::Char('q')));
        assert_eq!(app.view, View::Tree);
    }

    /// An agent mounting the volume `apps`, with the revisions agentd chose for it.
    fn mounting(name: &str, read_only: bool, chosen: &[Option<u64>]) -> Agent {
        let mut agent = agent(name);
        let target = sandbox::SandboxPath::new("/workspace/apps");
        agent.spec.sandbox.mounts.push(agent::MountSpec::Volume {
            volume: "apps".into(),
            target: target.clone(),
            read_only,
            optional: true,
        });
        agent.status.volumes = chosen
            .iter()
            .map(|&revision| agent::MountedVolume {
                target: target.clone(),
                volume: "apps".into(),
                revision,
            })
            .collect();
        agent
    }

    #[test]
    fn the_agent_panel_names_the_revision_of_each_volume_it_mounts() {
        let mut app = App::new();
        app.apply_snapshot(vec![mounting("worker", true, &[])], Vec::new());
        let missing = app.agent_panel_lines("worker");
        assert!(
            missing.iter().any(|line| line == "  apps, does not exist yet"),
            "{missing:?}"
        );
        app.set_volumes(vec![volume("apps", &[])]);
        let waiting = app.agent_panel_lines("worker");
        assert!(
            waiting.iter().any(|line| line == "  apps, no revision yet"),
            "{waiting:?}"
        );
        app.apply_snapshot(vec![mounting("worker", true, &[Some(2)])], Vec::new());
        let lines = app.agent_panel_lines("worker");
        assert!(
            lines
                .windows(2)
                .any(|pair| pair == ["  apps, revision 2", "    at /workspace/apps"]),
            "{lines:?}"
        );
        app.apply_snapshot(vec![mounting("worker", false, &[Some(2)])], Vec::new());
        let lines = app.agent_panel_lines("worker");
        assert!(lines.contains(&"  apps, revision 2, writable".to_owned()), "{lines:?}");
    }

    #[test]
    fn the_agent_panel_shows_the_root_disk_use_once_measured() {
        const GIB: u64 = 1 << 30;
        let mut app = App::new();
        app.apply_snapshot(vec![agent("worker")], Vec::new());
        let lines = app.agent_panel_lines("worker");
        assert!(!lines.iter().any(|line| line.starts_with("Disk:")), "{lines:?}");

        let mut measured = agent("worker");
        measured.status.root_filesystem = Some(sandbox::RootFilesystemUsage::new(12 * GIB, 100 * GIB));
        app.apply_snapshot(vec![measured], Vec::new());
        let lines = app.agent_panel_lines("worker");
        assert!(lines.contains(&"Disk:       12Gi/100Gi".to_owned()), "{lines:?}");
    }

    #[test]
    fn the_agent_panel_says_an_optional_volume_was_left_out() {
        let mut app = App::new();
        app.apply_snapshot(vec![mounting("reader", true, &[None])], Vec::new());
        let lines = app.agent_panel_lines("reader");
        assert!(
            lines.contains(&"  apps, left out until the agent is recreated".to_owned()),
            "{lines:?}"
        );
    }

    fn volume_candidate(path: &str, name: &str) -> ManifestCandidate {
        ManifestCandidate::new(PathBuf::from(path), Ok(name.to_owned()))
    }

    #[test]
    fn the_volumes_view_applies_a_discovered_manifest_preselecting_a_new_volume() {
        let mut app = App::new();
        app.set_volumes(vec![volume("apps", &[])]);
        app.on_key(key(KeyCode::Char('V')));
        assert_eq!(app.on_key(key(KeyCode::Char('c'))), Action::OpenApplyVolume);
        app.discovering_volumes = true;
        app.volume_manifests_discovered(
            vec![
                volume_candidate("/work/agents/_volumes/apps.yaml", "apps"),
                volume_candidate("/work/agents/_volumes/docs/volume.yaml", "docs"),
            ],
            None,
        );
        assert_eq!(app.hints(), &APPLY_VOLUME_HINTS);
        let Some(Modal::ApplyVolume(form)) = &app.modal else {
            panic!("the apply volume form should open");
        };
        assert_eq!(
            form.candidate().map(|candidate| candidate.path.as_path()),
            Some(Path::new("/work/agents/_volumes/docs/volume.yaml")),
            "the form opens on the volume that does not exist yet"
        );
        let form = form.clone();
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Action::ApplyVolume {
                manifest: PathBuf::from("/work/agents/_volumes/docs/volume.yaml"),
                name: None,
                form: Some(form),
                allow_exposed_files: BTreeSet::new(),
            }
        );
    }

    #[test]
    fn discovery_finishing_after_the_volumes_view_was_left_opens_nothing() {
        let mut app = App::new();
        app.on_key(key(KeyCode::Char('V')));
        app.on_key(key(KeyCode::Char('c')));
        app.discovering_volumes = true;
        app.on_key(key(KeyCode::Char('q')));
        app.volume_manifests_discovered(vec![volume_candidate("/work/agents/_volumes/apps.yaml", "apps")], None);
        assert!(app.modal.is_none());
        assert!(!app.discovering_volumes);
    }

    #[test]
    fn the_apply_volume_form_without_manifests_says_where_to_write_one() {
        let mut app = App::new();
        app.view = View::Volumes;
        app.discovering_volumes = true;
        app.volume_manifests_discovered(Vec::new(), None);
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        let Some(Modal::ApplyVolume(form)) = &app.modal else {
            panic!("the form should stay open");
        };
        assert!(
            form.error
                .as_deref()
                .is_some_and(|error| error.contains("kind: Volume"))
        );
    }

    #[test]
    fn a_volume_is_applied_again_from_its_manifest_and_described() {
        let mut app = App::new();
        let apps = applied_from(volume("apps", &[]), Path::new("/work/agents/_volumes/apps.yaml"));
        app.set_volumes(vec![apps, volume("docs", &[])]);
        app.view = View::Volumes;
        assert_eq!(
            app.on_key(key(KeyCode::Char('a'))),
            Action::ApplyVolume {
                manifest: PathBuf::from("/work/agents/_volumes/apps.yaml"),
                name: Some("apps".to_owned()),
                form: None,
                allow_exposed_files: BTreeSet::new(),
            }
        );
        app.on_key(key(KeyCode::Char('s')));
        let detail = app.detail.take().expect("described");
        assert_eq!(detail.title, "volume/apps");
        assert!(
            detail
                .lines
                .iter()
                .any(|line| line == "Manifest:  /work/agents/_volumes/apps.yaml")
        );

        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.on_key(key(KeyCode::Char('a'))), Action::None);
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("agentctl apply -f")),
            "a volume applied without its manifest's path says how to apply it"
        );
    }

    #[test]
    fn applying_a_volume_says_whether_it_takes_a_new_copy() {
        let mut app = App::new();
        app.set_volumes(vec![volume("apps", &[]), volume("logs", &[])]);
        app.view = View::Volumes;
        let now = Instant::now();

        app.volume_applied(volume("apps", &[]), now);
        assert_eq!(
            app.notice.as_ref().map(|(notice, _)| notice.as_str()),
            Some("volume/apps is unchanged since revision 2")
        );

        let mut changed = volume("apps", &[]);
        changed.status.copy = Some(copying(3));
        app.volume_applied(changed, now);
        assert_eq!(
            app.notice.as_ref().map(|(notice, _)| notice.as_str()),
            Some("volume/apps is copying revision 3")
        );

        let mut created = volume("docs", &[]);
        created.status.revisions.clear();
        created.status.copy = Some(copying(1));
        app.volume_applied(created, now);
        assert_eq!(
            app.notice.as_ref().map(|(notice, _)| notice.as_str()),
            Some("volume/docs is copying revision 1")
        );
        let names: Vec<&str> = app.volumes.iter().map(|volume| volume.metadata.name.as_str()).collect();
        assert_eq!(names, ["apps", "docs", "logs"]);
        assert_eq!(app.volume_selected, 1, "the applied volume is selected");
    }

    fn agent_named(name: &str, harnesses: &str) -> Agent {
        let yaml = format!(
            "apiVersion: agents.platform/v1alpha1\n\
             kind: Agent\n\
             metadata:\n\
             \x20 name: {name}\n\
             spec:\n\
             \x20 sandbox:\n\
             \x20   image:\n\
             \x20     type: build\n\
             \x20     context: .\n\
             \x20     dockerfile: Dockerfile\n\
             \x20   platform:\n\
             \x20     os: linux\n\
             \x20   resources:\n\
             \x20     cpu: \"1\"\n\
             \x20     memory: \"1Gi\"\n\
             \x20     rootFilesystem:\n\
             \x20       capacity: \"8Gi\"\n\
             \x20       mode: layered\n\
             \x20 home:\n\
             \x20   source: home\n\
             \x20 harnesses:\n\
             {harnesses}\
             \x20 secrets: []\n\
             \x20 network:\n\
             \x20   mode: mediated\n\
             \x20   allow: all\n"
        );
        agent::manifest::decode(yaml.as_bytes()).expect("test manifest should decode")
    }

    fn agent(name: &str) -> Agent {
        agent_named(
            name,
            "\x20   - type: claudeCode\n\x20     version: \"1.0.0\"\n\x20     auth: mediated\n",
        )
    }

    fn ready_agent(name: &str) -> Agent {
        let mut agent = agent(name);
        agent.status.conditions.push(agent::Condition {
            kind: "Ready".into(),
            status: ConditionStatus::True,
            reason: "SandboxReady".into(),
            message: String::new(),
            last_transition_time: None,
        });
        agent
    }

    fn session(agent: &str, name: &str, state: &str) -> Session {
        let lifecycle = match state {
            "working" | "waitingForInput" => "running",
            other => other,
        };
        serde_json::from_value(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "agentId": "00000000-0000-0000-0000-000000000002",
            "agent": agent,
            "name": name,
            "harness": "claudeCode",
            "createdAt": "2026-08-25T00:00:00Z",
            "status": {"state": state, "lifecycle": {"state": lifecycle}}
        }))
        .expect("test session should deserialize")
    }

    fn populated() -> App {
        let mut app = App::new();
        app.apply_snapshot(
            vec![agent("worker"), agent("builder")],
            vec![
                session("worker", "s2", "working"),
                session("worker", "s1", "idle"),
                session("builder", "b1", "starting"),
            ],
        );
        app
    }

    #[test]
    fn snapshot_groups_sessions_under_sorted_agents() {
        let app = populated();
        assert_eq!(
            app.rows,
            vec![
                Row::Agent(0),
                Row::Session { group: 0, position: 0 },
                Row::Agent(1),
                Row::Session { group: 1, position: 0 },
                Row::Session { group: 1, position: 1 },
            ]
        );
        let views = app.render_rows();
        assert_eq!(views[0].name, "builder");
        assert_eq!(views[1].name, "b1");
        assert_eq!(views[2].name, "worker");
        assert_eq!(views[3].name, "s1");
        assert_eq!(views[4].name, "s2");
        assert_eq!(
            app.triage_counts(),
            TriageCounts {
                working: 1,
                starting: 1,
                idle: 1,
                ..TriageCounts::default()
            }
        );
    }

    fn type_text(app: &mut App, text: &str) {
        for character in text.chars() {
            app.on_key(key(KeyCode::Char(character)));
        }
    }

    #[test]
    fn the_filter_matches_an_agents_state() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![ready_agent("alive"), failed_agent("broken", FailureKind::Transient)],
            Vec::new(),
        );
        app.on_key(key(KeyCode::Char('/')));
        type_text(&mut app, "retry");
        assert_eq!(
            app.render_rows()
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            ["broken"]
        );
    }

    #[test]
    fn the_filter_matches_names_states_harnesses_and_models_and_shows_folded_matches() {
        let mut app = populated();
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.rows.len(), 4, "builder is folded");
        app.on_key(key(KeyCode::Char('/')));

        type_text(&mut app, "B1");
        assert_eq!(app.rows, [Row::Agent(0), Row::Session { group: 0, position: 0 }]);
        app.on_key(key(KeyCode::Backspace));
        app.on_key(key(KeyCode::Backspace));
        type_text(&mut app, "idle");
        assert_eq!(
            app.render_rows()
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            ["worker", "s1"]
        );
        app.filter.clear();
        type_text(&mut app, "work");
        assert_eq!(app.rows.len(), 3, "an agent that matches keeps all its sessions");

        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        assert!(app.modal.is_none());
        assert_eq!(app.filter, "work", "enter keeps the filter");
        assert_eq!(
            app.on_key(key(KeyCode::Esc)),
            Action::None,
            "esc clears the filter first"
        );
        assert_eq!(app.filter, "");
        assert_eq!(app.rows.len(), 4, "folding applies again");
        assert_eq!(app.on_key(key(KeyCode::Esc)), Action::Quit);
    }

    #[test]
    fn tab_selects_the_next_session_needing_input_and_wraps() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![agent("first"), agent("second")],
            vec![
                session("first", "a", "waitingForInput"),
                session("first", "b", "working"),
                session("second", "c", "waitingForInput"),
            ],
        );
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.selected_index(), Some(1));
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.selected_index(), Some(4));
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.selected_index(), Some(1), "the jump wraps around");
    }

    #[test]
    fn tab_unfolds_and_clears_the_filter_to_reach_every_session_the_header_counts() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![agent("first"), agent("second")],
            vec![
                session("first", "a", "working"),
                session("second", "c", "waitingForInput"),
            ],
        );
        app.on_key(key(KeyCode::Char('z')));
        assert_eq!(app.rows.len(), 2, "both agents are folded");
        app.on_key(key(KeyCode::Tab));
        assert_eq!(
            app.selection,
            Some(TreeRowId::Session {
                agent: "second".into(),
                session: SessionName::new("c").expect("name"),
            })
        );
        assert!(!app.collapsed.contains("second"), "the agent holding it unfolds");

        app.filter = "first".into();
        app.select_index(0);
        app.rebuild();
        app.on_key(key(KeyCode::Tab));
        assert!(app.filter.is_empty(), "a filter hiding it is cleared");
        assert_eq!(app.selected_row(), Some(Row::Session { group: 1, position: 0 }));
    }

    #[test]
    fn folding_hides_sessions_and_expand_all_restores_them() {
        let mut app = populated();
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        assert_eq!(app.rows.len(), 4);
        app.on_key(key(KeyCode::Char('z')));
        assert_eq!(app.rows.len(), 2);
        app.on_key(key(KeyCode::Char('z')));
        assert_eq!(app.rows.len(), 5);
    }

    #[test]
    fn folding_moves_the_selection_from_a_hidden_session_to_its_agent() {
        let mut app = populated();
        app.select_index(1);
        assert_eq!(
            app.selection,
            Some(TreeRowId::Session {
                agent: "builder".into(),
                session: SessionName::new("b1").expect("name"),
            })
        );
        app.on_key(key(KeyCode::Char('z')));
        assert_eq!(
            app.selection,
            Some(TreeRowId::Agent("builder".into())),
            "not worker, which folding moved to the session's former position"
        );
        app.on_key(key(KeyCode::Char('z')));
        assert_eq!(
            app.selection,
            Some(TreeRowId::Agent("builder".into())),
            "unfolding keeps it on the agent"
        );
    }

    #[test]
    fn question_mark_opens_help_over_the_tree_and_the_forwards() {
        let mut app = populated();
        app.on_key(key(KeyCode::Char('?')));
        assert!(matches!(app.modal, Some(Modal::Help)));
        assert_eq!(app.hints(), &HELP_HINTS);
        app.on_key(key(KeyCode::Char('j')));
        assert!(matches!(app.modal, Some(Modal::Help)), "other keys leave it open");
        assert_eq!(
            app.on_key(key(KeyCode::Char('q'))),
            Action::None,
            "q closes help instead of quitting"
        );
        assert!(app.modal.is_none());

        app.on_key(key(KeyCode::Char('F')));
        app.on_key(key(KeyCode::Char('?')));
        assert!(matches!(app.modal, Some(Modal::Help)));
        app.on_key(key(KeyCode::Esc));
        assert!(app.modal.is_none());
        assert_eq!(app.view, View::Forwards);
    }

    #[test]
    fn selection_wraps_at_the_ends() {
        let mut app = populated();
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.selected_index(), Some(4));
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.selected_index(), Some(0));
    }

    #[test]
    fn enter_on_a_session_attaches_to_it() {
        let mut app = populated();
        app.select_index(1);
        let action = app.on_key(key(KeyCode::Enter));
        assert_eq!(
            action,
            Action::Attach {
                agent: "builder".into(),
                session: SessionName::new("b1").expect("valid name"),
            }
        );
    }

    fn session_target(agent: &str, session: &str) -> RowTarget {
        RowTarget::Tree(TreeRowId::Session {
            agent: agent.into(),
            session: SessionName::new(session).expect("valid session name"),
        })
    }

    #[test]
    fn mouse_row_selection_is_separate_from_primary_actions() {
        let mut app = populated();

        assert_eq!(
            app.on_mouse(MouseAction::Select(session_target("worker", "s2"))),
            Action::None
        );
        assert_eq!(app.selected_index(), Some(4));
        assert_eq!(
            app.on_mouse(MouseAction::Primary(session_target("worker", "s2"))),
            Action::Attach {
                agent: "worker".into(),
                session: SessionName::new("s2").expect("valid session name"),
            }
        );

        assert_eq!(app.rows.len(), 5);
        assert_eq!(app.on_mouse(MouseAction::FoldTree("builder".into())), Action::None);
        assert_eq!(app.rows.len(), 4);
    }

    #[test]
    fn selection_and_mouse_targets_follow_the_resource_when_rows_move() {
        let mut app = populated();
        let rendered = session_target("worker", "s1");
        app.on_mouse(MouseAction::Select(rendered.clone()));
        assert_eq!(app.selected_index(), Some(3));

        app.apply_snapshot(
            vec![agent("worker"), agent("builder"), agent("analyst")],
            vec![
                session("worker", "s2", "working"),
                session("worker", "s1", "idle"),
                session("analyst", "a1", "working"),
                session("builder", "b1", "starting"),
            ],
        );
        assert_eq!(app.selected_index(), Some(5), "the new agent moved the session down");
        assert_eq!(
            app.on_mouse(MouseAction::Primary(rendered)),
            Action::Attach {
                agent: "worker".into(),
                session: SessionName::new("s1").expect("valid session name"),
            }
        );
        assert_eq!(
            app.on_mouse(MouseAction::Select(session_target("worker", "gone"))),
            Action::None
        );
        assert_eq!(
            app.selected_index(),
            Some(5),
            "a vanished target leaves the selection alone"
        );
    }

    #[test]
    fn mouse_wheel_selection_and_detail_scrolling_clamp_at_the_ends() {
        let mut app = populated();
        app.select_index(app.rows.len() - 1);

        app.on_mouse(MouseAction::MoveTree(1));
        assert_eq!(app.selected_index(), Some(app.rows.len() - 1));
        app.on_mouse(MouseAction::MoveTree(-100));
        assert_eq!(app.selected_index(), Some(0));

        app.detail = Some(Detail::text(
            "detail".into(),
            vec!["one".into(), "two".into(), "three".into()],
        ));
        app.on_mouse(MouseAction::ScrollDetail(100));
        assert_eq!(app.detail.as_ref().map(|detail| detail.scroll), Some(2));
        app.on_mouse(MouseAction::ScrollDetail(-100));
        assert_eq!(app.detail.as_ref().map(|detail| detail.scroll), Some(0));
    }

    #[test]
    fn clickable_actions_keep_confirmation_and_terminal_action_semantics() {
        let mut app = populated();
        assert_eq!(
            app.on_mouse(MouseAction::Key(KeyCode::Char('e'), KeyModifiers::NONE)),
            Action::Exec {
                agent: "builder".into()
            }
        );

        assert_eq!(
            app.on_mouse(MouseAction::Key(KeyCode::Char('d'), KeyModifiers::NONE)),
            Action::None
        );
        assert!(matches!(app.modal, Some(Modal::ConfirmDelete { .. })));
        assert_eq!(
            app.on_mouse(MouseAction::Key(KeyCode::Char('y'), KeyModifiers::NONE)),
            Action::Delete {
                agent: "builder".into()
            }
        );
    }

    #[test]
    fn archived_sessions_are_hidden_until_shown_and_toggle_from_their_row() {
        let mut app = populated();
        let b1 = SessionName::new("b1").expect("name");
        let b1_session = app.sessions.iter_mut().find(|session| session.name == b1).expect("b1");
        *b1_session = archived(b1_session.clone());
        app.rebuild();
        let b1_row = TreeRowId::Session {
            agent: "builder".into(),
            session: b1.clone(),
        };
        assert_eq!(app.tree_index(&b1_row), None, "archived sessions are hidden");
        assert_eq!(app.triage_counts().archived, 1, "but counted");
        assert_eq!(app.triage_counts().starting, 0);

        assert_eq!(app.on_key(key(KeyCode::Char('A'))), Action::None);
        assert!(app.tree_index(&b1_row).is_some(), "A shows them");
        app.selection = Some(b1_row);
        assert_eq!(app.hints().first().map(|hint| hint.description), Some("unarchive"));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Action::None,
            "an archived session is not attached"
        );
        assert!(app.modal.is_none(), "nor prompted");
        assert_eq!(app.on_key(key(KeyCode::Char('p'))), Action::None);
        assert!(app.modal.is_none());
        assert_eq!(
            app.on_key(key(KeyCode::Char('a'))),
            Action::SetArchived {
                agent: "builder".into(),
                session: b1,
                archived: false,
            },
            "a unarchives an archived session"
        );

        app.selection = Some(TreeRowId::Session {
            agent: "worker".into(),
            session: SessionName::new("s1").expect("name"),
        });
        assert!(matches!(
            app.on_key(key(KeyCode::Char('a'))),
            Action::SetArchived { archived: true, .. }
        ));
    }

    /// Archives a test session as the daemon reports it: Archiving until its
    /// harness has stopped.
    fn archived(mut session: Session) -> Session {
        session.archived_at = Some(time::OffsetDateTime::UNIX_EPOCH);
        if session.status.state != State::Archived {
            session.status.state = State::Archiving;
        }
        session
    }

    fn session_row(agent: &str, name: &str) -> TreeRowId {
        TreeRowId::Session {
            agent: agent.into(),
            session: SessionName::new(name).expect("name"),
        }
    }

    #[test]
    fn an_agent_counts_the_sessions_listed_under_it() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![agent("worker")],
            vec![
                archived(session("worker", "old", "waitingForInput")),
                session("worker", "main", "working"),
                session("worker", "review", "idle"),
            ],
        );
        let detail = |app: &App| app.render_rows()[0].detail.clone();
        assert_eq!(detail(&app), "2 sessions", "a hidden archived session is not counted");
        assert!(!app.render_rows()[0].attention, "nor does it ask for attention");

        app.on_key(key(KeyCode::Char('A')));
        assert_eq!(detail(&app), "3 sessions");

        app.filter = "main".into();
        app.rebuild();
        assert_eq!(detail(&app), "1 session", "the filter narrows the count");

        app.filter.clear();
        app.collapsed.insert("worker".into());
        app.rebuild();
        assert_eq!(detail(&app), "3 sessions", "a folded agent tells what unfolding shows");
    }

    /// A row the selection was on leaves the tree, and where the selection lands.
    struct NeighbourCase {
        why: &'static str,
        show_archived: bool,
        agents: &'static [&'static str],
        sessions: Vec<Session>,
        selected: TreeRowId,
        change: fn(&mut App),
        expected: TreeRowId,
    }

    /// Sessions s1 to s3 of `worker`, the named ones archived.
    fn worker_sessions(archived_names: &[&str]) -> Vec<Session> {
        ["s1", "s2", "s3"]
            .into_iter()
            .map(|name| {
                let session = session("worker", name, "idle");
                if archived_names.contains(&name) {
                    archived(session)
                } else {
                    session
                }
            })
            .collect()
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn the_selection_follows_its_neighbour_when_its_row_leaves() {
        let alpha_and_worker = || {
            vec![
                archived(session("alpha", "a1", "archived")),
                archived(session("alpha", "a2", "archived")),
                archived(session("worker", "s1", "archived")),
                archived(session("worker", "s2", "archived")),
                archived(session("worker", "s3", "archived")),
                session("worker", "s4", "idle"),
            ]
        };
        let cases = [
            NeighbourCase {
                why: "the last row falls back to the one above",
                show_archived: false,
                agents: &["a", "b", "c"],
                sessions: Vec::new(),
                selected: TreeRowId::Agent("c".into()),
                change: |app| app.apply_snapshot(vec![agent("a"), agent("b")], Vec::new()),
                expected: TreeRowId::Agent("b".into()),
            },
            NeighbourCase {
                why: "a middle row falls back to the one now in its place",
                show_archived: false,
                agents: &["a", "b", "c"],
                sessions: Vec::new(),
                selected: TreeRowId::Agent("b".into()),
                change: |app| app.apply_snapshot(vec![agent("a"), agent("c")], Vec::new()),
                expected: TreeRowId::Agent("c".into()),
            },
            NeighbourCase {
                why: "the next session takes the place of one that leaves",
                show_archived: false,
                agents: &["builder", "worker"],
                sessions: worker_sessions(&[]),
                selected: session_row("worker", "s2"),
                change: |app| app.apply_snapshot(vec![agent("builder"), agent("worker")], worker_sessions(&["s2"])),
                expected: session_row("worker", "s3"),
            },
            NeighbourCase {
                why: "the last session gives way to the one above",
                show_archived: false,
                agents: &["builder", "worker"],
                sessions: worker_sessions(&["s2"]),
                selected: session_row("worker", "s3"),
                change: |app| {
                    app.apply_snapshot(vec![agent("builder"), agent("worker")], worker_sessions(&["s2", "s3"]));
                },
                expected: session_row("worker", "s1"),
            },
            NeighbourCase {
                why: "the last listed session gives way to its agent",
                show_archived: false,
                agents: &["builder", "worker"],
                sessions: worker_sessions(&["s2", "s3"]),
                selected: session_row("worker", "s1"),
                change: |app| {
                    app.apply_snapshot(
                        vec![agent("builder"), agent("worker")],
                        worker_sessions(&["s1", "s2", "s3"]),
                    );
                },
                expected: TreeRowId::Agent("worker".into()),
            },
            NeighbourCase {
                why: "Sessions are matched by name, not position",
                show_archived: false,
                agents: &["worker"],
                sessions: vec![session("worker", "s2", "idle"), session("worker", "s3", "idle")],
                selected: session_row("worker", "s2"),
                change: |app| {
                    app.apply_snapshot(
                        vec![agent("worker")],
                        vec![
                            session("worker", "s1", "idle"),
                            archived(session("worker", "s2", "archived")),
                            session("worker", "s3", "idle"),
                        ],
                    );
                },
                expected: session_row("worker", "s3"),
            },
            NeighbourCase {
                why: "hiding archived sessions moves to a listed neighbour",
                show_archived: true,
                agents: &["worker"],
                sessions: vec![
                    archived(session("worker", "s1", "archived")),
                    session("worker", "s2", "idle"),
                ],
                selected: session_row("worker", "s1"),
                change: |app| {
                    app.on_key(key(KeyCode::Char('A')));
                },
                expected: session_row("worker", "s2"),
            },
            NeighbourCase {
                why: "rows above, of its own and of another agent, left with it",
                show_archived: true,
                agents: &["alpha", "worker"],
                sessions: alpha_and_worker(),
                selected: session_row("worker", "s3"),
                change: |app| {
                    app.on_key(key(KeyCode::Char('A')));
                },
                expected: session_row("worker", "s4"),
            },
            NeighbourCase {
                why: "a filter that keeps only one row before it",
                show_archived: true,
                agents: &["alpha", "worker"],
                sessions: alpha_and_worker(),
                selected: session_row("worker", "s4"),
                change: |app| {
                    app.filter = "s1".into();
                    app.rebuild();
                },
                expected: session_row("worker", "s1"),
            },
        ];

        for case in cases {
            let mut app = App::new();
            app.show_archived = case.show_archived;
            app.apply_snapshot(case.agents.iter().map(|name| agent(name)).collect(), case.sessions);
            app.selection = Some(case.selected);
            (case.change)(&mut app);
            assert_eq!(app.selection, Some(case.expected), "{}", case.why);
        }
    }

    #[test]
    fn tab_never_selects_a_hidden_archived_session() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![agent("worker")],
            vec![
                archived(session("worker", "s1", "waitingForInput")),
                session("worker", "s2", "idle"),
            ],
        );
        app.selection = Some(session_row("worker", "s2"));
        app.on_key(key(KeyCode::Tab));
        assert_eq!(
            app.selection,
            Some(session_row("worker", "s2")),
            "nothing listed needs you"
        );
        assert_eq!(app.triage_counts().needs_you, 0);

        app.on_key(key(KeyCode::Char('A')));
        app.on_key(key(KeyCode::Tab));
        assert_eq!(
            app.selection,
            Some(session_row("worker", "s2")),
            "nor a shown one, which nobody answers"
        );
    }

    #[test]
    fn an_archived_session_reads_archiving_until_its_harness_stops() {
        let mut app = App::new();
        app.show_archived = true;
        app.apply_snapshot(
            vec![agent("worker")],
            vec![
                archived(session("worker", "s1", "waitingForInput")),
                archived(session("worker", "s2", "archived")),
            ],
        );
        let rows = app.render_rows();
        assert_eq!((rows[1].name.as_str(), rows[1].state), ("s1", "Archiving"));
        assert!(!rows[1].attention, "an archived session never asks for attention");
        assert_eq!((rows[2].name.as_str(), rows[2].state), ("s2", "Archived"));
        app.filter = "archiving".into();
        app.rebuild();
        assert_eq!(app.render_rows().len(), 2, "the filter matches the shown label");
    }

    #[test]
    fn an_archive_applies_to_the_tree_as_recorded_and_a_clears_its_notice() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![agent("worker")],
            vec![session("worker", "s1", "working"), session("worker", "s2", "idle")],
        );
        app.selection = Some(session_row("worker", "s1"));
        assert_eq!(
            app.on_key(key(KeyCode::Char('a'))),
            Action::SetArchived {
                agent: "worker".into(),
                session: SessionName::new("s1").expect("name"),
                archived: true,
            }
        );
        app.archive_changed(archived(session("worker", "s1", "working")), Instant::now());
        assert_eq!(
            app.tree_index(&session_row("worker", "s1")),
            None,
            "gone before the watch replies"
        );
        assert_eq!(app.selection, Some(session_row("worker", "s2")));
        assert_eq!(app.triage_counts().archived, 1);

        app.on_key(key(KeyCode::Char('A')));
        assert!(app.notice.is_none(), "showing archived sessions answers the notice");
        assert_eq!(app.render_rows()[1].state, "Archiving");

        app.archive_changed(archived(session("worker", "gone", "idle")), Instant::now());
        assert_eq!(app.sessions.len(), 2, "a session the tree does not list is not added");
    }

    #[test]
    fn archiving_tells_what_happened_for_a_while() {
        let mut app = App::new();
        let now = Instant::now();
        app.archive_changed(archived(session("worker", "s1", "archived")), now);
        assert_eq!(
            app.notice.as_ref().map(|(text, _)| text.as_str()),
            Some("s1 archived · A to show")
        );
        app.show_archived = true;
        app.archive_changed(archived(session("worker", "s2", "working")), now);
        assert_eq!(app.notice.as_ref().map(|(text, _)| text.as_str()), Some("s2 archived"));
        app.archive_changed(session("worker", "s1", "idle"), now);
        assert_eq!(
            app.notice.as_ref().map(|(text, _)| text.as_str()),
            Some("s1 unarchived")
        );
        app.expire_notice(now + NOTICE_DURATION.saturating_sub(Duration::from_millis(1)));
        assert!(app.notice.is_some());
        app.expire_notice(now + NOTICE_DURATION);
        assert!(app.notice.is_none());
    }

    #[test]
    fn deleting_a_session_row_confirms_first_and_leaves_the_agent_alone() {
        let mut app = populated();
        app.selection = Some(TreeRowId::Session {
            agent: "builder".into(),
            session: SessionName::new("b1").expect("name"),
        });

        assert_eq!(app.on_key(key(KeyCode::Char('d'))), Action::None);
        let Some(Modal::ConfirmDeleteSession { agent, session }) = &app.modal else {
            panic!("deleting a session must ask for confirmation");
        };
        assert_eq!((agent.as_str(), session.as_str()), ("builder", "b1"));

        assert_eq!(app.on_key(key(KeyCode::Char('n'))), Action::None);
        assert!(app.modal.is_none(), "cancelling must not delete anything");

        app.on_key(key(KeyCode::Char('d')));
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Action::DeleteSession {
                agent: "builder".into(),
                session: SessionName::new("b1").expect("name"),
            }
        );
    }

    #[test]
    fn mouse_forward_actions_select_edit_and_delete_the_target() {
        let mut app = App::new();
        app.view = View::Forwards;
        app.set_forwards(vec![
            ForwardEntry {
                id: 10,
                agent: "first".into(),
                local: "127.0.0.1:8000".into(),
                guest_port: 80,
                status: None,
                finished: false,
            },
            ForwardEntry {
                id: 20,
                agent: "second".into(),
                local: "127.0.0.1:9000".into(),
                guest_port: 90,
                status: None,
                finished: false,
            },
        ]);

        assert_eq!(app.on_mouse(MouseAction::Select(RowTarget::Forward(20))), Action::None);
        assert_eq!(app.forward_selected, 1);
        assert_eq!(app.on_mouse(MouseAction::Primary(RowTarget::Forward(20))), Action::None);
        assert!(matches!(
            app.modal,
            Some(Modal::PortForward(ForwardForm { replace: Some(20), .. }))
        ));

        app.modal = None;
        assert_eq!(
            app.on_mouse(MouseAction::Key(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Action::DeleteForward { id: 20 }
        );
    }

    #[test]
    fn deleting_an_agent_requires_confirmation() {
        let mut app = populated();
        assert_eq!(app.on_key(key(KeyCode::Char('d'))), Action::None);
        assert!(matches!(app.modal, Some(Modal::ConfirmDelete { .. })));
        assert_eq!(app.on_key(key(KeyCode::Char('n'))), Action::None);
        assert!(app.modal.is_none());
        app.on_key(key(KeyCode::Char('d')));
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Action::Delete {
                agent: "builder".into()
            }
        );
        assert!(app.modal.is_none());
    }

    #[test]
    fn new_session_modal_validates_the_name_and_creates_on_enter() {
        let mut app = populated();
        app.on_key(key(KeyCode::Char('n')));
        let Some(Modal::NewSession(form)) = &mut app.modal else {
            panic!("expected the NewSession modal");
        };
        form.generated = None;
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        assert!(
            matches!(&app.modal, Some(Modal::NewSession(form)) if form.error.is_some()),
            "an empty name is refused when no name was generated"
        );
        app.on_key(key(KeyCode::Char('s')));
        app.on_key(key(KeyCode::Char('!')));
        app.on_key(key(KeyCode::Char('1')));
        let action = app.on_key(key(KeyCode::Enter));
        assert_eq!(
            action,
            Action::CreateSession {
                agent: "builder".into(),
                session: SessionName::new("s1").expect("valid name"),
                harness: Harness::ClaudeCode,
                model_selection: ModelSelection::default(),
            }
        );
        assert!(app.modal.is_none());
    }

    #[test]
    fn new_session_modal_rejects_an_existing_name_instead_of_attaching() {
        let mut app = populated();
        app.select_index(2);
        app.on_key(key(KeyCode::Char('n')));
        type_text(&mut app, "s1");
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        assert!(matches!(
            &app.modal,
            Some(Modal::NewSession(form)) if form.error.as_deref() == Some("session \"s1\" already exists")
        ));
    }

    #[test]
    fn new_session_modal_creates_an_unnamed_session_under_the_generated_name() {
        let mut app = populated();
        app.on_key(key(KeyCode::Char('n')));
        let Some(Modal::NewSession(form)) = &app.modal else {
            panic!("expected the NewSession modal");
        };
        let generated = form.generated.clone().expect("a generated name");
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Action::CreateSession {
                agent: "builder".into(),
                session: generated,
                harness: Harness::ClaudeCode,
                model_selection: ModelSelection::default(),
            }
        );
    }

    #[test]
    fn new_session_modal_rejects_a_generated_name_taken_since_it_opened() {
        let mut app = populated();
        app.on_key(key(KeyCode::Char('n')));
        let Some(Modal::NewSession(form)) = &app.modal else {
            panic!("expected the NewSession modal");
        };
        let generated = form.generated.clone().expect("a generated name");
        let mut sessions = app.sessions.clone();
        sessions.push(session("builder", generated.as_str(), "idle"));
        app.apply_snapshot(app.agents.clone(), sessions);
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        assert!(matches!(
            &app.modal,
            Some(Modal::NewSession(form))
                if form.error.as_deref() == Some(format!("session {:?} already exists", generated.as_str()).as_str())
        ));
    }

    #[test]
    fn new_session_modal_generates_a_name_the_agent_has_no_session_by() {
        let mut names = session_names::all().collect::<Vec<_>>();
        let free = names.pop().expect("names");
        let mut sessions = names
            .iter()
            .map(|name| session("worker", name, "idle"))
            .collect::<Vec<_>>();
        sessions.push(session("builder", &free, "idle"));
        let mut app = App::new();
        app.apply_snapshot(vec![agent("worker"), agent("builder")], sessions);
        app.select_index(2);
        app.on_key(key(KeyCode::Char('n')));
        assert!(matches!(
            &app.modal,
            Some(Modal::NewSession(form))
                if form.agent == "worker" && form.generated.as_ref().map(SessionName::as_str) == Some(free.as_str())
        ));
    }

    #[test]
    fn new_session_form_types_model_and_effort_and_shows_manifest_defaults() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![agent_named(
                "worker",
                "\x20   - type: claudeCode\n\x20     auth: mediated\n\x20     defaults:\n\x20       model: fable\n\x20       effort: high\n",
            )],
            Vec::new(),
        );
        app.on_key(key(KeyCode::Char('n')));
        let form = |app: &App| match &app.modal {
            Some(Modal::NewSession(form)) => form.clone(),
            _ => panic!("expected the NewSession modal"),
        };
        assert_eq!(form(&app).field, SessionField::Name);
        assert_eq!(form(&app).model_default(), Some("fable"));
        assert_eq!(form(&app).effort_default(), Some("high"));
        assert_eq!(app.hints(), &NEW_SESSION_HINTS);

        app.on_key(key(KeyCode::Char('s')));
        app.on_key(key(KeyCode::Tab));
        assert_eq!(form(&app).field, SessionField::Model);
        for character in "gpt 5.4".chars() {
            app.on_key(key(KeyCode::Char(character)));
        }
        assert_eq!(form(&app).model, "gpt 5.4", "typed input is kept as typed");
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        let error = form(&app).error.expect("an invalid model is reported, not reshaped");
        assert!(error.contains("model must be 1-128"), "{error}");
        app.on_key(key(KeyCode::Backspace));
        app.on_key(key(KeyCode::Backspace));
        app.on_key(key(KeyCode::Backspace));
        app.on_key(key(KeyCode::Backspace));
        for character in "5.4".chars() {
            app.on_key(key(KeyCode::Char(character)));
        }
        assert_eq!(form(&app).model, "gpt5.4");
        assert_eq!(form(&app).error, None, "editing clears the error");
        app.on_key(key(KeyCode::Down));
        assert_eq!(form(&app).field, SessionField::Effort);
        app.on_key(key(KeyCode::Char('x')));
        app.on_key(key(KeyCode::Backspace));
        app.on_key(key(KeyCode::BackTab));
        app.on_key(key(KeyCode::Up));
        assert_eq!(form(&app).field, SessionField::Name);
        assert_eq!(form(&app).name, "s");

        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Action::CreateSession {
                agent: "worker".into(),
                session: SessionName::new("s").expect("valid name"),
                harness: Harness::ClaudeCode,
                model_selection: ModelSelection {
                    model: Some(Model::new("gpt5.4").expect("model")),
                    effort: None,
                },
            },
            "an empty effort leaves the manifest default to the daemon"
        );
    }

    #[test]
    fn new_session_preselects_the_default_harness_and_cycles() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![agent_named(
                "worker",
                "\x20   - type: claudeCode\n\x20     version: \"1.0.0\"\n\x20     auth: mediated\n\
                 \x20   - type: codex\n\x20     version: \"1.0.0\"\n\x20     auth: mediated\n\
                 \x20     default: true\n",
            )],
            Vec::new(),
        );
        app.on_key(key(KeyCode::Char('n')));
        let Some(Modal::NewSession(form)) = &app.modal else {
            panic!("expected the NewSession modal");
        };
        assert_eq!(form.harness, 1);
        app.on_key(key(KeyCode::Right));
        let Some(Modal::NewSession(form)) = &app.modal else {
            panic!("expected the NewSession modal");
        };
        assert_eq!(form.harness, 0);
        app.on_key(key(KeyCode::Left));
        app.on_key(key(KeyCode::Left));
        let Some(Modal::NewSession(form)) = &app.modal else {
            panic!("expected the NewSession modal");
        };
        assert_eq!(form.harness, 0, "the picker wraps in both directions");
        app.on_key(key(KeyCode::Char('s')));
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Action::CreateSession {
                agent: "worker".into(),
                session: SessionName::new("s1").expect("valid name"),
                harness: Harness::ClaudeCode,
                model_selection: ModelSelection::default(),
            }
        );
    }

    #[test]
    fn new_session_on_an_agent_without_a_harness_says_why() {
        let mut app = App::new();
        app.apply_snapshot(vec![agent_named("runner", "\x20   []\n")], Vec::new());
        app.on_key(key(KeyCode::Char('n')));
        assert!(app.modal.is_none());
        assert_eq!(
            app.error.as_deref(),
            Some("runner declares no harness, so it runs no sessions")
        );
    }

    fn candidates(entries: &[(&str, &str)]) -> Vec<ManifestCandidate> {
        entries
            .iter()
            .map(|(directory, name)| {
                ManifestCandidate::new(PathBuf::from(directory).join("agent.yaml"), Ok((*name).to_owned()))
            })
            .collect()
    }

    fn create_form(app: &App) -> &CreateForm {
        let Some(Modal::CreateAgent(form)) = &app.modal else {
            panic!("expected the CreateAgent modal");
        };
        form
    }

    #[test]
    fn create_key_requests_manifest_discovery_even_without_agents() {
        let mut app = App::new();
        app.apply_snapshot(Vec::new(), Vec::new());
        assert_eq!(app.hints(), &EMPTY_HINTS);
        assert_eq!(app.on_key(key(KeyCode::Char('c'))), Action::OpenCreate);
        let mut app = populated();
        assert_eq!(app.on_key(key(KeyCode::Char('c'))), Action::OpenCreate);
        app.select_index(1);
        assert_eq!(app.on_key(key(KeyCode::Char('c'))), Action::OpenCreate);
    }

    #[test]
    fn discovery_results_wait_for_an_open_view_to_close() {
        let mut app = populated();
        app.manifests_discovered(candidates(&[("/sources/stale", "stale")]), None);
        assert!(app.modal.is_none());

        app.discovering = true;
        app.on_key(key(KeyCode::Char('s')));
        app.manifests_discovered(candidates(&[("/sources/worker", "worker")]), None);
        assert!(!app.discovering);
        assert!(app.modal.is_none());
        app.open_queued_create();
        assert!(app.modal.is_none());

        app.on_key(key(KeyCode::Esc));
        app.open_queued_create();
        assert_eq!(create_form(&app).placeholder(&app.agents).as_deref(), Some("worker-1"));
        assert!(app.queued_candidates.is_none());

        let mut app = populated();
        app.discovering = true;
        app.manifests_discovered(candidates(&[("/sources/worker", "worker")]), None);
        assert_eq!(create_form(&app).placeholder(&app.agents).as_deref(), Some("worker-1"));
        assert_eq!(create_form(&app).error, None);
    }

    #[test]
    fn the_create_form_says_why_the_definitions_could_not_be_listed() {
        let mut app = populated();
        app.discovering = true;
        app.manifests_discovered(
            candidates(&[("/sources/worker", "worker")]),
            Some("could not list the definitions: refused".to_owned()),
        );
        assert_eq!(create_form(&app).placeholder(&app.agents).as_deref(), Some("worker-1"));
        assert_eq!(
            create_form(&app).error.as_deref(),
            Some("could not list the definitions: refused")
        );
    }

    #[test]
    fn open_create_preselects_the_highlighted_agents_manifest() {
        let mut app = populated();
        for agent in &mut app.agents {
            if agent.metadata.name == "worker" {
                agent.status.provenance = Some(agent::Provenance {
                    source_directory: PathBuf::from("/sources/worker"),
                    manifest_path: Some(PathBuf::from("/sources/worker/agent.nested.yaml")),
                    env_file: None,
                });
            }
        }
        app.select_index(3);
        let mut discovered = candidates(&[("/sources/builder", "builder"), ("/sources/worker", "worker")]);
        discovered.push(ManifestCandidate::new(
            PathBuf::from("/sources/worker/agent.nested.yaml"),
            Ok("worker-nested".into()),
        ));
        app.open_create(discovered);
        let form = create_form(&app);
        assert_eq!(form.agent, 1);
        assert_eq!(form.variant, 1);
        assert_eq!(form.variant_label(), Some("nested".into()));
        assert_eq!(form.placeholder(&app.agents).as_deref(), Some("worker-nested-1"));
        assert_eq!(app.hints(), &CREATE_AGENT_HINTS);
    }

    #[test]
    fn create_form_placeholder_follows_selection_and_typed_values_win() {
        let mut app = populated();
        app.open_create(candidates(&[("/a", "alpha"), ("/b", "beta")]));
        assert_eq!(create_form(&app).placeholder(&app.agents).as_deref(), Some("alpha-1"));
        app.on_key(key(KeyCode::Right));
        assert_eq!(create_form(&app).placeholder(&app.agents).as_deref(), Some("beta-1"));
        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Char('m')));
        app.on_key(key(KeyCode::Char('E')));
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(create_form(&app).name, "my");
        app.on_key(key(KeyCode::Tab));
        assert_eq!(create_form(&app).field, CreateField::EnvironmentFile);
        for character in "../private/beta.env".chars() {
            app.on_key(key(KeyCode::Char(character)));
        }
        app.on_key(key(KeyCode::Char('x')));
        app.on_key(key(KeyCode::Backspace));
        let Action::CreateAgent {
            manifest,
            name,
            env_file,
            ..
        } = app.on_key(key(KeyCode::Enter))
        else {
            panic!("expected a CreateAgent action");
        };
        assert_eq!(manifest, PathBuf::from("/b/agent.yaml"));
        assert_eq!(name, "my");
        assert_eq!(env_file, Some(PathBuf::from("../private/beta.env")));
    }

    #[test]
    fn create_form_offers_agentds_definition_by_reference_on_the_working_directory() {
        let mut app = populated();
        let mut candidate = ManifestCandidate::new(
            PathBuf::from("/agentd/bundled/abc/agent.yaml"),
            Ok("builder".to_owned()),
        )
        .referenced_as("agent-builder".to_owned());
        candidate.slots = 1;
        app.open_create(vec![candidate.clone()]);
        assert_eq!(
            create_form(&app).agent().map(AgentDefinition::label).as_deref(),
            Some("agent-builder")
        );
        let Action::None = app.on_key(key(KeyCode::Enter)) else {
            panic!("a definition that needs a folder has none");
        };
        assert_eq!(
            create_form(&app).error.as_deref(),
            Some("this definition works on a folder; start the TUI in it")
        );

        candidate.folder = Some(PathBuf::from("/src/app"));
        app.modal = None;
        app.open_create(vec![candidate]);
        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Char('e')));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(
            create_form(&app).error.as_deref(),
            Some("agentd's definitions read no environment file")
        );
        app.on_key(key(KeyCode::Backspace));
        let Action::CreateAgent {
            manifest,
            folder,
            env_file,
            ..
        } = app.on_key(key(KeyCode::Enter))
        else {
            panic!("expected a CreateAgent action");
        };
        assert_eq!(manifest, PathBuf::from("/agentd/bundled/abc/agent.yaml"));
        assert_eq!(folder, Some(PathBuf::from("/src/app")));
        assert_eq!(env_file, None);
    }

    #[test]
    fn create_form_numbers_the_placeholder_past_taken_names() {
        let mut app = populated();
        app.apply_snapshot(vec![agent("worker"), agent("worker-1"), agent("worker-3")], Vec::new());
        app.open_create(candidates(&[("/sources/worker", "worker")]));
        assert_eq!(create_form(&app).placeholder(&app.agents).as_deref(), Some("worker-2"));
        let Action::CreateAgent {
            manifest,
            name,
            env_file,
            ..
        } = app.on_key(key(KeyCode::Enter))
        else {
            panic!("expected a CreateAgent action");
        };
        assert_eq!(manifest, PathBuf::from("/sources/worker/agent.yaml"));
        assert_eq!(name, "worker-2", "nothing typed submits the placeholder");
        assert_eq!(env_file, None);
        assert!(app.modal.is_none());

        let longest = "a".repeat(::sandbox::MAX_SANDBOX_NAME_BYTES);
        assert_eq!(numbered_name(&longest, &[]), longest);
        let almost = "a".repeat(::sandbox::MAX_SANDBOX_NAME_BYTES - 2);
        assert_eq!(numbered_name(&almost, &[]), format!("{almost}-1"));
    }

    #[test]
    fn create_form_reports_duplicates_and_invalid_names_on_submit() {
        let mut app = populated();
        app.open_create(candidates(&[("/sources/worker", "worker")]));
        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Tab));
        for character in "worker".chars() {
            app.on_key(key(KeyCode::Char(character)));
        }
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        assert_eq!(
            create_form(&app).error.as_deref(),
            Some("agent \"worker\" already exists")
        );
        for _ in 0.."worker".len() {
            app.on_key(key(KeyCode::Backspace));
        }
        app.on_key(key(KeyCode::Char('-')));
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        let error = create_form(&app).error.as_deref().expect("invalid name error");
        assert!(error.starts_with("name:"));
        app.on_key(key(KeyCode::Backspace));
        app.on_key(key(KeyCode::Char('w')));
        app.on_key(key(KeyCode::Char('2')));
        let Action::CreateAgent { name, .. } = app.on_key(key(KeyCode::Enter)) else {
            panic!("expected a CreateAgent action");
        };
        assert_eq!(name, "w2");
    }

    #[test]
    fn create_form_blocks_unreadable_manifests_and_variants_and_empty_pickers() {
        let mut app = populated();
        app.open_create(vec![ManifestCandidate::new(
            PathBuf::from("/gone/agent.yaml"),
            Err("manifest cannot be decoded".into()),
        )]);
        assert_eq!(create_form(&app).placeholder(&app.agents), None);
        app.on_key(key(KeyCode::Enter));
        assert_eq!(create_form(&app).error.as_deref(), Some("manifest cannot be decoded"));
        app.on_key(key(KeyCode::Esc));
        assert!(app.modal.is_none());

        app.open_create(vec![
            ManifestCandidate::new(PathBuf::from("/sources/full/agent.yaml"), Ok("full".into())),
            ManifestCandidate::new(
                PathBuf::from("/sources/full/agent.broken.yaml"),
                Err("agent.broken.yaml: missing base".into()),
            ),
        ]);
        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Right));
        let form = create_form(&app);
        assert_eq!(
            form.variant_label(),
            Some("broken".into()),
            "an invalid variant stays visible"
        );
        assert_eq!(form.placeholder(&app.agents), None);
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        assert_eq!(
            create_form(&app).error.as_deref(),
            Some("agent.broken.yaml: missing base")
        );
        app.on_key(key(KeyCode::Esc));

        app.open_create(Vec::new());
        app.on_key(key(KeyCode::Enter));
        assert!(create_form(&app).error.is_some());
    }

    #[test]
    fn create_form_selection_wraps_and_clears_errors() {
        let mut app = populated();
        let mut discovered = candidates(&[("/a", "builder"), ("/b", "beta")]);
        discovered.push(ManifestCandidate::new(
            PathBuf::from("/a/agent.nested.yaml"),
            Ok("builder-nested".into()),
        ));
        app.open_create(discovered);
        if let Some(Modal::CreateAgent(form)) = &mut app.modal {
            form.error = Some("rejected".into());
        }
        app.on_key(key(KeyCode::Left));
        let form = create_form(&app);
        assert_eq!(form.agent, 1);
        assert_eq!(form.variant, 0);
        assert_eq!(form.error, None);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(create_form(&app).field, CreateField::Variant);
        app.on_key(key(KeyCode::Right));
        assert_eq!(create_form(&app).variant, 0);
        app.on_key(key(KeyCode::BackTab));
        app.on_key(key(KeyCode::Right));
        assert_eq!(create_form(&app).agent, 0);
        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Right));
        assert_eq!(create_form(&app).variant, 1);
        assert_eq!(create_form(&app).variant_label(), Some("nested".into()));
        assert_eq!(
            create_form(&app).placeholder(&app.agents).as_deref(),
            Some("builder-nested-1")
        );
    }

    #[test]
    fn a_created_agent_is_shown_and_selected_before_the_watch_reports_it() {
        let mut app = populated();
        app.agent_applied(agent("analyst"));
        assert_eq!(app.selected_index(), Some(0));
        assert_eq!(app.agents.len(), 3);

        app.apply_snapshot(vec![agent("worker"), agent("builder"), agent("analyst")], Vec::new());
        assert_eq!(app.selected_index(), Some(0), "the watch reply keeps the selection");
    }

    fn failed_agent(name: &str, failure: FailureKind) -> Agent {
        let mut agent = agent(name);
        agent.status.conditions.push(agent::Condition {
            kind: "Ready".into(),
            status: ConditionStatus::False,
            reason: "ImageBuildFailed".into(),
            message: "Dockerfile not found".into(),
            last_transition_time: None,
        });
        agent.status.failure = Some(failure);
        agent
    }

    fn provisioning_agent(name: &str, failure: Option<FailureKind>) -> Agent {
        let phase = sandbox::SandboxPhase::ImageResolve.phase();
        let step = sandbox::StepId::generate();
        let mut progress = Progress::new();
        for event in [
            sandbox::ProgressEvent::PhaseStarted { phase },
            sandbox::ProgressEvent::StepStarted {
                id: step.clone(),
                name: "Pull OCI image".into(),
                unit: Some(sandbox::ProgressUnit::Bytes),
                total: Some(2048),
            },
            sandbox::ProgressEvent::StepProgress {
                id: step,
                completed: 1024,
                total: None,
            },
        ] {
            progress.apply(&event);
        }
        let mut agent = failed_agent(name, FailureKind::Transient);
        agent.status.failure = failure;
        agent.status.progress = Some(agent::progress::Provisioning {
            pass: agent::resources::Changes::new().revision(),
            progress,
        });
        agent
    }

    #[test]
    fn an_agent_waiting_for_a_volume_says_which_and_why() {
        let mut waiting = agent("analyst");
        waiting.status.conditions.push(agent::Condition {
            kind: "Ready".into(),
            status: ConditionStatus::False,
            reason: Condition::REASON_WAITING_FOR_VOLUMES.into(),
            message: "volume \"apps\" is taking its first copy".into(),
            last_transition_time: None,
        });
        let mut app = App::new();
        app.apply_snapshot(vec![waiting], Vec::new());
        let rows = app.render_rows();
        assert_eq!(
            (rows[0].state, rows[0].tone, rows[0].detail.as_str()),
            ("Waiting", Tone::Yellow, "volume \"apps\" is taking its first copy")
        );
    }

    #[test]
    fn a_ready_agent_without_its_account_or_checkout_says_what_it_lacks() {
        let mut lacking = ready_agent("lacking");
        for (kind, status, message) in [
            (
                Condition::ACCOUNTS,
                ConditionStatus::False,
                "run `agentctl github login default`",
            ),
            (Condition::WORKSPACE, ConditionStatus::False, "could not clone"),
            (
                Condition::OPTIONAL_SOURCES,
                ConditionStatus::False,
                "left out ~/.gitconfig",
            ),
        ] {
            lacking.status.conditions.push(agent::Condition {
                kind: kind.into(),
                status,
                reason: String::new(),
                message: message.into(),
                last_transition_time: None,
            });
        }
        let mut app = App::new();
        app.apply_snapshot(vec![lacking], Vec::new());
        let rows = app.render_rows();
        assert_eq!(
            (rows[0].state, rows[0].tone, rows[0].detail.as_str()),
            (
                "Ready",
                Tone::Yellow,
                "run `agentctl github login default` · could not clone"
            )
        );
    }

    #[test]
    fn agent_state_comes_from_typed_status_and_the_pass_in_progress() {
        let mut terminating = ready_agent("done");
        terminating.metadata.deletion_timestamp = Some(time::OffsetDateTime::now_utc());
        let mut updating = provisioning_agent("updating", Some(FailureKind::Invalid));
        updating.metadata.generation = 2;
        updating.status.observed_generation = 1;
        let mut app = App::new();
        app.apply_snapshot(
            vec![
                ready_agent("alive"),
                terminating,
                agent("fresh"),
                failed_agent("broken", FailureKind::Invalid),
                failed_agent("flaky", FailureKind::Transient),
                provisioning_agent("pulling", None),
                provisioning_agent("retrying", Some(FailureKind::Transient)),
                updating,
            ],
            Vec::new(),
        );
        let states = app
            .render_rows()
            .into_iter()
            .map(|row| (row.name, row.state, row.tone, row.detail))
            .collect::<Vec<_>>();
        assert_eq!(
            states,
            [
                ("alive".into(), "Ready", Tone::Green, String::new()),
                ("broken".into(), "Failed", Tone::Red, "Dockerfile not found".into()),
                ("done".into(), "Terminating", Tone::Red, String::new()),
                ("flaky".into(), "Retrying", Tone::Yellow, "Dockerfile not found".into()),
                ("fresh".into(), "Pending", Tone::Gray, String::new()),
                (
                    "pulling".into(),
                    "Provisioning",
                    Tone::Cyan,
                    "Resolve sandbox image · Pull OCI image: 1.0 KiB / 2.0 KiB".into()
                ),
                (
                    "retrying".into(),
                    "Retrying",
                    Tone::Yellow,
                    "Resolve sandbox image · Pull OCI image: 1.0 KiB / 2.0 KiB".into()
                ),
                (
                    "updating".into(),
                    "Provisioning",
                    Tone::Cyan,
                    "Resolve sandbox image · Pull OCI image: 1.0 KiB / 2.0 KiB".into()
                ),
            ]
        );
        assert_eq!(
            app.triage_counts().provisioning,
            2,
            "the header counts the rows shown as Provisioning"
        );
    }

    #[test]
    fn a_held_session_says_why() {
        let mut held = session("worker", "s1", "starting");
        held.status.lifecycle.failure = Some("Agent \"worker\" is not ready: the guest stalled".into());
        let mut app = App::new();
        app.apply_snapshot(vec![ready_agent("worker")], vec![held]);
        let rows = app.render_rows();
        assert_eq!(
            rows[1].detail,
            "Claude Code · Agent \"worker\" is not ready: the guest stalled"
        );
    }

    #[test]
    fn a_stalled_guest_is_shown_as_unresponsive_even_while_a_pass_retries() {
        let mut stalled = provisioning_agent("stalled", Some(FailureKind::Transient));
        stalled.status.conditions = vec![
            agent::Condition {
                kind: agent::Condition::SANDBOX_RESPONSIVE.into(),
                status: ConditionStatus::False,
                reason: "HeartbeatStale".into(),
                message: "the guest has not reported progress for more than 15s".into(),
                last_transition_time: None,
            },
            agent::Condition {
                kind: "Ready".into(),
                status: ConditionStatus::False,
                reason: "SandboxUnresponsive".into(),
                message: "Agent sandbox is not responding: the guest has not reported progress for more than 15s"
                    .into(),
                last_transition_time: None,
            },
        ];
        let mut app = App::new();
        app.apply_snapshot(vec![stalled], Vec::new());
        let rows = app.render_rows();
        assert_eq!(
            (rows[0].state, rows[0].tone, rows[0].detail.as_str()),
            (
                "Unresponsive",
                Tone::Red,
                "Agent sandbox is not responding: the guest has not reported progress for more than 15s"
            )
        );
    }

    fn not_ready_agent(name: &str, run_state: RunState, reason: &str) -> Agent {
        let mut agent = agent(name);
        agent.spec.run_state = Some(run_state);
        agent.status.conditions.push(agent::Condition {
            kind: agent::Condition::READY.into(),
            status: ConditionStatus::False,
            reason: reason.into(),
            message: String::new(),
            last_transition_time: None,
        });
        agent
    }

    #[test]
    fn a_stopped_agent_reads_stopped_and_one_changing_reads_stopping_or_starting() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![
                not_ready_agent("a-stopped", RunState::Stopped, agent::Condition::REASON_STOPPED),
                not_ready_agent("b-stopping", RunState::Stopped, agent::Condition::REASON_STOPPING),
                // Asked to stop, but the last pass still recorded it Ready.
                {
                    let mut agent = ready_agent("c-asked");
                    agent.spec.run_state = Some(RunState::Stopped);
                    agent
                },
                not_ready_agent("d-starting", RunState::Running, agent::Condition::REASON_STARTING),
            ],
            Vec::new(),
        );
        let states = app
            .render_rows()
            .into_iter()
            .map(|row| (row.name, row.state, row.tone))
            .collect::<Vec<_>>();
        assert_eq!(
            states,
            [
                ("a-stopped".into(), "Stopped", Tone::Gray),
                ("b-stopping".into(), "Stopping", Tone::Cyan),
                ("c-asked".into(), "Stopping", Tone::Cyan),
                ("d-starting".into(), "Starting", Tone::Cyan),
            ]
        );
    }

    #[test]
    fn a_restarting_agent_reads_restarting_until_stopped_and_starting_after() {
        let restart = Some(time::OffsetDateTime::UNIX_EPOCH);
        // Recorded unresponsive and failed by the passes before the restart was asked for.
        let mut stalled = provisioning_agent("a-stalled", Some(FailureKind::Transient));
        stalled.status.conditions = vec![agent::Condition {
            kind: "Ready".into(),
            status: ConditionStatus::False,
            reason: "SandboxUnresponsive".into(),
            message: String::new(),
            last_transition_time: None,
        }];
        stalled.metadata.generation = stalled.status.observed_generation + 1;
        stalled.metadata.restart_timestamp = restart;
        let mut stopped = not_ready_agent("b-stopped", RunState::Running, agent::Condition::REASON_STOPPED);
        stopped.metadata.restart_timestamp = restart;
        stopped.status.observed_restart_timestamp = restart;
        let mut app = App::new();
        app.apply_snapshot(vec![stalled, stopped], Vec::new());
        let states = app
            .render_rows()
            .into_iter()
            .map(|row| (row.name, row.state))
            .collect::<Vec<_>>();
        assert_eq!(
            states,
            [("a-stalled".into(), "Restarting"), ("b-stopped".into(), "Starting")]
        );
    }

    #[test]
    fn r_restarts_an_agent_once_confirmed_but_not_a_stopped_one() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![
                not_ready_agent("idle", RunState::Stopped, agent::Condition::REASON_STOPPED),
                ready_agent("worker"),
            ],
            Vec::new(),
        );

        app.select_index(1);
        assert_eq!(app.on_key(key(KeyCode::Char('r'))), Action::None);
        assert!(matches!(&app.modal, Some(Modal::ConfirmRestart { agent }) if agent == "worker"));
        assert_eq!(app.hints(), &CONFIRM_HINTS);
        assert_eq!(app.on_key(key(KeyCode::Char('n'))), Action::None, "declined");
        assert!(app.modal.is_none());
        app.on_key(key(KeyCode::Char('r')));
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Action::Restart { agent: "worker".into() }
        );

        app.select_index(0);
        assert_eq!(app.on_key(key(KeyCode::Char('r'))), Action::None);
        assert!(app.modal.is_none(), "x starts a stopped agent");
    }

    #[test]
    fn shift_x_stops_every_running_agent_at_once_once_confirmed() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![
                not_ready_agent("idle", RunState::Stopped, agent::Condition::REASON_STOPPED),
                not_ready_agent("leaving", RunState::Stopped, agent::Condition::REASON_STOPPING),
                ready_agent("reviewer"),
                ready_agent("worker"),
            ],
            Vec::new(),
        );
        assert_eq!(app.on_key(key(KeyCode::Char('X'))), Action::None);
        assert_eq!(app.hints(), &CONFIRM_HINTS);
        assert_eq!(app.on_key(key(KeyCode::Char('n'))), Action::None, "declined");
        assert!(app.modal.is_none());
        app.on_key(key(KeyCode::Char('X')));
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Action::StopAll {
                agents: vec!["leaving".into(), "reviewer".into(), "worker".into()]
            },
            "the stopped agent is left alone, and the one still stopping can be cut short"
        );

        let mut idle = App::new();
        idle.apply_snapshot(
            vec![not_ready_agent(
                "idle",
                RunState::Stopped,
                agent::Condition::REASON_STOPPED,
            )],
            Vec::new(),
        );
        idle.on_key(key(KeyCode::Char('X')));
        assert!(idle.modal.is_none());
        assert!(idle.notice.is_some(), "says that nothing runs");
    }

    #[test]
    fn x_stops_an_agent_once_confirmed_and_starts_a_stopped_one_at_once() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![
                not_ready_agent("idle", RunState::Stopped, agent::Condition::REASON_STOPPED),
                ready_agent("worker"),
            ],
            Vec::new(),
        );

        app.select_index(1);
        assert_eq!(app.hints(), &AGENT_HINTS);
        assert_eq!(app.on_key(key(KeyCode::Char('x'))), Action::None);
        assert!(matches!(&app.modal, Some(Modal::ConfirmStop { agent }) if agent == "worker"));
        assert_eq!(app.hints(), &CONFIRM_HINTS);
        assert_eq!(app.on_key(key(KeyCode::Char('n'))), Action::None, "declined");
        assert!(app.modal.is_none());
        app.on_key(key(KeyCode::Char('x')));
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Action::SetRunState {
                agent: "worker".into(),
                state: RunState::Stopped,
            }
        );

        app.select_index(0);
        assert_eq!(app.hints(), &STOPPED_AGENT_HINTS);
        assert_eq!(
            app.on_key(key(KeyCode::Char('x'))),
            Action::SetRunState {
                agent: "idle".into(),
                state: RunState::Running,
            },
            "a start interrupts nothing, so it is not confirmed"
        );
        assert_eq!(
            app.on_key(key(KeyCode::Char('e'))),
            Action::None,
            "nothing runs in a stopped agent"
        );
        app.on_key(key(KeyCode::Char('n')));
        assert!(app.modal.is_none(), "no session is created in a stopped agent");
    }

    #[test]
    fn x_does_not_start_an_agent_whose_stop_is_not_recorded_yet() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![{
                let mut agent = ready_agent("worker");
                agent.spec.run_state = Some(RunState::Stopped);
                agent
            }],
            Vec::new(),
        );
        app.select_index(0);
        assert_eq!(app.hints(), &STOPPING_AGENT_HINTS);
        assert_eq!(
            app.on_key(key(KeyCode::Char('x'))),
            Action::None,
            "starting would cancel the stop"
        );
        assert!(app.modal.is_none());
    }

    #[test]
    fn a_stopped_agents_session_turns_are_not_read() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![not_ready_agent(
                "idle",
                RunState::Stopped,
                agent::Condition::REASON_STOPPED,
            )],
            vec![session("idle", "s1", "idle")],
        );
        app.side_panel = true;
        app.select_index(1);
        assert_eq!(app.transcript_request(), None, "its turns live in the stopped guest");
        assert!(app.transcript.as_ref().is_some_and(|transcript| transcript.stopped));
    }

    #[test]
    fn a_stopped_agents_session_offers_only_what_works_without_its_sandbox() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![not_ready_agent(
                "idle",
                RunState::Stopped,
                agent::Condition::REASON_STOPPED,
            )],
            vec![session("idle", "s1", "idle")],
        );
        app.select_index(1);
        assert_eq!(app.hints(), &STOPPED_SESSION_HINTS);
        for code in [
            KeyCode::Enter,
            KeyCode::Char('p'),
            KeyCode::Char('n'),
            KeyCode::Char('o'),
        ] {
            assert_eq!(app.on_key(key(code)), Action::None, "{code:?}");
            assert!(app.modal.is_none(), "{code:?} opens nothing");
        }
        assert!(matches!(
            app.on_key(key(KeyCode::Char('a'))),
            Action::SetArchived { archived: true, .. }
        ));
    }

    #[test]
    fn time_in_state_is_readys_for_failures_and_the_passs_while_provisioning() {
        let entered = OffsetDateTime::now_utc() - time::Duration::minutes(5);
        let mut retrying = provisioning_agent("retrying", Some(FailureKind::Transient));
        retrying.status.conditions[0].last_transition_time = Some(entered);
        let mut updating = provisioning_agent("updating", None);
        updating.status.conditions[0].last_transition_time = Some(entered);
        let mut app = App::new();
        app.apply_snapshot(vec![retrying, updating], Vec::new());
        let since = app
            .render_rows()
            .into_iter()
            .map(|row| (row.name, row.since))
            .collect::<Vec<_>>();
        assert_eq!(
            since,
            [("retrying".into(), "5m".into()), ("updating".into(), "0s".into())],
            "a retry keeps the time the agent started failing, and a pass shows its own"
        );
    }

    #[test]
    fn a_session_needing_input_draws_attention_to_itself_and_its_agent() {
        let mut app = App::new();
        app.apply_snapshot(
            vec![ready_agent("fleet")],
            vec![
                session("fleet", "s0", "waitingForInput"),
                session("fleet", "s1", "working"),
            ],
        );
        let attention = app.render_rows().iter().map(|row| row.attention).collect::<Vec<_>>();
        assert_eq!(attention, [true, true, false]);
    }

    #[test]
    fn forward_form_mirrors_an_empty_local_port_and_creates_on_enter() {
        let mut app = populated();
        assert_eq!(app.on_key(key(KeyCode::Char('f'))), Action::None);
        assert!(matches!(app.modal, Some(Modal::PortForward { .. })));
        app.on_key(key(KeyCode::Char('8')));
        app.on_key(key(KeyCode::Char('0')));
        let action = app.on_key(key(KeyCode::Enter));
        assert_eq!(
            action,
            Action::CreateForward {
                agent: "builder".into(),
                spec: ForwardSpec {
                    address: std::net::IpAddr::from([127, 0, 0, 1]),
                    local_port: 80,
                    guest_port: 80,
                },
                replace: None,
            }
        );
        assert!(app.modal.is_none());
    }

    #[test]
    fn forward_form_cycles_fields_and_reports_invalid_input() {
        let mut app = populated();
        app.on_key(key(KeyCode::Char('f')));
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(
            app.modal,
            Some(Modal::PortForward(ForwardForm { error: Some(_), .. }))
        ));
        app.on_key(key(KeyCode::Tab));
        let Some(Modal::PortForward(form)) = &app.modal else {
            panic!("expected the PortForward modal");
        };
        assert_eq!(form.field, ForwardField::Address);
        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Char('9')));
        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Char('8')));
        app.on_key(key(KeyCode::Char('0')));
        let action = app.on_key(key(KeyCode::Enter));
        assert_eq!(
            action,
            Action::CreateForward {
                agent: "builder".into(),
                spec: ForwardSpec {
                    address: std::net::IpAddr::from([127, 0, 0, 1]),
                    local_port: 9,
                    guest_port: 80,
                },
                replace: None,
            }
        );
    }

    #[test]
    fn forwards_view_lists_deletes_and_edits_like_k9s() {
        let mut app = populated();
        app.set_forwards(vec![ForwardEntry {
            id: 7,
            agent: "worker".into(),
            local: "127.0.0.1:9090".into(),
            guest_port: 80,
            status: None,
            finished: false,
        }]);
        app.on_key(key(KeyCode::Char('F')));
        assert_eq!(app.view, View::Forwards);
        assert_eq!(
            app.on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Action::DeleteForward { id: 7 }
        );
        app.on_key(key(KeyCode::Char('e')));
        let Some(Modal::PortForward(form)) = &app.modal else {
            panic!("expected the PortForward modal");
        };
        assert_eq!(form.replace, Some(7));
        assert_eq!(form.local, "9090");
        assert_eq!(form.guest, "80");
        app.on_key(key(KeyCode::Esc));
        assert!(app.modal.is_none());
        app.on_key(key(KeyCode::Char('q')));
        assert_eq!(app.view, View::Tree);
    }

    #[test]
    fn error_screen_keys_win_over_an_open_forwards_view() {
        let mut app = populated();
        app.on_key(key(KeyCode::Char('F')));
        app.error = Some("control plane unreachable".into());
        assert_eq!(app.on_key(key(KeyCode::Char('q'))), Action::Quit);
        assert_eq!(app.on_key(key(KeyCode::Esc)), Action::None);
        assert!(app.error.is_none());
        assert_eq!(app.view, View::Forwards, "dismissing the error returns to the forwards");
        app.on_key(key(KeyCode::Char('q')));
        assert_eq!(app.view, View::Tree);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn low_loopback_ports_get_the_wildcard_bind_hint() {
        let spec = ForwardSpec {
            address: std::net::IpAddr::from([127, 0, 0, 1]),
            local_port: 80,
            guest_port: 80,
        };
        let form = ForwardForm::rejected(
            "worker".into(),
            &spec,
            None,
            "bind: Permission denied (os error 13)".into(),
        );
        let error = form.error.expect("rejected form should keep its error");
        assert!(error.contains("macOS allows ports below 1024 only on 0.0.0.0"));

        let wildcard = ForwardSpec {
            address: std::net::IpAddr::from([0, 0, 0, 0]),
            ..spec
        };
        let form = ForwardForm::rejected("worker".into(), &wildcard, None, "Permission denied".into());
        assert_eq!(form.error.as_deref(), Some("Permission denied"));
    }

    #[test]
    fn agent_badges_list_forward_mappings() {
        let mut app = populated();
        app.set_forwards(vec![
            ForwardEntry {
                id: 1,
                agent: "worker".into(),
                local: "127.0.0.1:9090".into(),
                guest_port: 80,
                status: None,
                finished: false,
            },
            ForwardEntry {
                id: 2,
                agent: "worker".into(),
                local: "0.0.0.0:80".into(),
                guest_port: 80,
                status: None,
                finished: false,
            },
        ]);
        let views = app.render_rows();
        assert!(!views[0].detail.contains("ports:"));
        assert!(views[2].detail.contains("ports: 9090:80 0.0.0.0:80:80"));
    }

    #[test]
    fn a_created_agents_provisioning_is_followed_until_its_detail_closes() {
        let mut app = populated();
        app.agent_applied(agent("analyst"));
        assert_eq!(app.followed_agent(), Some("analyst"));

        app.provisioning_followed("worker", vec!["stale".into()]);
        app.provisioning_followed("analyst", vec!["Ready:      True".into()]);
        assert_eq!(
            app.detail.as_ref().map(|detail| detail.lines.clone()),
            Some(vec!["Ready:      True".into()])
        );

        app.on_key(key(KeyCode::Char('q')));
        assert_eq!(app.followed_agent(), None);
        app.select_index(1);
        app.on_key(key(KeyCode::Char('p')));
        assert_eq!(app.followed_agent(), Some("builder"), "p follows the selected agent");
    }

    #[test]
    fn a_prompt_is_sent_in_place_and_a_failure_brings_its_input_back() {
        let mut app = populated();
        app.select_index(1);
        app.on_key(key(KeyCode::Char('p')));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Action::None,
            "an empty prompt is not sent"
        );
        assert!(matches!(&app.modal, Some(Modal::Prompt(form)) if form.error.is_some()));
        type_text(&mut app, "go on");
        let Action::Prompt(form) = app.on_key(key(KeyCode::Enter)) else {
            panic!("expected the prompt to be sent");
        };
        assert_eq!(
            (form.agent.as_str(), form.session.as_str(), form.input.as_str()),
            ("builder", "b1", "go on")
        );
        assert!(app.modal.is_none());

        app.prompt_failed(form, "session is not running".into());
        assert!(matches!(
            &app.modal,
            Some(Modal::Prompt(form)) if form.input == "go on" && form.error.as_deref() == Some("session is not running")
        ));
    }

    #[test]
    fn turns_load_for_the_selected_session_and_again_when_it_finishes_a_turn() {
        let mut app = populated();
        app.select_index(1);
        assert_eq!(
            app.transcript_request(),
            None,
            "no turns load while the panel is hidden"
        );
        app.side_panel = true;
        app.select_index(0);
        assert_eq!(app.transcript_request(), None, "an agent row has no turns");
        app.select_index(1);
        let target = app.transcript_request().expect("the selected session's turns");
        assert_eq!(app.transcript_request(), None, "one request at a time");
        app.select_index(3);
        assert_eq!(
            app.transcript_request(),
            None,
            "another session waits for the load in flight"
        );
        app.select_index(1);
        assert_eq!(app.transcript_request(), None, "coming back waits for the same load");
        app.transcript_loaded(&target.0, &target.1, Ok(Vec::new()));
        assert_eq!(app.transcript_request(), None, "nothing changed");

        let mut sessions = app.sessions.clone();
        sessions[0].status.reported.activity.turns += 1;
        let agents = app.agents.clone();
        app.apply_snapshot(agents, sessions);
        assert_eq!(app.transcript_request(), Some(target));

        app.select_index(0);
        assert_eq!(app.transcript_request(), None);
        assert!(app.transcript.is_none());
    }

    #[test]
    fn describe_opens_a_detail_view_that_scrolls_and_closes() {
        let mut app = populated();
        app.on_key(key(KeyCode::Char('s')));
        let detail = app.detail.as_ref().expect("agent detail");
        assert_eq!(detail.title, "agent/builder");
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.detail.as_ref().expect("agent detail").scroll, 1);
        app.on_key(key(KeyCode::Char('q')));
        assert!(app.detail.is_none());
        app.select_index(1);
        app.on_key(key(KeyCode::Char('s')));
        assert_eq!(app.detail.as_ref().expect("session detail").title, "session/builder/b1");
    }

    #[test]
    fn yaml_views_render_the_full_resource() {
        let mut app = populated();
        app.on_key(key(KeyCode::Char('y')));
        let detail = app.detail.as_ref().expect("agent yaml");
        assert_eq!(detail.title, "agent/builder yaml");
        assert!(detail.lines.iter().any(|line| line == "kind: Agent"));
        assert!(detail.lines.iter().any(|line| line.contains("apiVersion:")));
        assert!(detail.lines.iter().any(|line| line.contains("harnesses:")));
        app.on_key(key(KeyCode::Char('q')));
        app.select_index(1);
        app.on_key(key(KeyCode::Char('y')));
        let detail = app.detail.as_ref().expect("session yaml");
        assert_eq!(detail.title, "session/builder/b1 yaml");
        assert!(detail.lines.iter().any(|line| line.contains("harness: claudeCode")));
        assert!(detail.lines.iter().any(|line| line.contains("name: b1")));
    }

    fn ssh_app(setup: SshSetup) -> App {
        let mut worker = ready_agent("worker");
        worker.spec.access = vec![agent::AccessSpec::Ssh {}];
        let mut app = App::new();
        app.ssh_setup = setup;
        app.ssh_include = Some(agent::ssh::UserInclude {
            user_config: "/tmp/user/.ssh/config".into(),
            line: "Include ~/.agent/ssh/config".into(),
            earlier: Vec::new(),
        });
        app.apply_snapshot(vec![worker], vec![session("worker", "main", "working")]);
        app
    }

    #[test]
    fn o_opens_the_menu_of_the_selected_agent_or_of_a_sessions_agent() {
        let mut app = ssh_app(SshSetup::Installed);
        app.selection = Some(TreeRowId::Agent("worker".into()));
        assert_eq!(app.on_key(key(KeyCode::Char('o'))), Action::None);
        assert!(matches!(&app.modal, Some(Modal::Open(menu)) if menu.agent == "worker"));
        assert_eq!(app.hints(), &OPEN_HINTS);

        app.modal = None;
        app.selection = Some(TreeRowId::Session {
            agent: "worker".into(),
            session: SessionName::new("main").expect("name"),
        });
        app.on_key(key(KeyCode::Char('o')));
        assert!(matches!(&app.modal, Some(Modal::Open(menu)) if menu.agent == "worker"));
        assert_eq!(app.on_key(key(KeyCode::Esc)), Action::None);
        assert!(app.modal.is_none());
    }

    #[test]
    fn choosing_an_item_opens_it_in_the_agent() {
        let mut app = ssh_app(SshSetup::Installed);
        app.selection = Some(TreeRowId::Agent("worker".into()));
        app.on_key(key(KeyCode::Char('o')));
        assert_eq!(
            app.on_key(key(KeyCode::Char('c'))),
            Action::Open {
                agent: "worker".into(),
                target: OpenTarget::Editor(agent::launch::Editor::VsCode),
            }
        );
        app.on_key(key(KeyCode::Char('o')));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Action::Open {
                agent: "worker".into(),
                target: OpenTarget::Shell,
            },
            "the shell is selected first"
        );
    }

    #[test]
    fn an_editor_asks_for_the_missing_ssh_setup_and_then_opens() {
        let mut app = ssh_app(SshSetup::Missing);
        app.selection = Some(TreeRowId::Agent("worker".into()));
        app.on_key(key(KeyCode::Char('o')));
        assert_eq!(app.on_key(key(KeyCode::Char('c'))), Action::None);
        let editor = OpenTarget::Editor(agent::launch::Editor::VsCode);
        assert!(matches!(&app.modal, Some(Modal::ConfirmSshSetup { then: Some(target), .. }) if *target == editor));
        assert_eq!(app.hints(), &CONFIRM_SSH_SETUP_THEN_HINTS);
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Action::None,
            "y never writes the file"
        );

        // Declining returns to the menu, which still offers the setup.
        assert_eq!(app.on_key(key(KeyCode::Esc)), Action::None);
        assert!(matches!(&app.modal, Some(Modal::Open(menu))
            if menu.items.iter().any(|item| item.entry == MenuEntry::SetUpSsh)));

        app.on_key(key(KeyCode::Char('c')));
        let then = Some(("worker".to_owned(), editor));
        let Action::SetUpSsh { include, then: next } = app.on_key(key(KeyCode::Enter)) else {
            panic!("expected SetUpSsh");
        };
        assert_eq!(include.line, "Include ~/.agent/ssh/config");
        assert_eq!(next, then);
        assert_eq!(
            app.ssh_set_up(Ok(include.user_config), next, Instant::now()),
            Some(Action::Open {
                agent: "worker".into(),
                target: editor,
            })
        );
        assert_eq!(app.ssh_setup, SshSetup::Installed);
        assert_eq!(
            app.notice.as_ref().map(|(text, _)| text.as_str()),
            Some("SSH set up in /tmp/user/.ssh/config")
        );

        // Once set up, the editor opens directly.
        app.on_key(key(KeyCode::Char('o')));
        assert!(matches!(app.on_key(key(KeyCode::Char('c'))), Action::Open { .. }));
    }

    #[test]
    fn setting_up_ssh_from_its_own_entry_opens_nothing_after() {
        let mut app = ssh_app(SshSetup::Missing);
        app.selection = Some(TreeRowId::Agent("worker".into()));
        app.on_key(key(KeyCode::Char('o')));
        let Some(Modal::Open(menu)) = &app.modal else {
            panic!("expected the open menu");
        };
        let setup = menu
            .items
            .iter()
            .position(|item| item.entry == MenuEntry::SetUpSsh)
            .expect("setup entry");
        app.on_mouse(MouseAction::ChooseOpen(setup));
        assert!(matches!(app.modal, Some(Modal::ConfirmSshSetup { then: None, .. })));
        assert_eq!(app.hints(), &CONFIRM_SSH_SETUP_HINTS);
        assert_eq!(
            app.on_key(key(KeyCode::Char('o'))),
            Action::None,
            "nothing waits to open"
        );
        assert!(matches!(app.modal, Some(Modal::ConfirmSshSetup { then: None, .. })));
        let Action::SetUpSsh { include, then } = app.on_key(key(KeyCode::Enter)) else {
            panic!("expected SetUpSsh");
        };
        assert_eq!(then, None);
        assert_eq!(app.ssh_set_up(Ok(include.user_config), then, Instant::now()), None);
    }

    #[test]
    fn what_waits_on_the_ssh_setup_opens_without_it_on_request() {
        let mut app = ssh_app(SshSetup::Missing);
        app.selection = Some(TreeRowId::Agent("worker".into()));
        app.on_key(key(KeyCode::Char('o')));
        app.on_key(key(KeyCode::Char('y')));
        assert!(matches!(app.modal, Some(Modal::ConfirmSshSetup { .. })));
        assert_eq!(
            app.on_key(key(KeyCode::Char('o'))),
            Action::Open {
                agent: "worker".into(),
                target: OpenTarget::CopyAlias,
            }
        );
        assert!(app.modal.is_none());
        assert_eq!(app.ssh_setup, SshSetup::Missing, "nothing was written");
    }

    #[test]
    fn the_ssh_setup_is_checked_with_an_agent_openssh_knows_and_again_on_each_menu() {
        let mut app = App::new();
        app.apply_snapshot(vec![ready_agent("builder")], Vec::new());
        assert_eq!(app.ssh_check_request(), None, "no agent has an alias to resolve");

        let mut app = ssh_app(SshSetup::Unknown);
        let mut other = ready_agent("alpha");
        other.spec.access = vec![agent::AccessSpec::Ssh {}];
        let worker = app.agents[0].clone();
        app.apply_snapshot(vec![other, worker], Vec::new());
        assert_eq!(app.ssh_check_request().as_deref(), Some("alpha"));
        assert_eq!(app.ssh_check_request(), None, "one check at a time");
        app.ssh_checked("alpha", SshSetup::Missing);
        assert_eq!(app.ssh_setup, SshSetup::Missing);
        assert_eq!(app.ssh_check_request(), None, "checked until a menu opens");

        app.selection = Some(TreeRowId::Agent("worker".into()));
        app.on_key(key(KeyCode::Char('o')));
        assert_eq!(
            app.ssh_check_request().as_deref(),
            Some("worker"),
            "the menu's agent first"
        );
    }

    #[test]
    fn a_finished_ssh_check_updates_the_open_menu_and_keeps_its_selection() {
        let mut app = ssh_app(SshSetup::Unknown);
        app.selection = Some(TreeRowId::Agent("worker".into()));
        app.on_key(key(KeyCode::Char('o')));
        app.on_key(key(KeyCode::Down));
        let setup_offered = |app: &App| {
            matches!(&app.modal, Some(Modal::Open(menu))
                if menu.items.iter().any(|item| item.entry == MenuEntry::SetUpSsh))
        };
        assert!(!setup_offered(&app));

        assert_eq!(app.ssh_check_request().as_deref(), Some("worker"));
        app.ssh_checked("worker", SshSetup::Missing);
        assert!(setup_offered(&app));
        let Some(Modal::Open(menu)) = &app.modal else {
            panic!("expected the open menu");
        };
        assert_eq!(
            menu.chosen(),
            Some(MenuEntry::Open(OpenTarget::Editor(agent::launch::Editor::VsCode)))
        );

        app.ssh_checked("worker", SshSetup::Installed);
        assert!(!setup_offered(&app));
    }

    #[test]
    fn clicking_an_unavailable_item_keeps_the_menu_open() {
        let mut app = ssh_app(SshSetup::Installed);
        app.selection = Some(TreeRowId::Agent("worker".into()));
        app.on_key(key(KeyCode::Char('o')));
        let Some(Modal::Open(menu)) = &app.modal else {
            panic!("expected the open menu");
        };
        let zed = menu
            .items
            .iter()
            .position(|item| item.unavailable.is_some())
            .expect("Zed has no launcher in tests");
        assert_eq!(app.on_mouse(MouseAction::ChooseOpen(zed)), Action::None);
        assert!(matches!(app.modal, Some(Modal::Open(_))));
    }

    #[test]
    fn a_failed_ssh_setup_is_reported_and_opens_nothing() {
        let mut app = ssh_app(SshSetup::Missing);
        let then = Some(("worker".to_owned(), OpenTarget::CopyAlias));

        assert_eq!(
            app.ssh_set_up(Err("read-only file system".into()), then, Instant::now()),
            None
        );
        assert_eq!(app.error.as_deref(), Some("read-only file system"));
        assert_eq!(app.ssh_setup, SshSetup::Missing);
    }

    #[test]
    fn one_open_waits_per_agent_and_target_and_ends_in_a_notice_or_an_error() {
        let mut app = ssh_app(SshSetup::Installed);
        let now = Instant::now();
        let vs_code = OpenTarget::Editor(agent::launch::Editor::VsCode);
        assert!(app.start_opening("worker", vs_code, now));
        assert!(
            !app.start_opening("worker", vs_code, now),
            "a repeat waits for the first"
        );
        assert_eq!(
            app.notice.as_ref().map(|(text, _)| text.as_str()),
            Some("already opening VS Code on worker")
        );
        assert!(app.start_opening("worker", OpenTarget::Editor(agent::launch::Editor::Zed), now));

        app.opened(
            Some(("worker".into(), vs_code)),
            Ok("opening VS Code on worker".into()),
            now,
        );
        assert_eq!(
            app.notice.as_ref().map(|(text, _)| text.as_str()),
            Some("opening VS Code on worker")
        );
        app.opened(
            Some(("worker".into(), OpenTarget::Editor(agent::launch::Editor::Zed))),
            Err("zed failed".into()),
            now,
        );
        assert_eq!(app.error.as_deref(), Some("zed failed"));
        assert_eq!(app.opening, []);
    }

    fn desktop_forward(id: u64, agent: &str, guest_port: u16) -> ForwardEntry {
        ForwardEntry {
            id,
            agent: agent.into(),
            local: format!("127.0.0.1:{}", 50000 + id),
            guest_port,
            status: None,
            finished: false,
        }
    }

    #[test]
    fn quitting_asks_first_while_forwards_would_close() {
        let mut app = ssh_app(SshSetup::Installed);
        assert_eq!(app.on_key(key(KeyCode::Char('q'))), Action::Quit, "nothing to lose");

        app.set_forwards(vec![desktop_forward(1, "worker", 6080)]);
        assert_eq!(app.on_key(key(KeyCode::Char('q'))), Action::None);
        assert!(matches!(app.modal, Some(Modal::ConfirmQuit)));
        assert_eq!(app.hints(), &CONFIRM_HINTS);
        assert_eq!(app.on_key(key(KeyCode::Char('n'))), Action::None);
        assert!(app.modal.is_none(), "n stays");
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.on_key(key(KeyCode::Char('y'))), Action::Quit);
    }

    #[test]
    fn o_opens_the_selected_forward() {
        let mut app = ssh_app(SshSetup::Installed);
        app.set_forwards(vec![
            desktop_forward(1, "worker", 6080),
            desktop_forward(2, "worker", agent::vnc::GUEST_PORT),
        ]);
        app.view = View::Forwards;
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(
            app.on_key(key(KeyCode::Char('o'))),
            Action::OpenUrl(app.forwards[1].url())
        );
    }

    #[test]
    fn labeled_forwards_name_themselves_and_only_a_running_one_opens_from_the_panel() {
        let mut app = ssh_app(SshSetup::Installed);
        let mut desktop = ready_agent("desk");
        desktop.spec.access = vec![agent::AccessSpec::Ssh {}, agent::AccessSpec::Vnc {}];
        let mut agents = std::mem::take(&mut app.agents);
        agents.push(desktop);
        let sessions = std::mem::take(&mut app.sessions);
        app.apply_snapshot(agents, sessions);
        let url = desktop_forward(1, "desk", 6080).url();
        app.set_forwards(vec![desktop_forward(1, "desk", 6080)]);

        let desk = app
            .render_rows()
            .into_iter()
            .find(|row| row.name == "desk")
            .expect("desk row");
        assert!(desk.detail.contains("desktop 50001:6080"), "{}", desk.detail);
        assert!(app.agent_panel_lines("desk").iter().any(|line| line.contains(&url)));

        let mut stopped = desktop_forward(1, "desk", 6080);
        stopped.finished = true;
        app.set_forwards(vec![stopped]);
        assert!(
            !app.agent_panel_lines("desk").iter().any(|line| line.contains(&url)),
            "a stopped forward's address no longer opens anything"
        );
    }
}
