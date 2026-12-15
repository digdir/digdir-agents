use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _};

/// Control API version, independent of the JSON-RPC envelope.
pub const PROTOCOL_VERSION: &str = "v8";
pub(crate) const JSON_RPC_VERSION: &str = "2.0";

pub(crate) const METHOD_APPLY: &str = "agents.v1.apply";
pub(crate) const METHOD_RUN: &str = "agents.v1.run";
pub(crate) const METHOD_EXPOSED_FILES: &str = "agents.v1.exposedFiles";
pub(crate) const METHOD_DEFINITIONS: &str = "definitions.v1.list";
pub(crate) const METHOD_HEALTH: &str = "control.v1.health";
pub(crate) const METHOD_SHUTDOWN: &str = "control.v1.shutdown";
pub(crate) const METHOD_GET: &str = "agents.v1.get";
pub(crate) const METHOD_LIST: &str = "agents.v1.list";
pub(crate) const METHOD_PROGRESS: &str = "agents.v1.progress";
pub(crate) const METHOD_RESOURCES_WATCH: &str = "resources.v1.watch";
pub(crate) const METHOD_RESOLVE_DIRECTORY: &str = "agents.v1.resolveDirectory";
pub(crate) const METHOD_EXECUTION_ENSURE: &str = "agents.v1.ensureExecution";
pub(crate) const METHOD_DELETE: &str = "agents.v1.delete";
pub(crate) const METHOD_STOP: &str = "agents.v1.stop";
pub(crate) const METHOD_STOP_NOW: &str = "agents.v1.stopNow";
pub(crate) const METHOD_RESTART: &str = "agents.v1.restart";
pub(crate) const METHOD_START: &str = "agents.v1.start";
pub(crate) const METHOD_CONVERGE: &str = "agents.v1.converge";
pub(crate) const METHOD_SSH_ACCESS: &str = "agents.v1.sshAccess";
pub(crate) const METHOD_VNC_ACCESS: &str = "agents.v1.vncAccess";
pub(crate) const METHOD_AUTH_LOGIN: &str = "authentication.v1.login";
pub(crate) const METHOD_AUTH_LOGOUT: &str = "authentication.v1.logout";
pub(crate) const METHOD_AUTH_LOGINS: &str = "authentication.v1.logins";
pub(crate) const METHOD_AUTH_SIGN_IN_AGENT: &str = "authentication.v1.signInAgent";
pub(crate) const METHOD_AUTH_SIGN_IN: &str = "authentication.v1.signIn";
pub(crate) const METHOD_AUTH_DEVICE_SIGN_IN: &str = "authentication.v1.deviceSignIn";
pub(crate) const METHOD_ACCOUNT_LOGIN: &str = "accounts.v1.login";
pub(crate) const METHOD_ACCOUNT_LOGOUT: &str = "accounts.v1.logout";
pub(crate) const METHOD_ACCOUNT_LIST: &str = "accounts.v1.list";
pub(crate) const METHOD_SECRET_SET: &str = "secrets.v1.set";
pub(crate) const METHOD_SECRET_LIST: &str = "secrets.v1.list";
pub(crate) const METHOD_SECRET_REMOVE: &str = "secrets.v1.remove";
pub(crate) const METHOD_SESSION_ENSURE: &str = "sessions.v1.ensure";
pub(crate) const METHOD_SESSION_GET: &str = "sessions.v1.get";
pub(crate) const METHOD_SESSION_LIST: &str = "sessions.v1.list";
pub(crate) const METHOD_SESSION_PROMPT: &str = "sessions.v1.prompt";
pub(crate) const METHOD_SESSION_TURNS: &str = "sessions.v1.turns";
pub(crate) const METHOD_SESSION_DELETE: &str = "sessions.v1.delete";
pub(crate) const METHOD_SESSION_ARCHIVE: &str = "sessions.v1.archive";
pub(crate) const METHOD_SESSION_UNARCHIVE: &str = "sessions.v1.unarchive";
pub(crate) const METHOD_SESSION_ATTACH: &str = "sessions.v1.attach";
pub(crate) const METHOD_AGENT_TERMINAL: &str = "agents.v1.terminal";
pub(crate) const METHOD_AGENT_EXEC: &str = "agents.v1.exec";
pub(crate) const METHOD_AGENT_DIAL: &str = "agents.v1.dial";
pub(crate) const METHOD_VOLUME_APPLY: &str = "volumes.v1.apply";
pub(crate) const METHOD_VOLUME_GET: &str = "volumes.v1.get";
pub(crate) const METHOD_VOLUME_LIST: &str = "volumes.v1.list";
pub(crate) const METHOD_VOLUME_MANIFESTS: &str = "volumes.v1.manifests";
pub(crate) const METHOD_VOLUME_DELETE: &str = "volumes.v1.delete";

pub(crate) const CODE_PARSE_ERROR: i32 = -32700;
pub(crate) const CODE_INVALID_REQUEST: i32 = -32600;
pub(crate) const CODE_METHOD_NOT_FOUND: i32 = -32601;
pub(crate) const CODE_INVALID_PARAMS: i32 = -32602;
pub(crate) const CODE_INTERNAL: i32 = -32603;
pub(crate) const CODE_NOT_FOUND: i32 = -32004;
pub(crate) const CODE_IMMUTABLE: i32 = -32009;
pub(crate) const CODE_UPDATING: i32 = -32010;
/// The agent would be able to read files that may hold real keys; `data` lists them.
pub(crate) const CODE_EXPOSED_FILES: i32 = -32011;
pub(crate) const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
// Turns can contain most of the text in a 64 MiB transcript read.
pub(crate) const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

pub(crate) enum ReadMessage {
    EndOfStream,
    Complete(Vec<u8>),
    TooLarge,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
    pub id: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Response {
    pub jsonrpc: String,
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ResponseError>,
}

/// JSON-RPC error returned by the local control plane.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, thiserror::Error)]
#[error("{message}")]
pub struct ResponseError {
    /// Stable JSON-RPC or application error code.
    pub code: i32,
    /// Human-readable error message.
    pub message: String,
    /// What the error is about, for the codes that carry it. Boxed, as most errors carry nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Box<serde_json::Value>>,
}

impl ResponseError {
    /// Returns whether the daemon rejected the request's desired state or parameters.
    #[must_use]
    pub const fn is_invalid_params(&self) -> bool {
        self.code == CODE_INVALID_PARAMS
    }

    /// Returns whether the addressed resource does not exist.
    #[must_use]
    pub const fn is_not_found(&self) -> bool {
        self.code == CODE_NOT_FOUND
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NameParams {
    pub name: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct StartParams {
    pub name: String,
    /// Starts a stopped agent also while the host disk is low.
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_low_disk: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RestartParams {
    pub name: String,
    /// Ends the sandbox at once instead of letting its guest shut down.
    #[serde(default, skip_serializing_if = "is_false")]
    pub now: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExecutionEnsureParams {
    pub name: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub follow: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResourcesWatchParams {
    /// Revision of the previous reply; absent requests the current state now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<crate::resources::Revision>,
    /// Whether the reply also holds ephemeral agents and their sessions, which belong to the
    /// client that ran them, and a listing leaves out otherwise.
    #[serde(default, rename = "includeEphemeral", skip_serializing_if = "is_false")]
    pub include_ephemeral: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProgressParams {
    pub name: String,
    /// Revision of the previous reply; absent requests the current state now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<crate::resources::Revision>,
    /// Output the caller already has, so the reply carries only later lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<crate::progress::OutputPosition>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionParams {
    pub agent: String,
    pub name: crate::sessions::SessionName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<crate::Harness>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionEnsureParams {
    pub agent: String,
    pub name: crate::sessions::SessionName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<crate::Harness>,
    /// Provider-owned model and effort level; validated, otherwise opaque to the daemon.
    #[serde(default, skip_serializing_if = "crate::ModelSelection::is_empty")]
    pub model_selection: crate::ModelSelection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub follow: bool,
}

/// A terminal's size in a request, checked by [`Self::size`], so a zero is refused before anything starts.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TerminalSizeParams {
    pub rows: u16,
    pub columns: u16,
}

impl TerminalSizeParams {
    pub(crate) const fn size(self) -> Result<sandbox::terminal::TerminalSize, sandbox::terminal::InvalidTerminalSize> {
        sandbox::terminal::TerminalSize::new(self.rows, self.columns)
    }
}

impl From<sandbox::terminal::TerminalSize> for TerminalSizeParams {
    fn from(size: sandbox::terminal::TerminalSize) -> Self {
        Self {
            rows: size.rows(),
            columns: size.columns(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionAttachParams {
    pub agent: String,
    pub name: crate::sessions::SessionName,
    pub size: TerminalSizeParams,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct AgentTerminalParams {
    pub name: String,
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub environment: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<String>,
    pub size: TerminalSizeParams,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentExecParams {
    pub name: String,
    pub command: Vec<String>,
    /// Whether the command reads standard input from the client, rather than reading none.
    #[serde(default)]
    pub input: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentDialParams {
    pub name: String,
    pub target: DialTarget,
    /// The sandbox the agent must still run in, so a connection never reaches another agent of the same name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<::sandbox::SandboxId>,
}

/// What a dial connects to in the guest.
///
/// More kinds may come, such as a Unix socket in the guest, so a `match` on it needs an arm for the rest. On the wire it
/// is named by its one key, such as `{"tcp":{"port":22}}`, so that a kind added later needs no new protocol version.
/// `agentctl/docs/streams-through-agentd.md` says why.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
#[non_exhaustive]
pub enum DialTarget {
    /// A TCP port on the guest's loopback interface.
    Tcp { port: u16 },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionPromptParams {
    pub agent: String,
    pub name: crate::sessions::SessionName,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub wait: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<std::time::Duration>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionTurnsParams {
    pub agent: String,
    pub name: crate::sessions::SessionName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<usize>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DirectoryParams {
    pub directory: std::path::PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<crate::AgentVariantName>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionListParams {
    #[serde(default)]
    pub agent: Option<String>,
    /// Whether a listing of every agent's sessions also holds those of ephemeral agents.
    #[serde(default, rename = "includeEphemeral", skip_serializing_if = "is_false")]
    pub include_ephemeral: bool,
}

/// Parameters of `agents.v1.exposedFiles`.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExposedFilesParams {
    /// The folders an agent would be given, as a run gives them.
    pub binds: Vec<crate::control_plane::BindSource>,
}

/// Parameters of `definitions.v1.list`.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DefinitionListParams {
    /// The absolute folder whose definitions on disk are listed with the others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<std::path::PathBuf>,
    /// How much to tell about each definition on disk.
    #[serde(default, skip_serializing_if = "crate::definitions::Detail::is_choosing")]
    pub detail: crate::definitions::Detail,
}

/// Parameters of `volumes.v1.manifests`.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManifestListParams {
    /// The absolute folder whose manifests on disk are listed with the others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<std::path::PathBuf>,
}

/// Parameters of `agents.v1.list`.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentListParams {
    /// Whether the list also holds ephemeral agents, which belong to the client that ran them.
    #[serde(default, rename = "includeEphemeral", skip_serializing_if = "is_false")]
    pub include_ephemeral: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SignInAgentParams {
    /// The internal definition the sign-in runs in.
    pub definition: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SignInParams {
    /// The agent the sign-in runs in, which the client ran with [`METHOD_AUTH_SIGN_IN_AGENT`].
    pub agent: String,
    pub keep: crate::sign_in::Keep,
    pub size: TerminalSizeParams,
}

/// A sign-in to a GitHub App with its device flow, which agentd runs itself, so it takes no agent.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct DeviceSignInParams {
    /// The GitHub login to keep the token as.
    pub login: String,
    /// The GitHub user the token must act as. Without one, the person confirms whom it acts as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// The app's client ID, such as `Iv23li...`.
    pub client_id: String,
    pub size: TerminalSizeParams,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LoginParams {
    pub harness: crate::harness::Harness,
    #[serde(default)]
    pub login: crate::harness::LoginName,
    pub credential: String,
    /// The credential was supplied by the caller rather than minted by the host login flow.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub imported: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LogoutParams {
    pub harness: crate::harness::Harness,
    pub login: crate::harness::LoginName,
}

/// Whether a logout found the login to forget.
#[derive(Deserialize, Serialize)]
pub(crate) struct LogoutResult {
    pub forgotten: bool,
}

/// A credential to check and keep as the login `login` for an account of its type. Deliberately
/// not `Debug`: it holds the credential.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountLoginParams {
    #[serde(rename = "type")]
    pub account_type: crate::accounts::AccountType,
    pub login: String,
    pub credential: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountParams {
    #[serde(rename = "type")]
    pub account_type: crate::accounts::AccountType,
    pub login: String,
}

/// What `accounts.v1.logout` forgot; a bare `null` result would read as no result at all.
#[derive(Deserialize, Serialize)]
pub(crate) struct AccountLogoutResult {
    pub forgotten: Option<crate::accounts::Account>,
}

/// A value to store as the secret `name`, for `allowed_hosts`, or for the hosts it already has when
/// they are left out. Deliberately not `Debug`: it holds the value.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct SecretSetParams {
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_hosts: Option<Vec<String>>,
}

/// What `secrets.v1.remove` removed; a bare `null` result would read as no result at all.
#[derive(Deserialize, Serialize)]
pub(crate) struct SecretRemoveResult {
    pub removed: Option<crate::secrets::SecretReport>,
}

/// Identity returned by the frozen lifecycle health method.
///
/// Both fields are optional so an updater can identify the preview 1 daemon,
/// which did not report a build version. Normal commands require exact values.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonInfo {
    /// Application protocol spoken by the daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
    /// Build version of the daemon executable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_version: Option<String>,
}

impl DaemonInfo {
    /// Requires the daemon to be the exact counterpart of this client build.
    ///
    /// # Errors
    ///
    /// Returns an error containing both identities when either value differs.
    pub fn require_compatible(&self) -> Result<(), crate::Error> {
        if self.protocol_version.as_deref() == Some(PROTOCOL_VERSION)
            && self.build_version.as_deref() == Some(crate::build_version())
        {
            return Ok(());
        }
        Err(crate::Error::Daemon(format!(
            "running agentd is incompatible: protocol {:?}, build {:?}; agentctl expects protocol {PROTOCOL_VERSION:?}, build {:?}",
            self.protocol_version,
            self.build_version,
            crate::build_version()
        )))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShutdownParams {
    pub reason: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct ShutdownResult {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

pub(crate) fn error_response(id: u64, code: i32, message: impl Into<String>) -> Response {
    Response {
        jsonrpc: JSON_RPC_VERSION.into(),
        id,
        result: None,
        error: Some(ResponseError {
            code,
            message: message.into(),
            data: None,
        }),
    }
}

pub(crate) async fn read_message<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<ReadMessage> {
    let mut message = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if message.is_empty() {
                ReadMessage::EndOfStream
            } else {
                ReadMessage::Complete(message)
            });
        }
        let end = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |position| position + 1);
        if message.len().saturating_add(end) > max_bytes {
            return Ok(ReadMessage::TooLarge);
        }
        let complete = available.get(end - 1) == Some(&b'\n');
        message.extend_from_slice(&available[..end]);
        reader.consume(end);
        if complete {
            return Ok(ReadMessage::Complete(message));
        }
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(value: &bool) -> bool {
    !*value
}
