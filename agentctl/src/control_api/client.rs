use std::{cell::Cell, rc::Rc};

use sandbox::LocalFuture;
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::{Agent, Error, control_plane, control_plane::WaitPolicy, harness, sessions};

use super::frames::{Ended, Frame, FrameReader, write_frame};
use super::protocol::{
    AccountLoginParams, AccountLogoutResult, AccountParams, AgentListParams, CODE_EXPOSED_FILES, DaemonInfo,
    DefinitionListParams, DeviceSignInParams, DirectoryParams, ExecutionEnsureParams, ExposedFilesParams,
    JSON_RPC_VERSION, LoginParams, LogoutParams, LogoutResult, MAX_RESPONSE_BYTES, METHOD_ACCOUNT_LIST,
    METHOD_ACCOUNT_LOGIN, METHOD_ACCOUNT_LOGOUT, METHOD_APPLY, METHOD_AUTH_DEVICE_SIGN_IN, METHOD_AUTH_LOGIN,
    METHOD_AUTH_LOGINS, METHOD_AUTH_LOGOUT, METHOD_AUTH_SIGN_IN, METHOD_AUTH_SIGN_IN_AGENT, METHOD_CONVERGE,
    METHOD_DEFINITIONS, METHOD_DELETE, METHOD_EXECUTION_ENSURE, METHOD_EXPOSED_FILES, METHOD_GET, METHOD_HEALTH,
    METHOD_LIST, METHOD_PROGRESS, METHOD_RESOLVE_DIRECTORY, METHOD_RESOURCES_WATCH, METHOD_RESTART, METHOD_RUN,
    METHOD_SECRET_LIST, METHOD_SECRET_REMOVE, METHOD_SECRET_SET, METHOD_SESSION_ARCHIVE, METHOD_SESSION_DELETE,
    METHOD_SESSION_ENSURE, METHOD_SESSION_GET, METHOD_SESSION_LIST, METHOD_SESSION_PROMPT, METHOD_SESSION_TURNS,
    METHOD_SESSION_UNARCHIVE, METHOD_SHUTDOWN, METHOD_SSH_ACCESS, METHOD_START, METHOD_STOP, METHOD_STOP_NOW,
    METHOD_VNC_ACCESS, METHOD_VOLUME_APPLY, METHOD_VOLUME_DELETE, METHOD_VOLUME_GET, METHOD_VOLUME_LIST,
    METHOD_VOLUME_MANIFESTS, ManifestListParams, NameParams, ProgressParams, ReadMessage, Request,
    ResourcesWatchParams, Response, RestartParams, SecretRemoveResult, SecretSetParams, SessionEnsureParams,
    SessionListParams, SessionParams, SessionPromptParams, SessionTurnsParams, ShutdownParams, ShutdownResult,
    SignInAgentParams, SignInParams, StartParams, read_message,
};
use super::protocol::{
    AgentDialParams, AgentExecParams, AgentTerminalParams, DialTarget, METHOD_AGENT_DIAL, METHOD_AGENT_EXEC,
    METHOD_AGENT_TERMINAL, METHOD_SESSION_ATTACH, SessionAttachParams, TerminalSizeParams,
};
use crate::sandbox::TerminalSpec;

/// A byte stream usable by the Control API client.
pub trait Connection: AsyncRead + AsyncWrite + Unpin {}

impl<T: AsyncRead + AsyncWrite + Unpin> Connection for T {}

/// Opens one connection for one local API call.
pub trait Connector {
    /// Connects to the local control plane.
    fn connect(&self) -> LocalFuture<'_, Result<Box<dyn Connection>, Error>>;
}

/// Calls an agent control plane over a local stream transport.
#[derive(Clone)]
pub struct Client {
    connector: Rc<dyn Connector>,
    next_id: Cell<u64>,
}

impl Client {
    /// Creates a client with a replaceable local connector.
    #[must_use]
    pub fn new(connector: Rc<dyn Connector>) -> Self {
        Self {
            connector,
            next_id: Cell::new(0),
        }
    }

    /// Creates a client for the platform local socket at `path`.
    #[must_use]
    pub fn for_path(path: std::path::PathBuf) -> Self {
        Self::new(Rc::new(super::socket::PathConnector::new(path)))
    }

    /// Checks whether the local daemon speaks the expected Control API.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon is unavailable or protocol-incompatible.
    pub async fn health(&self) -> Result<DaemonInfo, Error> {
        self.call(METHOD_HEALTH, serde_json::json!({})).await
    }

    /// Requires a daemon built with this client's application protocol and version.
    ///
    /// # Errors
    ///
    /// Returns an error with both identities when a daemon is reachable but incompatible.
    pub async fn require_compatible_daemon(&self) -> Result<DaemonInfo, Error> {
        let daemon = self.health().await?;
        daemon.require_compatible()?;
        Ok(daemon)
    }

    /// Requests a graceful daemon shutdown for an upgrade.
    ///
    /// # Errors
    ///
    /// Returns an error when active sessions or running programs block the
    /// transition or the daemon cannot drain its listeners and in-flight calls.
    pub async fn shutdown_for_upgrade(&self) -> Result<Vec<String>, Error> {
        let result: ShutdownResult = self
            .call(
                METHOD_SHUTDOWN,
                ShutdownParams {
                    reason: "upgrade".into(),
                },
            )
            .await?;
        Ok(result.warnings)
    }

    /// Creates or updates an agent resource.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or the control-plane operation fails.
    pub async fn apply(&self, request: control_plane::ApplyRequest) -> Result<Agent, Error> {
        self.call(METHOD_APPLY, request).await
    }

    /// Runs an agent from a definition; see [`control_plane::ControlPlane::run`].
    ///
    /// An ephemeral agent lives while the returned lease does: dropping the lease, or this process
    /// ending, closes the connection that asked for it, and agentd deletes it. The lease of an
    /// agent kept until deleted holds nothing.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or the control-plane operation fails.
    pub async fn run(&self, request: control_plane::RunRequest) -> Result<(control_plane::Ran, AgentLease), Error> {
        let (ran, connection) = self.exchange::<_, control_plane::Ran>(METHOD_RUN, request).await?;
        let lease = AgentLease(ran.agent.status.is_ephemeral().then_some(connection));
        Ok((ran, lease))
    }

    /// Runs the agent a sign-in runs in when this machine does not have its program, from the
    /// internal definition named `definition`; see [`control_plane::ControlPlane::run_sign_in`].
    /// It lives while the returned lease does.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or the control-plane operation fails.
    pub async fn run_sign_in(&self, definition: &str) -> Result<(control_plane::Ran, AgentLease), Error> {
        let (ran, connection) = self
            .exchange::<_, control_plane::Ran>(
                METHOD_AUTH_SIGN_IN_AGENT,
                SignInAgentParams {
                    definition: definition.to_owned(),
                },
            )
            .await?;
        Ok((ran, AgentLease(Some(connection))))
    }

    /// The files that may hold real keys in the folders `binds` give, as running an agent on them
    /// finds them, so the person can be asked about them before anything else changes.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or the control-plane operation fails.
    pub async fn exposed_files(
        &self,
        binds: Vec<control_plane::BindSource>,
    ) -> Result<Vec<crate::exposed::ExposedFile>, Error> {
        self.call(METHOD_EXPOSED_FILES, ExposedFilesParams { binds }).await
    }

    /// Lists the definitions a client can apply or run: those on disk for the absolute folder
    /// `directory`, the manifests agents were applied from, and the ones agentd carries. Those on
    /// disk tell as much as `detail` asks for.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or the control-plane operation fails.
    pub async fn definitions(
        &self,
        directory: Option<std::path::PathBuf>,
        detail: crate::definitions::Detail,
    ) -> Result<Vec<control_plane::DefinitionSummary>, Error> {
        self.call(METHOD_DEFINITIONS, DefinitionListParams { directory, detail })
            .await
    }

    /// Gets an agent resource by name.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or the control-plane operation fails.
    pub async fn get(&self, name: &str) -> Result<Agent, Error> {
        self.call(METHOD_GET, NameParams { name: name.into() }).await
    }

    /// Lists every active agent.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or storage fails.
    pub async fn list_agents(&self, include_ephemeral: bool) -> Result<Vec<Agent>, Error> {
        self.call(METHOD_LIST, AgentListParams { include_ephemeral }).await
    }

    /// Resolves the closest persisted agent source directory containing `directory`.
    ///
    /// # Errors
    ///
    /// Returns an error when no unique agent matches or the API call fails.
    pub async fn resolve_agent(&self, directory: std::path::PathBuf) -> Result<Agent, Error> {
        self.resolve_agent_variant(directory, None).await
    }

    /// Resolves the closest persisted agent by directory and optional leaf variant.
    ///
    /// # Errors
    ///
    /// Returns an error when no unique agent matches or the API call fails.
    pub async fn resolve_agent_variant(
        &self,
        directory: std::path::PathBuf,
        variant: Option<crate::AgentVariantName>,
    ) -> Result<Agent, Error> {
        self.call(METHOD_RESOLVE_DIRECTORY, DirectoryParams { directory, variant })
            .await
    }

    /// Converges an agent and resolves its exact transient Execution target.
    ///
    /// `wait` decides whether the call returns after one reconciliation pass or
    /// waits through background retries until Ready. Follow progress alongside
    /// with [`Self::agent_progress`].
    ///
    /// # Errors
    ///
    /// Returns an error when the agent is missing, deleting, invalid, or fails to
    /// reach a ready materialized sandbox.
    pub async fn ensure_execution(
        &self,
        name: &str,
        wait: WaitPolicy,
    ) -> Result<crate::sandbox::ExecutionTarget, Error> {
        self.call(
            METHOD_EXECUTION_ENSURE,
            ExecutionEnsureParams {
                name: name.into(),
                follow: wait == WaitPolicy::UntilConverged,
            },
        )
        .await
    }

    /// Waits for a change after `after`, then returns the agent's stored status
    /// and the progress of its latest pass. Without a revision, or with one
    /// from an earlier daemon process, it returns at once; with a current one
    /// it may return the unchanged state after a keepalive interval. When
    /// `output` names the latest pass, only output after it is included.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent is missing or the call fails.
    pub async fn agent_progress(
        &self,
        name: &str,
        after: Option<crate::resources::Revision>,
        output: Option<crate::progress::OutputPosition>,
    ) -> Result<crate::progress::AgentProgress, Error> {
        self.call(
            METHOD_PROGRESS,
            ProgressParams {
                name: name.into(),
                after,
                output,
            },
        )
        .await
    }

    /// Creates or updates a volume, requesting a new revision when its source changed.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or the operation fails.
    pub async fn apply_volume(
        &self,
        request: crate::volumes::ApplyVolumeRequest,
    ) -> Result<crate::volumes::Volume, Error> {
        self.call(METHOD_VOLUME_APPLY, request).await
    }

    /// Gets a volume by name.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or the operation fails.
    pub async fn get_volume(&self, name: &str) -> Result<crate::volumes::Volume, Error> {
        self.call(METHOD_VOLUME_GET, NameParams { name: name.into() }).await
    }

    /// Lists every volume.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or storage fails.
    pub async fn list_volumes(&self) -> Result<Vec<crate::volumes::Volume>, Error> {
        self.call(METHOD_VOLUME_LIST, serde_json::json!({})).await
    }

    /// Lists the volume manifests a client can apply: those on disk for the absolute folder
    /// `directory`, and the manifests volumes were applied from.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or storage fails.
    pub async fn volume_manifests(
        &self,
        directory: Option<std::path::PathBuf>,
    ) -> Result<Vec<crate::definitions::VolumeManifestSummary>, Error> {
        self.call(METHOD_VOLUME_MANIFESTS, ManifestListParams { directory })
            .await
    }

    /// Requests a volume's deletion.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or the operation fails.
    pub async fn delete_volume(&self, name: &str) -> Result<(), Error> {
        let _result: serde_json::Value = self
            .call(METHOD_VOLUME_DELETE, NameParams { name: name.into() })
            .await?;
        Ok(())
    }

    /// Waits for an agent, session or volume to change after `after`, then returns
    /// every agent, session and volume. Without a revision, or with one from an earlier
    /// daemon process, it returns the current state at once; with a current
    /// revision it may return the unchanged state after a keepalive interval.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or daemon reads fail.
    pub async fn watch_resources(
        &self,
        after: Option<crate::resources::Revision>,
        include_ephemeral: bool,
    ) -> Result<crate::resources::Resources, Error> {
        self.call(
            METHOD_RESOURCES_WATCH,
            ResourcesWatchParams {
                after,
                include_ephemeral,
            },
        )
        .await
    }

    /// Describes how to reach an agent over SSH.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent is unknown, deleting, or declares no SSH access.
    pub async fn ssh_access(&self, name: &str) -> Result<crate::ssh::AccessInfo, Error> {
        self.call(METHOD_SSH_ACCESS, NameParams { name: name.into() }).await
    }

    /// Describes how to reach an agent's desktop over VNC.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent is unknown, deleting, or declares no VNC access.
    pub async fn vnc_access(&self, name: &str) -> Result<crate::vnc::AccessInfo, Error> {
        self.call(METHOD_VNC_ACCESS, NameParams { name: name.into() }).await
    }

    /// Requests deletion of an agent and its owned sandbox.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or the control-plane operation fails.
    pub async fn delete(&self, name: &str) -> Result<(), Error> {
        let _result: serde_json::Value = self.call(METHOD_DELETE, NameParams { name: name.into() }).await?;
        Ok(())
    }

    /// Waits until an agent has its desired run state, Ready or stopped, and
    /// returns it as stored then; transient failures are waited through.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent is missing, deleted, invalid or
    /// unresponsive, or the call fails.
    pub async fn converge(&self, name: &str) -> Result<Agent, Error> {
        self.call(METHOD_CONVERGE, NameParams { name: name.into() }).await
    }

    /// Records whether an agent's sandbox runs and returns the agent as stored;
    /// the reconciler stops or starts it.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or the control-plane operation fails.
    pub async fn set_run_state(&self, name: &str, state: crate::RunState) -> Result<Agent, Error> {
        match state {
            crate::RunState::Running => self.start(name, false).await,
            crate::RunState::Stopped => self.call(METHOD_STOP, NameParams { name: name.into() }).await,
        }
    }

    /// Records an agent as running and returns the agent as stored; the reconciler starts it. With
    /// `allow_low_disk`, agentd starts a stopped agent also while the host disk is low.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or the control-plane operation fails.
    pub async fn start(&self, name: &str, allow_low_disk: bool) -> Result<Agent, Error> {
        self.call(
            METHOD_START,
            StartParams {
                name: name.into(),
                allow_low_disk,
            },
        )
        .await
    }

    /// Records an agent as stopped and has its sandbox ended at once, without letting the guest
    /// shut down; returns the agent as stored.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or the control-plane operation fails.
    pub async fn stop_now(&self, name: &str) -> Result<Agent, Error> {
        self.call(METHOD_STOP_NOW, NameParams { name: name.into() }).await
    }

    /// Records a restart of an agent, which agentd carries out by stopping its sandbox and
    /// starting it on the same disk; `now` ends the sandbox at once instead of letting its guest
    /// shut down. Returns the agent as stored.
    ///
    /// # Errors
    ///
    /// Returns an error when transport, protocol validation, or the control-plane operation fails.
    pub async fn restart(&self, name: &str, now: bool) -> Result<Agent, Error> {
        self.call(METHOD_RESTART, RestartParams { name: name.into(), now })
            .await
    }

    /// Stores a host-acquired harness credential in the daemon as the login `login`.
    ///
    /// # Errors
    ///
    /// Returns an error when the credential is invalid, rejected, or cannot be persisted.
    pub async fn auth_login(
        &self,
        harness: harness::Harness,
        login: harness::LoginName,
        credential: String,
        imported: bool,
    ) -> Result<harness::ImportedAuthentication, Error> {
        self.call(
            METHOD_AUTH_LOGIN,
            LoginParams {
                harness,
                login,
                credential,
                imported,
            },
        )
        .await
    }

    /// Forgets a harness's login `login`, returning whether it was stored.
    ///
    /// # Errors
    ///
    /// Returns an error when the harness has no platform login or the daemon cannot forget it.
    pub async fn auth_logout(&self, harness: harness::Harness, login: harness::LoginName) -> Result<bool, Error> {
        let result: LogoutResult = self.call(METHOD_AUTH_LOGOUT, LogoutParams { harness, login }).await?;
        Ok(result.forgotten)
    }

    /// Lists the stored harness logins, without their credentials.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot read them.
    pub async fn auth_logins(&self) -> Result<Vec<harness::StoredLogin>, Error> {
        self.call(METHOD_AUTH_LOGINS, serde_json::json!({})).await
    }

    /// Has agentd check `credential` and keep it as the account `name` of `account_type`,
    /// replacing an earlier one of that name, then re-converge the agents that ask for it.
    ///
    /// # Errors
    ///
    /// Returns an error when the credential or name is invalid, the credential is refused, or it
    /// cannot be persisted. No error contains the credential.
    pub async fn account_login(
        &self,
        account_type: crate::accounts::AccountType,
        name: &str,
        credential: &str,
    ) -> Result<crate::accounts::Login, Error> {
        let params = AccountLoginParams {
            account_type,
            login: name.to_owned(),
            credential: credential.to_owned(),
        };
        self.call(METHOD_ACCOUNT_LOGIN, params).await
    }

    /// Forgets the account `name` of `account_type`, returning it, or `None` when there was none.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or cannot update its database.
    pub async fn account_logout(
        &self,
        account_type: crate::accounts::AccountType,
        name: &str,
    ) -> Result<Option<crate::accounts::Account>, Error> {
        let params = AccountParams {
            account_type,
            login: name.into(),
        };
        let result: AccountLogoutResult = self.call(METHOD_ACCOUNT_LOGOUT, params).await?;
        Ok(result.forgotten)
    }

    /// The kept accounts of every type, without their credentials.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or cannot read its database.
    pub async fn accounts(&self) -> Result<Vec<crate::accounts::Account>, Error> {
        self.call(METHOD_ACCOUNT_LIST, serde_json::json!({})).await
    }

    /// Has agentd store `value` as the secret `name`, for `allowed_hosts`, or for the hosts it
    /// already has when `None`, then re-converge the agents that use it.
    ///
    /// # Errors
    ///
    /// Returns an error when the name, value or a host is invalid, when a new secret has no hosts,
    /// or when it cannot be stored. No error contains the value.
    pub async fn secret_set(
        &self,
        name: &str,
        value: &str,
        allowed_hosts: Option<Vec<String>>,
    ) -> Result<crate::secrets::SecretReport, Error> {
        let params = SecretSetParams {
            name: name.to_owned(),
            value: value.to_owned(),
            allowed_hosts,
        };
        self.call(METHOD_SECRET_SET, params).await
    }

    /// The stored secrets with the agents that use them, and the secrets agents ask for that are
    /// not stored.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or cannot read its database.
    pub async fn secrets(&self) -> Result<crate::secrets::SecretsReport, Error> {
        self.call(METHOD_SECRET_LIST, serde_json::json!({})).await
    }

    /// Removes the secret `name`, returning it with the agents that used it, or `None` when there
    /// was none, then re-converges those agents.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or cannot update its database.
    pub async fn secret_remove(&self, name: &str) -> Result<Option<crate::secrets::SecretReport>, Error> {
        let result: SecretRemoveResult = self
            .call(METHOD_SECRET_REMOVE, NameParams { name: name.into() })
            .await?;
        Ok(result.removed)
    }

    /// Creates or gets one named session, and returns it once it runs.
    ///
    /// `request` selects the harness, model, effort and first prompt of a
    /// session this call creates; see [`sessions::Service::ensure`] for the
    /// precedence against manifest defaults. `wait` decides whether the call
    /// returns after one agent reconciliation pass or waits through background
    /// retries until Ready. Follow progress alongside with [`Self::agent_progress`].
    ///
    /// # Errors
    ///
    /// Returns an error when the agent is not ready, a selection conflicts with
    /// an existing session, or the registry cannot persist the session.
    pub async fn ensure_session(
        &self,
        agent: &str,
        name: sessions::SessionName,
        request: sessions::SessionRequest,
        wait: WaitPolicy,
    ) -> Result<sessions::Session, Error> {
        self.call(
            METHOD_SESSION_ENSURE,
            SessionEnsureParams {
                agent: agent.into(),
                name,
                harness: request.harness,
                model_selection: request.model_selection,
                initial_prompt: request.initial_prompt,
                follow: wait == WaitPolicy::UntilConverged,
            },
        )
        .await
    }

    /// Delivers a prompt to a session's harness, resuming an Idle one first. With `wait`, waits for
    /// its completed-turn counter to advance with identical waiting activity in
    /// two consecutive polls, 250 ms apart.
    /// Work observed during settling requires another completion.
    /// The timeout bounds completion waiting after submission, excluding setup and delivery.
    /// Conversation output is read separately with [`Self::session_turns`].
    ///
    /// # Errors
    ///
    /// Returns an error when the session cannot be resumed or the input cannot be delivered.
    pub async fn prompt_session(
        &self,
        agent: &str,
        name: sessions::SessionName,
        prompt: String,
        wait: bool,
        timeout: Option<std::time::Duration>,
    ) -> Result<(), Error> {
        let _result: serde_json::Value = self
            .call(
                METHOD_SESSION_PROMPT,
                SessionPromptParams {
                    agent: agent.into(),
                    name,
                    prompt,
                    wait,
                    timeout,
                },
            )
            .await?;
        Ok(())
    }

    /// Reads the harness transcript of a session as ordered turns.
    ///
    /// # Errors
    ///
    /// Returns an error when the session or its transcript cannot be read.
    pub async fn session_turns(
        &self,
        agent: &str,
        name: sessions::SessionName,
        last: Option<usize>,
    ) -> Result<Vec<sessions::Turn>, Error> {
        self.call(
            METHOD_SESSION_TURNS,
            SessionTurnsParams {
                agent: agent.into(),
                name,
                last,
            },
        )
        .await
    }

    /// Gets one named session scoped to an agent.
    ///
    /// # Errors
    ///
    /// Returns an error when either resource is missing or the registry cannot be read.
    pub async fn get_session(&self, agent: &str, name: sessions::SessionName) -> Result<sessions::Session, Error> {
        self.call(
            METHOD_SESSION_GET,
            SessionParams {
                agent: agent.into(),
                name,
                harness: None,
            },
        )
        .await
    }

    /// Requests release of one session: its harness is stopped and the session
    /// is removed, freeing its name.
    ///
    /// # Errors
    ///
    /// Returns an error when either resource is missing, or the release pass fails.
    pub async fn delete_session(&self, agent: &str, name: sessions::SessionName) -> Result<(), Error> {
        let _result: serde_json::Value = self
            .call(
                METHOD_SESSION_DELETE,
                SessionParams {
                    agent: agent.into(),
                    name,
                    harness: None,
                },
            )
            .await?;
        Ok(())
    }

    /// Archives or unarchives one session and returns it as recorded. Archiving
    /// stops its harness until it is unarchived; the session keeps its name and
    /// conversation.
    ///
    /// # Errors
    ///
    /// Returns an error when either resource is missing or the pass fails.
    pub async fn set_session_archived(
        &self,
        agent: &str,
        name: sessions::SessionName,
        archived: bool,
    ) -> Result<sessions::Session, Error> {
        self.call(
            if archived {
                METHOD_SESSION_ARCHIVE
            } else {
                METHOD_SESSION_UNARCHIVE
            },
            SessionParams {
                agent: agent.into(),
                name,
                harness: None,
            },
        )
        .await
    }

    /// Lists tracked sessions, optionally scoped to one agent.
    ///
    /// # Errors
    ///
    /// Returns an error when the scoped agent is missing or the registry cannot be read.
    pub async fn list_sessions(
        &self,
        agent: Option<&str>,
        include_ephemeral: bool,
    ) -> Result<Vec<sessions::Session>, Error> {
        self.call(
            METHOD_SESSION_LIST,
            SessionListParams {
                agent: agent.map(str::to_owned),
                include_ephemeral,
            },
        )
        .await
    }

    /// Attaches to a session's program, resuming the session when it is idle. Returns the session as it is then, and
    /// its terminal.
    ///
    /// # Errors
    ///
    /// Returns an error when the session cannot run, such as when it is archived or its agent is stopped, or when the
    /// call fails.
    pub async fn attach_session(
        &self,
        agent: &str,
        name: sessions::SessionName,
        size: sandbox::terminal::TerminalSize,
    ) -> Result<(sessions::Session, RemoteProgram), Error> {
        let (session, stream) = self
            .exchange_buffered(
                METHOD_SESSION_ATTACH,
                SessionAttachParams {
                    agent: agent.into(),
                    name,
                    size: size.into(),
                },
            )
            .await?;
        Ok((session, RemoteProgram::new(stream)))
    }

    /// Starts a program of its own in the sandbox of the agent `name`, such as a shell, in a terminal.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent cannot run it or the call fails.
    pub async fn open_terminal(
        &self,
        name: &str,
        spec: TerminalSpec,
        size: sandbox::terminal::TerminalSize,
    ) -> Result<RemoteProgram, Error> {
        let (_result, stream): (serde_json::Value, _) = self
            .exchange_buffered(
                METHOD_AGENT_TERMINAL,
                AgentTerminalParams {
                    name: name.into(),
                    command: spec.command,
                    environment: spec.environment,
                    working_directory: spec.working_directory,
                    size: TerminalSizeParams::from(size),
                },
            )
            .await?;
        Ok(RemoteProgram::new(stream))
    }

    /// Runs the sign-in `keep` names in a terminal in `agent`, the sign-in agent [`Self::run_sign_in`] ran for it.
    /// Once its program exits signed in, agentd keeps its credential, which never reaches this client, and the
    /// program's stream ends with [`Ended::SignedIn`], or [`Ended::NotKept`] when agentd could not keep it.
    ///
    /// # Errors
    ///
    /// Returns an error when `agent` is not that sign-in's agent, cannot run it, or the call fails.
    pub async fn sign_in(
        &self,
        agent: &str,
        keep: crate::sign_in::Keep,
        size: sandbox::terminal::TerminalSize,
    ) -> Result<RemoteProgram, Error> {
        let (_result, stream): (serde_json::Value, _) = self
            .exchange_buffered(
                METHOD_AUTH_SIGN_IN,
                SignInParams {
                    agent: agent.into(),
                    keep,
                    size: TerminalSizeParams::from(size),
                },
            )
            .await?;
        Ok(RemoteProgram::new(stream))
    }

    /// Signs in to the GitHub App with the client ID `client_id` with its device flow, which agentd runs itself, and
    /// keeps the token as the GitHub login `login`. Without the `user` it must act as, the person confirms whom it acts
    /// as. The sign-in shows its one-time code in a terminal, and its stream ends as [`Self::sign_in`]'s does. The token
    /// never reaches this client.
    ///
    /// # Errors
    ///
    /// Returns an error when agentd runs as many device sign-ins as it allows, or the call fails.
    pub async fn device_sign_in(
        &self,
        login: &str,
        user: Option<&str>,
        client_id: &str,
        size: sandbox::terminal::TerminalSize,
    ) -> Result<RemoteProgram, Error> {
        let (_result, stream): (serde_json::Value, _) = self
            .exchange_buffered(
                METHOD_AUTH_DEVICE_SIGN_IN,
                DeviceSignInParams {
                    login: login.into(),
                    user: user.map(str::to_owned),
                    client_id: client_id.into(),
                    size: TerminalSizeParams::from(size),
                },
            )
            .await?;
        Ok(RemoteProgram::new(stream))
    }

    /// Starts `command` in the sandbox of the agent `name` without a terminal. With `input` it reads standard input,
    /// which [`ProgramInput::input`] passes it and [`ProgramInput::end_of_input`] ends. Without it, it reads none.
    ///
    /// Closing the program's connection ends it.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent cannot run it or the call fails.
    pub async fn exec(&self, name: &str, command: Vec<String>, input: bool) -> Result<RemoteProgram, Error> {
        let (_result, stream): (serde_json::Value, _) = self
            .exchange_buffered(
                METHOD_AGENT_EXEC,
                AgentExecParams {
                    name: name.into(),
                    command,
                    input,
                },
            )
            .await?;
        Ok(RemoteProgram::new(stream))
    }

    /// Connects to `target` in the guest of the agent `name`. The stream then carries the connection's bytes both ways,
    /// and shutting down its writing ends what this side sends, as with TCP. With `sandbox`, only while the agent still
    /// runs in that sandbox.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent is stopped or has no sandbox, runs in another sandbox than `sandbox`, its `agentd`
    /// doesn't know the kind of `target`, nothing in the guest accepts the connection, or the call fails.
    pub async fn dial(
        &self,
        name: &str,
        target: DialTarget,
        sandbox: Option<&::sandbox::SandboxId>,
    ) -> Result<GuestStream, Error> {
        let (_result, stream): (serde_json::Value, _) = self
            .exchange_buffered(
                METHOD_AGENT_DIAL,
                AgentDialParams {
                    name: name.into(),
                    target,
                    sandbox: sandbox.cloned(),
                },
            )
            .await?;
        Ok(GuestStream(stream))
    }

    async fn call<P: Serialize, R: DeserializeOwned>(&self, method: &str, params: P) -> Result<R, Error> {
        self.exchange(method, params).await.map(|(result, _)| result)
    }

    /// Calls `method` on a connection of its own, which it returns open.
    async fn exchange<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: P,
    ) -> Result<(R, Box<dyn Connection>), Error> {
        let (result, stream) = self.exchange_buffered(method, params).await?;
        Ok((result, stream.into_inner()))
    }

    /// Calls `method` on a connection of its own, which it returns open with what was read past the response.
    async fn exchange_buffered<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: P,
    ) -> Result<(R, BufReader<Box<dyn Connection>>), Error> {
        let id = self.next_id.get().wrapping_add(1);
        self.next_id.set(id);
        let request = Request {
            jsonrpc: JSON_RPC_VERSION.into(),
            method: method.into(),
            params: serde_json::to_value(params)?,
            id,
        };
        let mut stream = self.connector.connect().await?;
        let mut bytes = serde_json::to_vec(&request)?;
        bytes.push(b'\n');
        stream.write_all(&bytes).await?;
        stream.flush().await?;

        let mut stream = BufReader::new(stream);
        let line = match read_message(&mut stream, MAX_RESPONSE_BYTES).await? {
            ReadMessage::Complete(line) => line,
            ReadMessage::TooLarge => {
                return Err(Error::Invalid("Control API response exceeds 64 MiB".into()));
            }
            ReadMessage::EndOfStream => {
                return Err(Error::Invalid("invalid Control API response".into()));
            }
        };
        let response: Response = serde_json::from_slice(&line)?;
        if response.jsonrpc != JSON_RPC_VERSION || response.id != id {
            return Err(Error::Invalid("invalid Control API response".into()));
        }
        if let Some(error) = response.error {
            // A client asks about the files, so it gets them as they are.
            if error.code == CODE_EXPOSED_FILES
                && let Some(files) = error.data.clone().and_then(|data| serde_json::from_value(*data).ok())
            {
                return Err(Error::ExposedFiles(files));
            }
            return Err(Error::Rpc(error));
        }
        let result = serde_json::from_value(
            response
                .result
                .ok_or_else(|| Error::Invalid("Control API response has no result".into()))?,
        )?;
        Ok((result, stream))
    }
}

/// A program `agentd` relays to this client, in a terminal or not. See [`Client::attach_session`],
/// [`Client::open_terminal`] and [`Client::exec`].
///
/// Keep reading the output while sending input. A program that is busy writing may take no input until its output is
/// read, and input waits for the program to take it.
///
/// `agentd` takes the connection closing as a detach from a terminal, and as the end of a program without one, which
/// happens once both halves are dropped.
pub struct RemoteProgram {
    stream: BufReader<Box<dyn Connection>>,
}

impl RemoteProgram {
    fn new(stream: BufReader<Box<dyn Connection>>) -> Self {
        Self { stream }
    }

    /// Splits the program so input and output can be driven apart.
    #[must_use]
    pub fn split(self) -> (ProgramInput, ProgramOutput) {
        let (reader, writer) = tokio::io::split(self.stream);
        (
            ProgramInput { writer },
            ProgramOutput {
                frames: FrameReader::new(reader),
            },
        )
    }
}

impl std::fmt::Debug for RemoteProgram {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("RemoteProgram").finish_non_exhaustive()
    }
}

/// What a client sends a [`RemoteProgram`].
pub struct ProgramInput {
    writer: tokio::io::WriteHalf<BufReader<Box<dyn Connection>>>,
}

impl ProgramInput {
    /// Sends bytes typed or pasted, as the terminal sends them, or standard input. Each call is one frame, so larger
    /// input is sent in pieces of at most 64 KiB.
    ///
    /// # Errors
    ///
    /// Returns an error when the connection is gone, as [`ProgramOutput::next`] describes.
    pub async fn input(&mut self, bytes: bytes::Bytes) -> Result<(), Error> {
        let mut rest = bytes;
        loop {
            let piece = rest.split_to(rest.len().min(super::frames::MAX_FRAME_PAYLOAD));
            self.send(&Frame::Input(piece)).await?;
            if rest.is_empty() {
                return Ok(());
            }
        }
    }

    /// Tells a program in a terminal the terminal's new size.
    ///
    /// # Errors
    ///
    /// Returns an error when the connection is gone, as [`ProgramOutput::next`] describes.
    pub async fn resize(&mut self, size: sandbox::terminal::TerminalSize) -> Result<(), Error> {
        self.send(&Frame::Resize(size)).await
    }

    /// Asks to leave a terminal. The program's last output, such as a session's sequences that put the terminal back,
    /// then arrives, and [`Output::Ended`] last.
    ///
    /// # Errors
    ///
    /// Returns an error when the connection is gone, as [`ProgramOutput::next`] describes.
    pub async fn detach(&mut self) -> Result<(), Error> {
        self.send(&Frame::Detach).await
    }

    /// Ends the standard input of a program without a terminal, once it has taken what was sent before.
    ///
    /// # Errors
    ///
    /// Returns an error when the connection is gone, as [`ProgramOutput::next`] describes.
    pub async fn end_of_input(&mut self) -> Result<(), Error> {
        self.send(&Frame::EndOfInput).await
    }

    async fn send(&mut self, frame: &Frame) -> Result<(), Error> {
        write_frame(&mut self.writer, frame).await.map_err(connection_lost)?;
        Ok(())
    }
}

impl std::fmt::Debug for ProgramInput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ProgramInput").finish_non_exhaustive()
    }
}

/// What a [`RemoteProgram`] sends a client.
pub struct ProgramOutput {
    frames: FrameReader<tokio::io::ReadHalf<BufReader<Box<dyn Connection>>>>,
}

/// One piece of a [`RemoteProgram`]'s output.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Output {
    /// What the program drew, to be written to the terminal as it is, or its standard output.
    Bytes(bytes::Bytes),
    /// The standard error of a program without a terminal.
    ErrorBytes(bytes::Bytes),
    /// Why the program's stream ended. Nothing follows it.
    Ended(Ended),
}

impl ProgramOutput {
    /// The next piece of output. Dropping the call before it completes loses nothing.
    ///
    /// # Errors
    ///
    /// A connection that is lost before [`Output::Ended`] is [`std::io::ErrorKind::UnexpectedEof`], however it was
    /// lost, as when `agentd` stopped without saying so, and a client may connect again. Anything that is not a frame
    /// `agentd` sends is [`std::io::ErrorKind::InvalidData`].
    pub async fn next(&mut self) -> Result<Output, Error> {
        let mut frame = self.frames.next().await.map_err(connection_lost)?;
        // An empty one shows nothing. agentd sends it to learn whether the client is still there.
        while matches!(&frame, Some(Frame::Output(bytes)) if bytes.is_empty()) {
            frame = self.frames.next().await.map_err(connection_lost)?;
        }
        match frame {
            Some(Frame::Output(bytes)) => Ok(Output::Bytes(bytes)),
            Some(Frame::ErrorOutput(bytes)) => Ok(Output::ErrorBytes(bytes)),
            Some(Frame::Ended(ended)) => Ok(Output::Ended(ended)),
            Some(frame @ (Frame::Input(_) | Frame::Resize(_) | Frame::Detach | Frame::EndOfInput)) => {
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("agentd sent a frame only a client sends: {}", frame.name()),
                )
                .into())
            }
            None => Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "agentd closed the program's stream without saying why",
            )
            .into()),
        }
    }
}

impl std::fmt::Debug for ProgramOutput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ProgramOutput").finish_non_exhaustive()
    }
}

/// A connection `agentd` made to a port in an agent's guest, relayed to this client. See [`Client::dial`].
///
/// Reading gives what the guest sent, and ends when the guest closed its side. Writing goes to the guest, and shutting
/// down the writing closes this side, as with TCP. Dropping it closes the connection.
pub struct GuestStream(BufReader<Box<dyn Connection>>);

impl tokio::io::AsyncRead for GuestStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_read(context, buffer)
    }
}

impl tokio::io::AsyncWrite for GuestStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.0).poll_write(context, buffer)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_shutdown(context)
    }
}

impl std::fmt::Debug for GuestStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("GuestStream").finish_non_exhaustive()
    }
}

/// `error` as [`std::io::ErrorKind::UnexpectedEof`] when it means the connection to `agentd` was lost, so a client
/// tells that from `agentd` sending something wrong without knowing every way a connection breaks.
fn connection_lost(error: std::io::Error) -> std::io::Error {
    if super::frames::lost(&error) && error.kind() != std::io::ErrorKind::UnexpectedEof {
        std::io::Error::new(std::io::ErrorKind::UnexpectedEof, error)
    } else {
        error
    }
}

/// Keeps an ephemeral agent from [`Client::run`] alive until dropped.
#[must_use = "agentd deletes an ephemeral agent once its lease is dropped"]
pub struct AgentLease(Option<Box<dyn Connection>>);

impl std::fmt::Debug for AgentLease {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("AgentLease")
            .field(&self.0.as_ref().map(|_| "connection"))
            .finish()
    }
}
