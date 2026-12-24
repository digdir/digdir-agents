#![allow(clippy::expect_used, clippy::panic)]

use crate::support;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use agent::{
    Error,
    accounts::AccountType,
    control_api::{
        AccountsApi, AuthenticationApi, Client, Connection, Connector, ConvergenceApi, DialTarget, Ended, ExecutionApi,
        GuestBytes, KeepCredential, Output, Program, ProgramProcess, SecretsApi, Server, SessionApi, SshAccessApi,
        StreamApi, VncAccessApi, VolumeApi,
    },
    control_plane::WaitPolicy,
    control_plane::{ApplyRequest, ControlPlane, HostDisk, memory::InMemoryAgentStore},
    harness::{ImportedAuthentication, LoginName},
    local::disk::{DiskSpace, LowDiskThreshold},
    resources::Changes,
    sandbox::TerminalSpec,
};
use sandbox::LocalFuture;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::Notify,
};

use support::{IgnoreNotifications, agent};

use crate::{
    bundled,
    control_plane::{PlannedProvider, sandbox_service},
};
use agent::control_plane::AgentStore as _;

struct FakeAuthentication;
/// Converges an agent at once, except `stuck`, which never converges, counts the hints to converge
/// every agent, and records each agent woken.
#[derive(Default)]
struct FakeConvergence {
    woken_all: Rc<Cell<usize>>,
    woken: Rc<RefCell<Vec<String>>>,
}
struct FakeSshAccess;
struct FakeVncAccess;

impl SshAccessApi for FakeSshAccess {
    fn describe<'a>(&'a self, name: &'a str) -> LocalFuture<'a, Result<agent::ssh::AccessInfo, Error>> {
        Box::pin(async move {
            if name != "worker" {
                return Err(Error::NotFound);
            }
            Ok(agent::ssh::AccessInfo {
                kind: "ssh".into(),
                agent: name.into(),
                agent_id: "38f41de4-6ff7-4679-ae46-678bc61e4dcb".parse().expect("Agent ID"),
                alias: "agentctl-worker".into(),
                user: "agent".into(),
                identity_file: "/home/me/.agent/ssh/38f41de4-6ff7-4679-ae46-678bc61e4dcb/id_ed25519".into(),
                known_hosts_file: "/home/me/.agent/ssh/known_hosts".into(),
                config_file: "/home/me/.agent/ssh/config".into(),
                proxy_command: "/usr/local/bin/agentctl ssh-proxy agent/worker".into(),
                working_directory: "/home/agent/code".into(),
            })
        })
    }
}

impl VncAccessApi for FakeVncAccess {
    fn describe<'a>(&'a self, name: &'a str) -> LocalFuture<'a, Result<agent::vnc::AccessInfo, Error>> {
        Box::pin(async move {
            if name != "worker" {
                return Err(Error::NotFound);
            }
            Ok(agent::vnc::AccessInfo {
                kind: "vnc".into(),
                agent: name.into(),
                agent_id: "38f41de4-6ff7-4679-ae46-678bc61e4dcb".parse().expect("Agent ID"),
                guest_port: 5900,
                web_guest_port: Some(6080),
                forward_command: "/usr/local/bin/agentctl port-forward agent/worker :5900".into(),
            })
        })
    }
}
/// Executions of agent `worker`; an ensure for `stuck` waits until dropped.
#[derive(Default)]
struct FakeExecutions {
    waiting: Rc<Cell<usize>>,
}

/// Counts one waiting ensure for as long as it lives.
struct Waiting(Rc<Cell<usize>>);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}
/// One `sessions.v1.prompt` as the fake saw it: prompt, wait flag, timeout.
type SentMessage = (String, bool, Option<std::time::Duration>);

#[derive(Default)]
struct UpgradeGates {
    prompt: RefCell<Option<Rc<Notify>>>,
    prompt_started: Notify,
    readiness: RefCell<Option<Rc<Notify>>>,
    readiness_started: Notify,
}

struct FakeSessions {
    conversation: Rc<RefCell<Vec<agent::sessions::Turn>>>,
    ensured: Rc<RefCell<Vec<agent::sessions::SessionRequest>>>,
    sent: Rc<RefCell<Vec<SentMessage>>>,
    deleted: Rc<RefCell<Vec<(String, agent::sessions::SessionName)>>>,
    archived: Rc<RefCell<Vec<(String, agent::sessions::SessionName, bool)>>>,
    upgrade_blockers: Rc<RefCell<Vec<String>>>,
    upgrade_warnings: Rc<RefCell<Vec<String>>>,
    upgrade_gates: Rc<UpgradeGates>,
}

fn answered_turn(prompt: &str, answer: &str) -> agent::sessions::Turn {
    agent::sessions::Turn {
        messages: vec![
            agent::sessions::Message {
                role: agent::sessions::Role::User,
                parts: vec![agent::sessions::Part::Text { text: prompt.into() }],
            },
            agent::sessions::Message {
                role: agent::sessions::Role::Assistant,
                parts: vec![
                    agent::sessions::Part::ToolCall {
                        name: "Bash".into(),
                        failed: true,
                        questions: Vec::new(),
                    },
                    agent::sessions::Part::Text { text: answer.into() },
                ],
            },
        ],
    }
}

impl AuthenticationApi for FakeAuthentication {
    fn login<'a>(
        &'a self,
        _harness: agent::Harness,
        login: LoginName,
        _token: &'a str,
        _imported: bool,
    ) -> LocalFuture<'a, Result<ImportedAuthentication, Error>> {
        Box::pin(async {
            Ok(ImportedAuthentication {
                provider: "claude".into(),
                login,
                ready: true,
            })
        })
    }

    fn logout<'a>(&'a self, _harness: agent::Harness, login: &'a LoginName) -> LocalFuture<'a, Result<bool, Error>> {
        Box::pin(async { Ok(login.as_str() == "work") })
    }

    fn logins(&self) -> LocalFuture<'_, Result<Vec<agent::harness::StoredLogin>, Error>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// Keeps one GitHub login, `digdir`.
struct FakeAccounts;

impl AccountsApi for FakeAccounts {
    /// Accepts only `github_pat_FAKE_good` and `ghu_FAKE_good`, as GitHub would reject anything else.
    fn login<'a>(
        &'a self,
        _account_type: AccountType,
        name: &'a str,
        credential: &'a str,
    ) -> LocalFuture<'a, Result<agent::accounts::Login, Error>> {
        Box::pin(async move {
            if !["github_pat_FAKE_good", "ghu_FAKE_good"].contains(&credential) {
                return Err(Error::Invalid("GitHub rejected the token".into()));
            }
            Ok(agent::accounts::Login::Github(agent::github::Login {
                account: github_account(&name.to_ascii_lowercase()),
                missing_scopes: Vec::new(),
            }))
        })
    }

    /// Has an account for `digdir` only.
    fn logout<'a>(
        &'a self,
        _account_type: AccountType,
        name: &'a str,
    ) -> LocalFuture<'a, Result<Option<agent::accounts::Account>, Error>> {
        Box::pin(async move { Ok((name == "digdir").then(|| agent::accounts::Account::Github(github_account(name)))) })
    }

    fn list(&self) -> LocalFuture<'_, Result<Vec<agent::accounts::Account>, Error>> {
        Box::pin(async { Ok(vec![agent::accounts::Account::Github(github_account("digdir"))]) })
    }
}

/// Stores secrets in memory, as agentd stores them in its database.
#[derive(Default)]
struct FakeSecrets {
    stored: RefCell<Vec<agent::secrets::Secret>>,
}

impl SecretsApi for FakeSecrets {
    fn set<'a>(
        &'a self,
        name: &'a str,
        _value: &'a str,
        allowed_hosts: Option<Vec<String>>,
    ) -> LocalFuture<'a, Result<agent::secrets::Secret, Error>> {
        Box::pin(async move {
            let mut stored = self.stored.borrow_mut();
            let earlier = stored
                .iter()
                .position(|secret| secret.name == name)
                .map(|index| stored.remove(index));
            let allowed_hosts = allowed_hosts
                .or_else(|| earlier.map(|secret| secret.allowed_hosts))
                .ok_or_else(|| Error::Invalid("a new secret needs the hosts its value may reach".into()))?;
            let secret = agent::secrets::Secret {
                name: name.into(),
                allowed_hosts,
                created_at: time::OffsetDateTime::UNIX_EPOCH,
                updated_at: time::OffsetDateTime::UNIX_EPOCH,
            };
            stored.push(secret.clone());
            Ok(secret)
        })
    }

    fn list(&self) -> LocalFuture<'_, Result<Vec<agent::secrets::Secret>, Error>> {
        Box::pin(async { Ok(self.stored.borrow().clone()) })
    }

    fn remove<'a>(&'a self, name: &'a str) -> LocalFuture<'a, Result<Option<agent::secrets::Secret>, Error>> {
        Box::pin(async move {
            let mut stored = self.stored.borrow_mut();
            Ok(stored
                .iter()
                .position(|secret| secret.name == name)
                .map(|index| stored.remove(index)))
        })
    }
}

fn github_account(name: &str) -> agent::github::Account {
    agent::github::Account {
        name: name.into(),
        identity: agent::github::Identity {
            login: format!("{name}-bot"),
            name: format!("{name} bot"),
            email: format!("1+{name}-bot@users.noreply.github.com"),
        },
        kind: agent::github::TokenKind::FineGrained,
        expires_at: None,
    }
}

impl SessionApi for FakeSessions {
    fn ensure<'a>(
        &'a self,
        _agent: &'a str,
        _name: &'a agent::sessions::SessionName,
        request: agent::sessions::SessionRequest,
        _wait: WaitPolicy,
    ) -> LocalFuture<'a, Result<agent::sessions::Session, Error>> {
        self.ensured.borrow_mut().push(request);
        Box::pin(async { Err(Error::NotFound) })
    }

    fn get<'a>(
        &'a self,
        _agent: &'a str,
        _name: &'a agent::sessions::SessionName,
    ) -> LocalFuture<'a, Result<agent::sessions::Session, Error>> {
        Box::pin(async { Err(Error::NotFound) })
    }

    fn list<'a>(&'a self, _agent: Option<&'a str>) -> LocalFuture<'a, Result<Vec<agent::sessions::Session>, Error>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn prompt<'a>(
        &'a self,
        agent: &'a str,
        _name: &'a agent::sessions::SessionName,
        prompt: &'a str,
        wait: bool,
        timeout: Option<std::time::Duration>,
    ) -> LocalFuture<'a, Result<(), Error>> {
        self.sent.borrow_mut().push((prompt.to_owned(), wait, timeout));
        let gate = self.upgrade_gates.prompt.borrow().clone();
        let upgrade_gates = self.upgrade_gates.clone();
        let blockers = self.upgrade_blockers.clone();
        Box::pin(async move {
            if agent != "worker" {
                return Err(Error::NotFound);
            }
            if let Some(gate) = gate {
                upgrade_gates.prompt_started.notify_one();
                gate.notified().await;
                blockers.borrow_mut().push("session/worker/s1 (working)".into());
            }
            Ok(())
        })
    }

    fn turns<'a>(
        &'a self,
        agent: &'a str,
        _name: &'a agent::sessions::SessionName,
        last: Option<usize>,
    ) -> LocalFuture<'a, Result<Vec<agent::sessions::Turn>, Error>> {
        Box::pin(async move {
            if agent != "worker" {
                return Err(Error::NotFound);
            }
            let mut turns = self.conversation.borrow().clone();
            if let Some(last) = last {
                turns.drain(0..turns.len().saturating_sub(last));
            }
            Ok(turns)
        })
    }

    fn set_archived<'a>(
        &'a self,
        agent: &'a str,
        name: &'a agent::sessions::SessionName,
        archived: bool,
    ) -> LocalFuture<'a, Result<agent::sessions::Session, Error>> {
        self.archived
            .borrow_mut()
            .push((agent.to_owned(), name.clone(), archived));
        Box::pin(async move {
            if agent != "worker" {
                return Err(Error::NotFound);
            }
            let session = serde_json::json!({
                "id": "00000000-0000-4000-8000-000000000001",
                "agentId": "00000000-0000-4000-8000-000000000002",
                "agent": agent,
                "name": name,
                "harness": "claudeCode",
                "createdAt": "2026-09-25T00:00:00Z",
                "archivedAt": archived.then_some("2026-09-25T00:00:01Z"),
            });
            Ok(serde_json::from_value(session).expect("archived session"))
        })
    }

    fn delete<'a>(
        &'a self,
        agent: &'a str,
        name: &'a agent::sessions::SessionName,
    ) -> LocalFuture<'a, Result<(), Error>> {
        self.deleted.borrow_mut().push((agent.to_owned(), name.clone()));
        Box::pin(async move {
            if agent == "worker" {
                Ok(())
            } else {
                Err(Error::NotFound)
            }
        })
    }

    fn upgrade_readiness(&self) -> LocalFuture<'_, Result<agent::sessions::UpgradeReadiness, Error>> {
        let blockers = self.upgrade_blockers.borrow().clone();
        let warnings = self.upgrade_warnings.borrow().clone();
        let gate = self.upgrade_gates.readiness.borrow().clone();
        let upgrade_gates = self.upgrade_gates.clone();
        Box::pin(async move {
            if let Some(gate) = gate {
                upgrade_gates.readiness_started.notify_one();
                gate.notified().await;
            }
            Ok(agent::sessions::UpgradeReadiness { blockers, warnings })
        })
    }
}

impl ConvergenceApi for FakeConvergence {
    fn converge<'a>(&'a self, name: &'a str) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if name == "stuck" {
                std::future::pending::<()>().await;
            }
            Ok(())
        })
    }

    fn wake_all(&self) -> LocalFuture<'_, Result<(), Error>> {
        self.woken_all.set(self.woken_all.get() + 1);
        Box::pin(async { Ok(()) })
    }

    fn wake<'a>(&'a self, name: &'a str) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            self.woken.borrow_mut().push(name.into());
            Ok(())
        })
    }
}

impl ExecutionApi for FakeExecutions {
    fn ensure<'a>(
        &'a self,
        name: &'a str,
        _wait: WaitPolicy,
    ) -> LocalFuture<'a, Result<agent::sandbox::ExecutionTarget, Error>> {
        Box::pin(async move {
            if name == "stuck" {
                self.waiting.set(self.waiting.get() + 1);
                let _waiting = Waiting(self.waiting.clone());
                std::future::pending::<()>().await;
            }
            if name == "stopped" {
                return Err(Error::Stopped(name.into()));
            }
            if name != "worker" {
                return Err(Error::NotFound);
            }
            Ok(agent::sandbox::ExecutionTarget {
                sandbox: agent::sandbox::Assignment::Materialized {
                    provider: agent::sandbox::ProviderId::new("memory")?,
                    id: "ca4e2f21-91d9-43f1-97c6-13f0f350fbe7"
                        .parse()
                        .map_err(|error| Error::Invalid(format!("invalid test sandbox ID: {error}")))?,
                    harnesses: Vec::new(),
                    skills: std::collections::BTreeMap::new(),
                    logins: std::collections::BTreeMap::new(),
                },
                operating_system: "linux".into(),
            })
        })
    }
}

struct InProcessConnector {
    server: Rc<Server>,
}

struct ScriptedConnector {
    frames: Rc<str>,
}

struct ApiFixture {
    server: Rc<Server>,
    client: Client,
    conversation: Rc<RefCell<Vec<agent::sessions::Turn>>>,
    /// Execution ensures still waiting in the server.
    waiting: Rc<Cell<usize>>,
    /// Hints to converge every agent.
    woken_all: Rc<Cell<usize>>,
    ensured: Rc<RefCell<Vec<agent::sessions::SessionRequest>>>,
    sent: Rc<RefCell<Vec<SentMessage>>>,
    changes: Changes,
    deleted: Rc<RefCell<Vec<(String, agent::sessions::SessionName)>>>,
    archived: Rc<RefCell<Vec<(String, agent::sessions::SessionName, bool)>>>,
    upgrade_blockers: Rc<RefCell<Vec<String>>>,
    upgrade_warnings: Rc<RefCell<Vec<String>>>,
    upgrade_gates: Rc<UpgradeGates>,
    woken: Rc<RefCell<Vec<String>>>,
}

impl Connector for InProcessConnector {
    fn connect(&self) -> LocalFuture<'_, Result<Box<dyn Connection>, Error>> {
        Box::pin(async move {
            let (client, server) = tokio::io::duplex(64 * 1024);
            let api = self.server.clone();
            tokio::task::spawn_local(async move {
                let _ignored = api.serve_connection(server).await;
            });
            Ok(Box::new(client) as Box<dyn Connection>)
        })
    }
}

impl Connector for ScriptedConnector {
    fn connect(&self) -> LocalFuture<'_, Result<Box<dyn Connection>, Error>> {
        Box::pin(async move {
            let (client, server) = tokio::io::duplex(16 * 1024);
            let frames = self.frames.clone();
            tokio::task::spawn_local(async move {
                let mut server = BufReader::new(server);
                let mut request = String::new();
                server.read_line(&mut request).await.expect("request");
                server.get_mut().write_all(frames.as_bytes()).await.expect("responses");
            });
            Ok(Box::new(client) as Box<dyn Connection>)
        })
    }
}

fn api() -> ApiFixture {
    api_with(Rc::new(ControlPlane::new(
        Rc::new(InMemoryAgentStore::new()),
        Rc::new(IgnoreNotifications),
    )))
}

fn api_with(control_plane: Rc<ControlPlane>) -> ApiFixture {
    api_serving(control_plane, None, None)
}

/// Lists one volume manifest in the folder it is asked about, and serves nothing else.
struct FakeVolumes;

impl VolumeApi for FakeVolumes {
    fn apply(
        &self,
        _request: agent::volumes::ApplyVolumeRequest,
    ) -> LocalFuture<'_, Result<agent::volumes::Volume, Error>> {
        Box::pin(async { Err(Error::Invalid("not served".into())) })
    }

    fn get<'a>(&'a self, name: &'a str) -> LocalFuture<'a, Result<agent::volumes::Volume, Error>> {
        Box::pin(async move { Err(Error::VolumeNotFound(name.to_owned())) })
    }

    fn list(&self) -> LocalFuture<'_, Result<Vec<agent::volumes::Volume>, Error>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn manifests(
        &self,
        directory: Option<std::path::PathBuf>,
    ) -> LocalFuture<'_, Result<Vec<agent::definitions::VolumeManifestSummary>, Error>> {
        Box::pin(async move {
            Ok(directory
                .map(|directory| agent::definitions::VolumeManifestSummary {
                    path: directory.join("agents/_volumes/docs.yaml"),
                    aliases: Vec::new(),
                    name: Some("docs".into()),
                    error: None,
                })
                .into_iter()
                .collect())
        })
    }

    fn delete<'a>(&'a self, name: &'a str) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(async move { Err(Error::VolumeNotFound(name.to_owned())) })
    }
}

fn api_serving(
    control_plane: Rc<ControlPlane>,
    volumes: Option<Rc<dyn VolumeApi>>,
    streams: Option<Rc<dyn StreamApi>>,
) -> ApiFixture {
    api_serving_github(control_plane, volumes, streams, None)
}

/// As [`api_serving`], with device sign-ins reaching `github` when given.
fn api_serving_github(
    control_plane: Rc<ControlPlane>,
    volumes: Option<Rc<dyn VolumeApi>>,
    streams: Option<Rc<dyn StreamApi>>,
    github: Option<agent::github::device::Endpoints>,
) -> ApiFixture {
    let conversation = Rc::new(RefCell::new(vec![answered_turn("one", "1"), answered_turn("two", "2")]));
    let ensured = Rc::new(RefCell::new(Vec::new()));
    let sent = Rc::new(RefCell::new(Vec::new()));
    let deleted = Rc::new(RefCell::new(Vec::new()));
    let archived = Rc::new(RefCell::new(Vec::new()));
    let observed_errors = Rc::new(RefCell::new(Vec::new()));
    let changes = Changes::new();
    let upgrade_blockers = Rc::new(RefCell::new(Vec::new()));
    let upgrade_warnings = Rc::new(RefCell::new(Vec::new()));
    let upgrade_gates = Rc::new(UpgradeGates::default());
    let executions = Rc::new(FakeExecutions::default());
    let waiting = executions.waiting.clone();
    let convergence = FakeConvergence::default();
    let woken_all = convergence.woken_all.clone();
    let woken = convergence.woken.clone();
    let server = Rc::new(
        Server::new(
            control_plane,
            Rc::new(FakeAuthentication),
            Rc::new(convergence),
            executions,
            Rc::new(FakeSessions {
                conversation: conversation.clone(),
                ensured: ensured.clone(),
                sent: sent.clone(),
                deleted: deleted.clone(),
                archived: archived.clone(),
                upgrade_blockers: upgrade_blockers.clone(),
                upgrade_warnings: upgrade_warnings.clone(),
                upgrade_gates: upgrade_gates.clone(),
            }),
            Rc::new(FakeSshAccess),
            Rc::new(FakeVncAccess),
            changes.clone(),
            Rc::new(move |error| observed_errors.borrow_mut().push(error.to_string())),
        )
        .with_accounts(Rc::new(FakeAccounts))
        .with_secrets(Rc::new(FakeSecrets::default())),
    );
    let server = match volumes {
        Some(volumes) => Rc::new(Rc::into_inner(server).expect("the only server").with_volumes(volumes)),
        None => server,
    };
    let server = match streams {
        Some(streams) => Rc::new(Rc::into_inner(server).expect("the only server").with_streams(streams)),
        None => server,
    };
    let server = match github {
        Some(github) => Rc::new(Rc::into_inner(server).expect("the only server").with_github(github)),
        None => server,
    };
    let client = Client::new(Rc::new(InProcessConnector { server: server.clone() }));
    ApiFixture {
        server,
        client,
        conversation,
        waiting,
        woken_all,
        ensured,
        sent,
        changes,
        deleted,
        archived,
        upgrade_blockers,
        upgrade_warnings,
        upgrade_gates,
        woken,
    }
}

struct DelayedConnector {
    inner: InProcessConnector,
}

impl Connector for DelayedConnector {
    fn connect(&self) -> LocalFuture<'_, Result<Box<dyn Connection>, Error>> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            self.inner.connect().await
        })
    }
}

#[tokio::test(flavor = "local")]
async fn session_operations_carry_their_parameters_across_the_wire() {
    let fixture = api();
    let name = agent::sessions::SessionName::new("s1").expect("name");
    // Time spent connecting must not shorten the completion timeout the server applies.
    let delayed = Client::new(Rc::new(DelayedConnector {
        inner: InProcessConnector {
            server: fixture.server.clone(),
        },
    }));

    delayed
        .prompt_session(
            "worker",
            name.clone(),
            "do it".into(),
            true,
            Some(Duration::from_millis(20)),
        )
        .await
        .expect("send with wait");
    fixture
        .client
        .prompt_session("worker", name.clone(), "fire and forget".into(), false, None)
        .await
        .expect("send without wait");
    assert_eq!(
        fixture.sent.borrow().as_slice(),
        [
            ("do it".into(), true, Some(Duration::from_millis(20))),
            ("fire and forget".into(), false, None)
        ]
    );

    let last = fixture
        .client
        .session_turns("worker", name.clone(), Some(1))
        .await
        .expect("turns");
    assert_eq!(last, [answered_turn("two", "2")]);
    let all = fixture
        .client
        .session_turns("worker", name.clone(), None)
        .await
        .expect("turns");
    assert_eq!(all.len(), 2);

    let archived = fixture
        .client
        .set_session_archived("worker", name.clone(), true)
        .await
        .expect("archive session");
    assert!(archived.is_archived());
    let unarchived = fixture
        .client
        .set_session_archived("worker", name.clone(), false)
        .await
        .expect("unarchive session");
    assert!(!unarchived.is_archived());
    assert_eq!(
        fixture.archived.borrow().as_slice(),
        [
            ("worker".to_owned(), name.clone(), true),
            ("worker".to_owned(), name.clone(), false)
        ]
    );

    fixture
        .client
        .delete_session("worker", name.clone())
        .await
        .expect("delete session");
    assert_eq!(fixture.deleted.borrow().as_slice(), [("worker".to_owned(), name)]);

    let request = agent::sessions::SessionRequest {
        harness: Some(agent::Harness::ClaudeCode),
        model_selection: agent::ModelSelection {
            model: Some(agent::Model::new("claude-fable-5").expect("model")),
            effort: Some(agent::Effort::new("xhigh").expect("effort")),
        },
        initial_prompt: None,
    };
    fixture
        .client
        .ensure_session(
            "worker",
            agent::sessions::SessionName::new("s1").expect("Session name"),
            request.clone(),
            WaitPolicy::FirstPass,
        )
        .await
        .expect_err("fake session ensure should fail after decoding parameters");
    fixture
        .client
        .ensure_session(
            "worker",
            agent::sessions::SessionName::new("s2").expect("Session name"),
            agent::sessions::SessionRequest::default(),
            WaitPolicy::FirstPass,
        )
        .await
        .expect_err("fake session ensure should fail after decoding parameters");
    assert_eq!(
        fixture.ensured.borrow().as_slice(),
        &[request, agent::sessions::SessionRequest::default()],
        "model and effort travel as opaque values and stay absent when omitted"
    );
}

/// An agent whose optional harness waits for this login installs it at once, not at its next pass.
#[tokio::test(flavor = "local")]
async fn a_login_wakes_every_agent() {
    let fixture = api();
    let work = LoginName::new("work").expect("login name");

    let stored = fixture
        .client
        .auth_login(agent::Harness::ClaudeCode, work.clone(), "token".into(), false)
        .await
        .expect("login");

    assert_eq!(stored.login, work);
    assert_eq!(fixture.woken_all.get(), 1);
}

/// The agents using a forgotten login lose it at once; forgetting nothing changes no agent.
#[tokio::test(flavor = "local")]
async fn only_a_logout_that_forgets_a_login_wakes_the_agents() {
    let fixture = api();

    let forgotten = fixture
        .client
        .auth_logout(agent::Harness::ClaudeCode, LoginName::new("work").expect("login name"))
        .await
        .expect("logout");
    let unknown = fixture
        .client
        .auth_logout(agent::Harness::ClaudeCode, LoginName::new("other").expect("login name"))
        .await
        .expect("logout");

    assert!(forgotten);
    assert!(!unknown);
    assert_eq!(fixture.woken_all.get(), 1);
}

#[tokio::test(flavor = "local")]
async fn turns_responses_above_four_mib_reach_the_client() {
    let fixture = api();
    let answer = "x".repeat(50 * 1024);
    let conversation = (0..100)
        .map(|index| answered_turn(&format!("Question {index}"), &answer))
        .collect::<Vec<_>>();
    fixture.conversation.replace(conversation.clone());

    let received = fixture
        .client
        .session_turns("worker", agent::sessions::SessionName::new("s1").expect("name"), None)
        .await
        .expect("a five MiB conversation fits the response budget");
    assert_eq!(received, conversation);
}

#[tokio::test(flavor = "local")]
async fn oversized_turns_responses_explain_how_to_request_fewer_turns() {
    let fixture = api();
    let latest = answered_turn("latest question", "latest answer");
    // The text fits 64 MiB exactly, but its JSON envelope exceeds the wire budget.
    fixture.conversation.replace(vec![
        answered_turn("large answer", &"x".repeat(64 * 1024 * 1024)),
        latest.clone(),
    ]);
    let name = agent::sessions::SessionName::new("s1").expect("name");

    let error = fixture
        .client
        .session_turns("worker", name.clone(), None)
        .await
        .expect_err("the server returns a bounded error response");
    assert!(
        matches!(error, Error::Rpc(ref error) if error.message == "Session turns response exceeds 64 MiB; retry with --last to request fewer turns"),
        "unexpected error: {error}"
    );
    let received = fixture
        .client
        .session_turns("worker", name, Some(1))
        .await
        .expect("requesting fewer turns succeeds");
    assert_eq!(received, [latest]);
    fixture
        .client
        .health()
        .await
        .expect("the daemon still answers requests");
}

#[tokio::test(flavor = "local")]
async fn requests_above_four_mib_are_still_rejected() {
    let fixture = api();
    let mut connection = InProcessConnector {
        server: fixture.server.clone(),
    }
    .connect()
    .await
    .expect("connection");
    // Fill the request budget without a newline, then cross it by one byte.
    connection
        .write_all(&vec![b' '; 4 * 1024 * 1024])
        .await
        .expect("request prefix");
    connection
        .write_all(b" \n")
        .await
        .expect("last request byte and delimiter");
    let mut response = String::new();
    BufReader::new(connection)
        .read_line(&mut response)
        .await
        .expect("error response");
    let response: serde_json::Value = serde_json::from_str(&response).expect("JSON-RPC error");
    assert_eq!(response["error"]["message"], "JSON-RPC request exceeds 4 MiB");
    fixture
        .client
        .health()
        .await
        .expect("the daemon still answers requests");
}

#[tokio::test(flavor = "local")]
async fn client_reports_responses_above_sixty_four_mib_from_a_peer() {
    let client = Client::new(Rc::new(ScriptedConnector {
        frames: " ".repeat(64 * 1024 * 1024 + 1).into(),
    }));
    let error = client.health().await.expect_err("oversized peer response");
    assert!(
        matches!(error, Error::Invalid(ref message) if message == "Control API response exceeds 64 MiB"),
        "unexpected error: {error}"
    );
}

#[tokio::test(flavor = "local")]
async fn a_wait_ends_when_its_client_goes_away() {
    let fixture = api();
    let interrupted = tokio::time::timeout(
        Duration::from_millis(100),
        fixture.client.ensure_execution("stuck", WaitPolicy::UntilConverged),
    )
    .await;
    assert!(interrupted.is_err(), "the wait never ends on its own");

    tokio::time::timeout(Duration::from_secs(1), async {
        while fixture.waiting.get() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the server stops waiting once its client has gone");
}

#[tokio::test(flavor = "local")]
async fn an_interrupted_prompt_is_still_delivered() {
    let fixture = api();
    let gate = Rc::new(Notify::new());
    fixture.upgrade_gates.prompt.replace(Some(gate.clone()));
    let interrupted = tokio::time::timeout(Duration::from_millis(100), async {
        let prompting = fixture.client.prompt_session(
            "worker",
            agent::sessions::SessionName::new("s1").expect("name"),
            "go".into(),
            false,
            None,
        );
        tokio::select! {
            result = prompting => result,
            () = async {
                fixture.upgrade_gates.prompt_started.notified().await;
                std::future::pending::<()>().await;
            } => unreachable!(),
        }
    })
    .await;
    assert!(interrupted.is_err(), "the delivery is still in progress");

    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(1), async {
        while fixture.upgrade_blockers.borrow().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the delivery runs to completion without its client");
}

#[tokio::test(flavor = "local")]
async fn a_github_login_or_logout_wakes_the_agents_asking_for_that_name_only() {
    let fixture = api();
    let client = &fixture.client;
    for (name, account) in [("ours", Some("DigDir")), ("theirs", Some("altinn")), ("plain", None)] {
        let mut request = request(name);
        request.agent.spec.accounts = account
            .map(|account| agent::AccountSpec::Github { login: account.into() })
            .into_iter()
            .collect();
        client.apply(request).await.expect("apply");
    }

    let error = client
        .account_login(AccountType::Github, "digdir", "ghp_FAKE_canary")
        .await
        .expect_err("rejected");
    assert!(!format!("{error} {error:?}").contains("FAKE_canary"), "{error:?}");
    assert!(fixture.woken.borrow().is_empty(), "a failed login wakes nothing");

    let login = client
        .account_login(AccountType::Github, "Digdir", "github_pat_FAKE_good")
        .await
        .expect("login");
    assert_eq!(login.account().name(), "digdir");
    assert_eq!(*fixture.woken.borrow(), ["ours"]);
    let listed = client.accounts().await.expect("accounts");
    assert_eq!(listed, [agent::accounts::Account::Github(github_account("digdir"))]);

    assert_eq!(
        client
            .account_logout(AccountType::Github, "altinn")
            .await
            .expect("nothing to forget"),
        None
    );
    assert_eq!(*fixture.woken.borrow(), ["ours"], "forgetting nothing wakes nothing");
    let forgotten = client
        .account_logout(AccountType::Github, "digdir")
        .await
        .expect("logout");
    assert_eq!(forgotten.as_ref().map(agent::accounts::Account::name), Some("digdir"));
    assert_eq!(*fixture.woken.borrow(), ["ours", "ours"]);
}

/// Storing or removing a secret re-converges the agents that use it, so they get a new host list,
/// or start or stop for a secret now stored or gone, at once. The list reports the agents from
/// agentd, so every client shows the same.
#[tokio::test(flavor = "local")]
async fn storing_or_removing_a_secret_wakes_the_agents_that_use_it_only() {
    let fixture = api();
    let client = &fixture.client;
    for (name, secret) in [("ours", Some("aivar")), ("theirs", Some("models")), ("plain", None)] {
        let mut request = request(name);
        request.agent.spec.secrets = secret
            .map(|secret| agent::SecretSpec {
                environment: "API_KEY".into(),
                optional: false,
                placeholder: None,
                allowed_hosts: vec!["api.example.com".into()],
                source: None,
                name: Some(secret.into()),
            })
            .into_iter()
            .collect();
        client.apply(request).await.expect("apply");
    }

    client
        .secret_set("aivar", "sk-FAKE", None)
        .await
        .expect_err("a new secret needs hosts");
    assert!(fixture.woken.borrow().is_empty(), "a refused secret wakes nothing");

    let stored = client
        .secret_set("aivar", "sk-FAKE", Some(vec!["*.example.com".into()]))
        .await
        .expect("stored");
    assert_eq!(
        stored
            .used_by
            .iter()
            .map(|used| used.agent.as_str())
            .collect::<Vec<_>>(),
        ["ours"]
    );
    assert_eq!(*fixture.woken.borrow(), ["ours"]);

    let report = client.secrets().await.expect("secrets");
    assert_eq!(report.secrets, [stored]);
    assert_eq!(
        report
            .missing
            .iter()
            .map(|missing| missing.name.as_str())
            .collect::<Vec<_>>(),
        ["models"]
    );

    assert_eq!(client.secret_remove("models").await.expect("nothing to remove"), None);
    assert_eq!(*fixture.woken.borrow(), ["ours"], "removing nothing wakes nothing");
    let removed = client
        .secret_remove("aivar")
        .await
        .expect("remove")
        .expect("it was stored");
    assert_eq!(removed.used_by.len(), 1);
    assert_eq!(*fixture.woken.borrow(), ["ours", "ours"]);
}

#[tokio::test(flavor = "local")]
async fn health_reports_a_compatible_daemon() {
    let fixture = api();
    let daemon = fixture.client.require_compatible_daemon().await.expect("health check");
    assert_eq!(
        daemon.protocol_version.as_deref(),
        Some(agent::control_api::PROTOCOL_VERSION)
    );
    assert_eq!(daemon.build_version.as_deref(), Some(agent::build_version()));
}

#[test]
fn daemon_identity_rejects_preview_1_and_mixed_builds() {
    let extended: agent::control_api::DaemonInfo = serde_json::from_value(serde_json::json!({
        "protocolVersion": agent::control_api::PROTOCOL_VERSION,
        "buildVersion": agent::build_version(),
        "futureCapability": true
    }))
    .expect("extended health response");
    extended.require_compatible().expect("compatible extended response");

    for daemon in [
        agent::control_api::DaemonInfo {
            protocol_version: Some("v1".into()),
            build_version: None,
        },
        agent::control_api::DaemonInfo {
            protocol_version: Some(agent::control_api::PROTOCOL_VERSION.into()),
            build_version: Some("another-build".into()),
        },
    ] {
        let error = daemon.require_compatible().expect_err("incompatible daemon");
        assert!(error.to_string().contains("running agentd is incompatible"));
    }
}

#[tokio::test(flavor = "local")]
async fn shutdown_reports_blocking_sessions_without_draining() {
    let fixture = api();
    fixture
        .upgrade_blockers
        .borrow_mut()
        .push("session/worker/busy (working)".into());
    let error = fixture
        .client
        .shutdown_for_upgrade()
        .await
        .expect_err("working session blocks shutdown");
    assert!(matches!(error, Error::Rpc(error) if error.is_invalid_params()));
    fixture.client.health().await.expect("daemon remains available");
}

#[tokio::test(flavor = "local")]
async fn shutdown_returns_nonblocking_session_warnings() {
    let fixture = api();
    fixture
        .upgrade_warnings
        .borrow_mut()
        .push("session/worker/fresh will start a new conversation".into());

    assert_eq!(
        fixture.client.shutdown_for_upgrade().await.expect("shutdown"),
        ["session/worker/fresh will start a new conversation"]
    );
}

#[tokio::test(flavor = "local")]
async fn shutdown_waits_for_admitted_mutations_before_checking_sessions() {
    let fixture = api();
    let gate = Rc::new(Notify::new());
    *fixture.upgrade_gates.prompt.borrow_mut() = Some(gate.clone());
    let prompt_client = Client::new(Rc::new(InProcessConnector {
        server: fixture.server.clone(),
    }));
    let shutdown_client = Client::new(Rc::new(InProcessConnector {
        server: fixture.server.clone(),
    }));
    let started = fixture.upgrade_gates.prompt_started.notified();
    let prompt = tokio::task::spawn_local(async move {
        prompt_client
            .prompt_session(
                "worker",
                agent::sessions::SessionName::new("s1").expect("name"),
                "start work".into(),
                false,
                None,
            )
            .await
    });
    started.await;

    let shutdown = tokio::task::spawn_local(async move { shutdown_client.shutdown_for_upgrade().await });
    tokio::task::yield_now().await;
    assert!(!shutdown.is_finished(), "shutdown passed the pending prompt");

    gate.notify_one();
    prompt.await.expect("prompt task").expect("prompt response");
    let error = shutdown
        .await
        .expect("shutdown task")
        .expect_err("new work blocks shutdown");
    assert!(matches!(error, Error::Rpc(error) if error.is_invalid_params()));
    fixture
        .client
        .health()
        .await
        .expect("rejected shutdown restores admission");
}

#[tokio::test(flavor = "local")]
async fn shutdown_rejects_reported_work_before_waiting_for_admitted_mutations() {
    let fixture = api();
    let gate = Rc::new(Notify::new());
    *fixture.upgrade_gates.prompt.borrow_mut() = Some(gate.clone());
    let prompt_client = Client::new(Rc::new(InProcessConnector {
        server: fixture.server.clone(),
    }));
    let shutdown_client = Client::new(Rc::new(InProcessConnector {
        server: fixture.server.clone(),
    }));
    let started = fixture.upgrade_gates.prompt_started.notified();
    let prompt = tokio::task::spawn_local(async move {
        prompt_client
            .prompt_session(
                "worker",
                agent::sessions::SessionName::new("s1").expect("name"),
                "continue work".into(),
                true,
                Some(Duration::from_secs(10)),
            )
            .await
    });
    started.await;
    fixture
        .upgrade_blockers
        .borrow_mut()
        .push("session/worker/s1 (working)".into());

    let error = tokio::time::timeout(Duration::from_secs(1), shutdown_client.shutdown_for_upgrade())
        .await
        .expect("shutdown should inspect reported work without draining the prompt")
        .expect_err("reported work blocks shutdown");
    assert!(matches!(error, Error::Rpc(error) if error.is_invalid_params()));
    assert!(
        !prompt.is_finished(),
        "rejected shutdown must not wait for the active prompt"
    );
    fixture.client.health().await.expect("daemon remains available");

    gate.notify_one();
    prompt.await.expect("prompt task").expect("prompt response");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn shutdown_preparation_has_one_deadline_and_restores_admission() {
    let fixture = api();
    let prompt_gate = Rc::new(Notify::new());
    let readiness_gate = Rc::new(Notify::new());
    *fixture.upgrade_gates.prompt.borrow_mut() = Some(prompt_gate.clone());
    *fixture.upgrade_gates.readiness.borrow_mut() = Some(readiness_gate);
    let prompt_client = Client::new(Rc::new(InProcessConnector {
        server: fixture.server.clone(),
    }));
    let shutdown_client = Client::new(Rc::new(InProcessConnector {
        server: fixture.server.clone(),
    }));
    let prompt_started = fixture.upgrade_gates.prompt_started.notified();
    let prompt = tokio::task::spawn_local(async move {
        prompt_client
            .prompt_session(
                "worker",
                agent::sessions::SessionName::new("s1").expect("name"),
                "start work".into(),
                false,
                None,
            )
            .await
    });
    prompt_started.await;

    let shutdown = tokio::task::spawn_local(async move { shutdown_client.shutdown_for_upgrade().await });
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(59)).await;
    prompt_gate.notify_one();
    prompt.await.expect("prompt task").expect("prompt response");
    fixture.upgrade_gates.readiness_started.notified().await;
    tokio::time::advance(Duration::from_secs(2)).await;

    let error = shutdown
        .await
        .expect("shutdown task")
        .expect_err("preparation exceeds its shared deadline");
    assert!(error.to_string().contains("did not finish preparing"));
    *fixture.upgrade_gates.prompt.borrow_mut() = None;
    fixture
        .client
        .prompt_session(
            "worker",
            agent::sessions::SessionName::new("s2").expect("name"),
            "still admitted".into(),
            false,
            None,
        )
        .await
        .expect("timed out shutdown restores admission");
}

fn request(name: &str) -> ApplyRequest {
    ApplyRequest {
        source_directory: std::env::temp_dir().join("agent-platform-source"),
        manifest_path: None,
        env_file: None,
        binds: Vec::new(),
        create_only: false,
        allow_exposed_files: std::collections::BTreeSet::new(),
        allow_low_disk: false,
        agent: agent(name),
    }
}

#[tokio::test(flavor = "local")]
async fn client_and_server_exchange_versioned_agent_operations() {
    let fixture = api();
    let client = &fixture.client;
    let applied = client.apply(request("worker")).await.expect("apply");
    let fetched = client.get("worker").await.expect("get");
    assert_eq!(applied, fetched);
    assert_eq!(client.list_agents(false).await.expect("list"), vec![applied.clone()]);
    assert_eq!(
        client
            .resolve_agent(request("worker").source_directory.join("nested"))
            .await
            .expect("resolve source"),
        applied
    );
    let execution = client
        .ensure_execution("worker", WaitPolicy::FirstPass)
        .await
        .expect("execution target");
    assert_eq!(execution.operating_system, "linux");
    assert_eq!(execution.sandbox.provider().as_str(), "memory");
    assert_eq!(client.list_sessions(None, false).await.expect("list all sessions"), []);
    let session_error = client
        .get_session("worker", agent::sessions::SessionName::new("s1").expect("Session name"))
        .await
        .expect_err("missing session");
    assert!(matches!(session_error, Error::Rpc(error) if error.code == -32004));

    client.delete("worker").await.expect("delete request");
    let deleting = client.get("worker").await.expect("marked resource");
    assert!(deleting.metadata.deletion_timestamp.is_some());
}

#[tokio::test(flavor = "local")]
async fn start_is_refused_while_the_host_disk_is_low_unless_allowed() {
    const GIB: u64 = 1 << 30;
    let provider = Rc::new(PlannedProvider::new(Rc::new(sandbox::memory::Provider::new()), []));
    let host_disk = HostDisk::new(
        sandbox_service(provider.clone()),
        LowDiskThreshold::Share(500),
        Changes::new(),
    );
    let fixture = api_with(Rc::new(
        ControlPlane::new(Rc::new(InMemoryAgentStore::new()), Rc::new(IgnoreNotifications))
            .with_host_disk(host_disk.clone()),
    ));
    let client = &fixture.client;
    client.apply(request("worker")).await.expect("apply");
    client
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    provider.disk.set(Some(DiskSpace {
        available: GIB,
        total: 1_000 * GIB,
    }));
    host_disk.measure(LowDiskThreshold::Share(500)).await;

    let refused = client
        .start("worker", false)
        .await
        .expect_err("a stopped agent is not started while the host disk is low");
    let message = refused.to_string();
    assert!(
        message.contains("1.0 GiB") && message.contains("--allow-low-disk"),
        "says what is free and how to start it anyway: {message}"
    );
    assert!(client.get("worker").await.expect("get").spec.is_stopped());

    let started = client.start("worker", true).await.expect("start allowed");
    assert_eq!(started.spec.run_state(), agent::RunState::Running);
    client
        .start("worker", false)
        .await
        .expect("an agent already running is not refused");
}

#[tokio::test(flavor = "local")]
async fn resource_watch_returns_current_state_then_waits_for_the_next_change() {
    let fixture = api();
    let initial = fixture
        .client
        .watch_resources(None, false)
        .await
        .expect("initial state");
    assert_eq!(initial.agents, []);
    assert_eq!(initial.sessions, []);

    let watcher = Client::new(Rc::new(InProcessConnector {
        server: fixture.server.clone(),
    }));
    let revision = initial.revision;
    let watch = tokio::task::spawn_local(async move { watcher.watch_resources(Some(revision), false).await });
    tokio::task::yield_now().await;
    assert!(!watch.is_finished(), "a current revision waits for a change");

    let applied = fixture.client.apply(request("worker")).await.expect("apply");
    fixture.changes.bump();
    let changed = watch.await.expect("watch task").expect("changed state");
    assert_ne!(changed.revision, revision);
    assert_eq!(changed.agents, vec![applied]);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn resource_watch_replies_unchanged_after_the_keepalive() {
    let fixture = api();
    let current = fixture
        .client
        .watch_resources(None, false)
        .await
        .expect("initial state");
    let started = tokio::time::Instant::now();
    let unchanged = fixture
        .client
        .watch_resources(Some(current.revision), false)
        .await
        .expect("keepalive state");
    assert_eq!(unchanged, current);
    assert_eq!(started.elapsed(), Duration::from_secs(30));
}

#[tokio::test(flavor = "local")]
async fn resource_watch_neither_holds_nor_outlives_an_upgrade_drain() {
    let fixture = api();
    let current = fixture
        .client
        .watch_resources(None, false)
        .await
        .expect("initial state");
    let watcher = Client::new(Rc::new(InProcessConnector {
        server: fixture.server.clone(),
    }));
    let watch = tokio::task::spawn_local(async move { watcher.watch_resources(Some(current.revision), false).await });
    tokio::task::yield_now().await;

    fixture
        .client
        .shutdown_for_upgrade()
        .await
        .expect("a pending watch is not an admitted mutation");
    let released = watch.await.expect("watch task").expect("state on drain");
    assert_eq!(released.revision, current.revision);
}

#[tokio::test(flavor = "local")]
async fn a_converge_wait_ends_with_an_upgrade_drain() {
    let fixture = api();
    let waiter = Client::new(Rc::new(InProcessConnector {
        server: fixture.server.clone(),
    }));
    let wait = tokio::task::spawn_local(async move { waiter.converge("stuck").await });
    tokio::task::yield_now().await;

    fixture
        .client
        .shutdown_for_upgrade()
        .await
        .expect("a pending wait is not an admitted mutation");
    let error = wait.await.expect("wait task").expect_err("the drain ends the wait");
    assert!(
        matches!(&error, Error::Rpc(error) if error.message.contains("run the command again")),
        "{error:?}"
    );
}

#[tokio::test(flavor = "local")]
async fn agent_progress_returns_the_status_then_waits_for_the_next_change() {
    let fixture = api();
    fixture.client.apply(request("worker")).await.expect("apply");
    let current = fixture
        .client
        .agent_progress("worker", None, None)
        .await
        .expect("current progress");
    assert!(current.provisioning.is_none(), "no pass has run");
    assert_eq!(current.status.conditions, []);

    let follower = Client::new(Rc::new(InProcessConnector {
        server: fixture.server.clone(),
    }));
    let revision = current.revision;
    let follow = tokio::task::spawn_local(async move { follower.agent_progress("worker", Some(revision), None).await });
    tokio::task::yield_now().await;
    assert!(!follow.is_finished(), "a current revision waits for a change");
    fixture.changes.bump();
    let changed = follow.await.expect("follow task").expect("changed progress");
    assert_ne!(changed.revision, revision);

    let missing = fixture
        .client
        .agent_progress("missing", None, None)
        .await
        .expect_err("unknown agent");
    assert!(matches!(missing, Error::Rpc(error) if error.is_not_found()));
}

#[tokio::test(flavor = "local")]
async fn a_frame_that_is_not_the_response_fails_the_call() {
    let notification = ScriptedConnector {
        frames: concat!(r#"{"jsonrpc":"2.0","method":"progress.v1.event","params":{}}"#, "\n").into(),
    };
    let client = Client::new(Rc::new(notification));
    let error = client
        .ensure_execution("worker", WaitPolicy::UntilConverged)
        .await
        .expect_err("a notification is not a response");
    assert!(matches!(error, Error::Json(_)), "unexpected error: {error}");
}

#[tokio::test(flavor = "local")]
async fn stop_and_start_record_the_run_state_as_a_new_generation() {
    let fixture = api();
    let client = &fixture.client;
    let applied = client.apply(request("worker")).await.expect("apply");

    let stopped = client
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    assert_eq!(stopped.spec.run_state, Some(agent::RunState::Stopped));
    assert_eq!(stopped.metadata.generation, applied.metadata.generation + 1);
    assert_eq!(client.get("worker").await.expect("get"), stopped);
    let again = client
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("repeated stop");
    assert_eq!(again.metadata.generation, stopped.metadata.generation);
    assert_eq!(client.converge("worker").await.expect("converge"), stopped);

    let started = client
        .set_run_state("worker", agent::RunState::Running)
        .await
        .expect("start");
    assert_eq!(started.spec.run_state, None);
    assert_eq!(started.metadata.generation, stopped.metadata.generation + 1);

    let error = client
        .set_run_state("missing", agent::RunState::Stopped)
        .await
        .expect_err("missing agent");
    assert!(matches!(error, Error::Rpc(error) if error.is_not_found()));
}

#[tokio::test(flavor = "local")]
async fn work_in_a_stopped_agent_is_refused_with_how_to_start_it() {
    let fixture = api();
    let error = fixture
        .client
        .ensure_execution("stopped", WaitPolicy::UntilConverged)
        .await
        .expect_err("a stopped agent runs nothing");
    match error {
        Error::Rpc(error) => {
            assert!(error.is_invalid_params(), "agentctl prints it as the whole story");
            assert_eq!(
                error.message,
                "Agent \"stopped\" is stopped; run `agentctl start agent/stopped`"
            );
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[tokio::test(flavor = "local")]
async fn application_errors_keep_stable_protocol_codes() {
    let fixture = api();
    let client = &fixture.client;
    let name = || agent::sessions::SessionName::new("s1").expect("name");
    let missing: [(&str, LocalFuture<'_, Result<(), Error>>); 4] = [
        ("get", Box::pin(async { client.get("missing").await.map(drop) })),
        (
            "prompt",
            Box::pin(client.prompt_session("missing", name(), "hello".into(), false, None)),
        ),
        (
            "archive",
            Box::pin(async { client.set_session_archived("missing", name(), true).await.map(drop) }),
        ),
        ("delete", Box::pin(client.delete_session("missing", name()))),
    ];

    for (operation, call) in missing {
        match call.await {
            Err(Error::Rpc(error)) => assert_eq!(error.code, -32004, "{operation}"),
            other => panic!("{operation}: unexpected result {other:?}"),
        }
    }
}

#[tokio::test(flavor = "local")]
async fn malformed_and_idle_connections_do_not_block_other_clients() {
    let fixture = api();
    let server = fixture.server;
    let client = fixture.client;
    client.apply(request("worker")).await.expect("apply");

    let (mut malformed_client, malformed_server) = tokio::io::duplex(1024);
    let malformed_api = server.clone();
    tokio::task::spawn_local(async move {
        let _ignored = malformed_api.serve_connection(malformed_server).await;
    });
    malformed_client
        .write_all(b"{not-json}\n")
        .await
        .expect("write malformed request");
    let mut response = String::new();
    BufReader::new(&mut malformed_client)
        .read_line(&mut response)
        .await
        .expect("read parse error");
    assert!(response.contains("-32700"));

    let (_idle_client, idle_server) = tokio::io::duplex(1024);
    let idle_api = server;
    tokio::task::spawn_local(async move {
        let _ignored = idle_api.serve_connection(idle_server).await;
    });
    let fetched = tokio::time::timeout(Duration::from_secs(1), client.get("worker"))
        .await
        .expect("active client should not wait for idle connection")
        .expect("get");
    assert_eq!(fetched.metadata.name, "worker");
}

#[tokio::test(flavor = "local")]
async fn volume_manifests_are_listed_for_the_folder_a_client_names() {
    let fixture = api_serving(
        Rc::new(ControlPlane::new(
            Rc::new(InMemoryAgentStore::new()),
            Rc::new(IgnoreNotifications),
        )),
        Some(Rc::new(FakeVolumes)),
        None,
    );

    let listed = fixture
        .client
        .volume_manifests(Some("/work".into()))
        .await
        .expect("volume manifests");

    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].path, std::path::Path::new("/work/agents/_volumes/docs.yaml"));
    assert_eq!(listed[0].name.as_deref(), Some("docs"));
}

#[tokio::test(flavor = "local")]
async fn listing_manifests_rejects_params_that_are_not_an_object_with_a_folder() {
    let fixture = api_serving(
        Rc::new(ControlPlane::new(
            Rc::new(InMemoryAgentStore::new()),
            Rc::new(IgnoreNotifications),
        )),
        Some(Rc::new(FakeVolumes)),
        None,
    );
    let (mut raw_client, raw_server) = tokio::io::duplex(4096);
    let api = fixture.server.clone();
    tokio::task::spawn_local(async move {
        let _ignored = api.serve_connection(raw_server).await;
    });
    let mut reader = BufReader::new(&mut raw_client);
    let mut id = 0;
    for method in ["definitions.v1.list", "volumes.v1.manifests"] {
        for (params, expected) in [
            ("[]", "params must be an object"),
            (r#"{"directory":3}"#, "invalid type"),
            (r#"{"directory":"/work","extra":true}"#, "unknown field `extra`"),
        ] {
            id += 1;
            let request = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#);
            reader
                .get_mut()
                .write_all(format!("{request}\n").as_bytes())
                .await
                .expect("write request");
            let mut response = String::new();
            reader.read_line(&mut response).await.expect("read response");
            let response: serde_json::Value = serde_json::from_str(&response).expect("JSON-RPC response");
            assert_eq!(response["error"]["code"], -32602, "{method} {params}: {response}");
            let message = response["error"]["message"].as_str().expect("message");
            assert!(message.contains(expected), "{method} {params}: {message}");
        }
    }
}

#[tokio::test(flavor = "local")]
async fn session_ensure_rejects_invalid_selections_before_reaching_the_service() {
    let fixture = api();
    let (mut raw_client, raw_server) = tokio::io::duplex(4096);
    let api = fixture.server.clone();
    tokio::task::spawn_local(async move {
        let _ignored = api.serve_connection(raw_server).await;
    });
    let mut reader = BufReader::new(&mut raw_client);
    for (id, params) in [
        (1, r#"{"agent":"worker","name":"s1","model_selection":{"model":""}}"#),
        (
            2,
            r#"{"agent":"worker","name":"s1","model_selection":{"effort":"very high"}}"#,
        ),
    ] {
        let request = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"sessions.v1.ensure","params":{params}}}"#);
        reader
            .get_mut()
            .write_all(format!("{request}\n").as_bytes())
            .await
            .expect("write request");
        let mut response = String::new();
        reader.read_line(&mut response).await.expect("read response");
        let response: serde_json::Value = serde_json::from_str(&response).expect("JSON-RPC response");
        assert_eq!(response["error"]["code"], -32602, "{response}");
        let message = response["error"]["message"].as_str().expect("message");
        assert!(
            message.contains("must be 1-128 ASCII letters"),
            "the validation failure names the rule: {message}"
        );
    }
    assert!(fixture.ensured.borrow().is_empty());
}

#[cfg(unix)]
#[tokio::test(flavor = "local")]
async fn unix_socket_transport_is_private_and_usable() {
    use std::os::unix::fs::PermissionsExt;

    let temporary = tempfile::Builder::new()
        .prefix("agent-api-")
        .tempdir()
        .expect("temporary API directory");
    let socket_path = temporary.path().join("p").join("agentd.sock");
    let fixture = api();
    let server = fixture.server;
    let served_path = socket_path.clone();
    let mut server_task = tokio::task::spawn_local(async move { server.serve_path(&served_path).await });
    let wait_for_socket = tokio::time::timeout(Duration::from_secs(1), async {
        while !socket_path.exists() {
            tokio::task::yield_now().await;
        }
    });
    tokio::select! {
        result = &mut server_task => panic!("server stopped before creating its socket: {result:?}"),
        result = wait_for_socket => result.expect("socket should be created"),
    }

    let client = Client::for_path(socket_path.clone());
    let applied = client.apply(request("worker")).await.expect("apply over Unix socket");
    assert_eq!(applied.metadata.name, "worker");

    let directory_mode = std::fs::metadata(socket_path.parent().expect("socket parent"))
        .expect("directory metadata")
        .permissions()
        .mode()
        & 0o777;
    let socket_mode = std::fs::metadata(&socket_path)
        .expect("socket metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(directory_mode, 0o700);
    assert_eq!(socket_mode, 0o600);
    client.shutdown_for_upgrade().await.expect("graceful shutdown");
    tokio::time::timeout(Duration::from_secs(1), &mut server_task)
        .await
        .expect("server should stop")
        .expect("server task")
        .expect("server result");
}

#[tokio::test(flavor = "local")]
async fn an_ephemeral_agent_lives_as_long_as_the_connection_that_asked_for_it() {
    let ephemeral = |definition: &str| agent::control_plane::RunRequest {
        lifetime: Some(agent::Lifetime::Ephemeral),
        ..bundled::request(definition, None)
    };
    let fixture = bundled::Fixture::new();
    let client = api_with(fixture.control_plane.clone()).client;
    let workspace = fixture.workspace("repo");

    let (first, first_lease) = client.run(ephemeral("sign-in")).await.expect("first sign-in");
    let (second, second_lease) = client.run(ephemeral("sign-in")).await.expect("second sign-in");
    let (kept, kept_lease) = client
        .run(bundled::request("builder", Some(&workspace)))
        .await
        .expect("builder");

    assert_eq!(first.agent.metadata.name, "sign-in");
    assert_eq!(
        second.agent.metadata.name, "sign-in-2",
        "an ephemeral agent belongs to one request"
    );
    assert_eq!(first.agent.status.lifetime, Some(agent::Lifetime::Ephemeral));
    drop(first_lease);
    assert!(
        bundled::deleting(&fixture.store, "sign-in").await,
        "deleted once its client is gone"
    );
    let second_record = fixture.store.get_by_name("sign-in-2").await.expect("second sign-in");
    assert_eq!(
        second_record.agent.metadata.deletion_timestamp, None,
        "another client's agent stays"
    );
    drop(kept_lease);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let kept_record = fixture
        .store
        .get_by_name(&kept.agent.metadata.name)
        .await
        .expect("builder");
    assert_eq!(
        kept_record.agent.metadata.deletion_timestamp, None,
        "kept until deleted"
    );
    drop(second_lease);
    assert!(bundled::deleting(&fixture.store, "sign-in-2").await);

    let (ephemeral_builder, lease) = client
        .run(agent::control_plane::RunRequest {
            lifetime: Some(agent::Lifetime::Ephemeral),
            ..bundled::request("builder", Some(&workspace))
        })
        .await
        .expect("an ephemeral agent is made beside one kept until deleted");
    assert_ne!(ephemeral_builder.agent.metadata.name, kept.agent.metadata.name);
    drop(lease);
    assert!(bundled::deleting(&fixture.store, &ephemeral_builder.agent.metadata.name).await);
}

#[tokio::test(flavor = "local")]
async fn a_sign_in_agent_lives_as_long_as_the_connection_that_asked_for_it() {
    let fixture = bundled::Fixture::with_internal_sign_in();
    let client = api_with(fixture.control_plane.clone()).client;

    let (ran, lease) = client.run_sign_in("sign-in").await.expect("sign-in");
    let name = ran.agent.metadata.name;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let record = fixture.store.get_by_name(&name).await.expect("sign-in");
    assert_eq!(
        record.agent.metadata.deletion_timestamp, None,
        "kept while its client is there"
    );
    drop(lease);
    assert!(
        bundled::deleting(&fixture.store, &name).await,
        "deleted once its client is gone"
    );
}

#[tokio::test(flavor = "local")]
async fn listings_leave_out_ephemeral_agents_unless_asked_and_count_them() {
    let fixture = bundled::Fixture::new();
    let client = api_with(fixture.control_plane.clone()).client;
    let workspace = fixture.workspace("repo");
    let (kept, _kept_lease) = client
        .run(bundled::request("builder", Some(&workspace)))
        .await
        .expect("builder");
    let (ephemeral, _lease) = client
        .run(agent::control_plane::RunRequest {
            lifetime: Some(agent::Lifetime::Ephemeral),
            ..bundled::request("sign-in", None)
        })
        .await
        .expect("sign-in");
    let names = |agents: &[agent::Agent]| {
        agents
            .iter()
            .map(|agent| agent.metadata.name.clone())
            .collect::<Vec<_>>()
    };

    let listed = client.list_agents(false).await.expect("list");
    let all = client.list_agents(true).await.expect("list all");
    let watched = client.watch_resources(None, false).await.expect("watch");
    let watched_all = client.watch_resources(None, true).await.expect("watch all");

    assert_eq!(names(&listed), std::slice::from_ref(&kept.agent.metadata.name));
    assert_eq!(
        names(&all),
        [kept.agent.metadata.name.clone(), ephemeral.agent.metadata.name.clone()]
    );
    assert_eq!(names(&watched.agents), names(&listed));
    assert_eq!(watched.ephemeral_agents, 1, "the agents left out are counted");
    assert_eq!(names(&watched_all.agents), names(&all));
    assert_eq!(watched_all.ephemeral_agents, 0);
    assert_eq!(
        client
            .get(&ephemeral.agent.metadata.name)
            .await
            .expect("an ephemeral agent by name")
            .status
            .lifetime,
        Some(agent::Lifetime::Ephemeral)
    );
}

/// Terminals whose program echoes its input, records what agentd asks of it, and on `SIGTERM` draws `bye` and exits
/// with code 1, as tmux's client does. Only the agent `worker` has them.
#[derive(Default)]
struct FakeStreams {
    calls: Rc<RefCell<Vec<String>>>,
    /// The program ignores `SIGTERM`, as an interactive shell does.
    stubborn: bool,
    /// The program takes no input, so a write to it never completes.
    deaf: bool,
    /// The sandbox never answers a request to terminate or kill the program.
    hung: bool,
    /// How long the program takes to take a new size.
    resize_takes: Duration,
    /// Draws this as soon as it starts.
    greeting: Option<&'static [u8]>,
    /// Each program started, to make it draw or exit by itself.
    programs: RefCell<Vec<ProgramEvents>>,
    /// Each command started, to make it exit by itself.
    commands: RefCell<Vec<CommandEvents>>,
    /// What the open streams hold an upgrade back with.
    upgrade_blockers: Vec<String>,
    /// Holds a sign-in's keeping back until notified, as a slow check with GitHub would.
    keeping: Option<Rc<Notify>>,
    /// How each sign-in's keeping ended.
    kept: Rc<RefCell<Vec<Ended>>>,
    /// Reads the credential only while the sign-in's agent is there, as a sign-in that leaves it in a file does.
    reads_its_agent: Option<Rc<ControlPlane>>,
}

type ProgramEvents = tokio::sync::mpsc::UnboundedSender<Result<sandbox::terminal::TerminalEvent, sandbox::Error>>;

struct FakeControl {
    events: ProgramEvents,
    calls: Rc<RefCell<Vec<String>>>,
    deaf: bool,
    resize_takes: Duration,
}

struct FakeProcess {
    events: ProgramEvents,
    calls: Rc<RefCell<Vec<String>>>,
    stubborn: bool,
    hung: bool,
}

impl FakeStreams {
    fn start(&self, agent: &str, size: sandbox::terminal::TerminalSize) -> Result<Program, Error> {
        use sandbox::terminal::TerminalEvent;
        if agent == "missing" {
            return Err(Error::NotFound);
        }
        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.calls
            .borrow_mut()
            .push(format!("start {}x{}", size.rows(), size.columns()));
        if let Some(greeting) = self.greeting {
            let _sent = events.send(Ok(TerminalEvent::Output(bytes::Bytes::from_static(greeting))));
        }
        self.programs.borrow_mut().push(events.clone());
        Ok(Program::terminal(
            Rc::new(FakeControl {
                events: events.clone(),
                calls: self.calls.clone(),
                deaf: self.deaf,
                resize_takes: self.resize_takes,
            }),
            received(receiver),
            Box::new(FakeProcess {
                events,
                calls: self.calls.clone(),
                stubborn: self.stubborn,
                hung: self.hung,
            }),
        ))
    }

    fn calls(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }

    /// Waits for agentd to ask `call` of a program, letting paused time run.
    async fn wait_for(&self, call: &str) {
        for _ in 0..1000 {
            if self.calls.borrow().iter().any(|made| made == call) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{call:?} was never asked for: {:?}", self.calls());
    }
}

impl sandbox::execution::ExecutionInput for FakeControl {
    fn write_input(&self, bytes: bytes::Bytes) -> LocalFuture<'_, Result<(), sandbox::Error>> {
        if self.deaf {
            return Box::pin(std::future::pending());
        }
        let _sent = self.events.send(Ok(sandbox::terminal::TerminalEvent::Output(bytes)));
        Box::pin(async { Ok(()) })
    }

    fn close_input(&self) -> LocalFuture<'_, Result<(), sandbox::Error>> {
        Box::pin(async { Ok(()) })
    }
}

impl sandbox::terminal::TerminalControl for FakeControl {
    fn resize(&self, size: sandbox::terminal::TerminalSize) -> LocalFuture<'_, Result<(), sandbox::Error>> {
        self.calls
            .borrow_mut()
            .push(format!("resize {}x{}", size.rows(), size.columns()));
        let takes = self.resize_takes;
        Box::pin(async move {
            if !takes.is_zero() {
                tokio::time::sleep(takes).await;
            }
            Ok(())
        })
    }
}

impl ProgramProcess for FakeProcess {
    fn terminate(&self) -> LocalFuture<'_, Result<(), Error>> {
        use sandbox::terminal::TerminalEvent;
        self.calls.borrow_mut().push("terminate".into());
        if self.hung {
            return Box::pin(std::future::pending());
        }
        if !self.stubborn {
            let _sent = self
                .events
                .send(Ok(TerminalEvent::Output(bytes::Bytes::from_static(b"bye"))));
            let _sent = self
                .events
                .send(Ok(TerminalEvent::Exited(sandbox::execution::ExitStatus { code: 1 })));
        }
        Box::pin(async { Ok(()) })
    }

    fn kill(&self) -> LocalFuture<'_, Result<(), Error>> {
        self.calls.borrow_mut().push("kill".into());
        if self.hung {
            return Box::pin(std::future::pending());
        }
        let _sent = self.events.send(Ok(sandbox::terminal::TerminalEvent::Exited(
            sandbox::execution::ExitStatus { code: 137 },
        )));
        Box::pin(async { Ok(()) })
    }
}

/// The events sent to `receiver`, as a program's events.
fn received<T: 'static>(
    receiver: tokio::sync::mpsc::UnboundedReceiver<Result<T, sandbox::Error>>,
) -> std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<T, sandbox::Error>>>> {
    Box::pin(futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|event| (event, receiver))
    }))
}

type CommandEvents = tokio::sync::mpsc::UnboundedSender<Result<sandbox::execution::ExecutionEvent, sandbox::Error>>;

/// The standard input of a command that echoes it to its standard output and, once it ends, says so on its
/// standard error and exits with code 3.
struct FakeStdin {
    events: CommandEvents,
}

impl sandbox::execution::ExecutionInput for FakeStdin {
    fn write_input(&self, bytes: bytes::Bytes) -> LocalFuture<'_, Result<(), sandbox::Error>> {
        let _sent = self.events.send(Ok(sandbox::execution::ExecutionEvent::Stdout(bytes)));
        Box::pin(async { Ok(()) })
    }

    fn close_input(&self) -> LocalFuture<'_, Result<(), sandbox::Error>> {
        use sandbox::execution::{ExecutionEvent, ExitStatus};
        let _sent = self.events.send(Ok(ExecutionEvent::Stderr("end of input".into())));
        let _sent = self.events.send(Ok(ExecutionEvent::Exited(ExitStatus { code: 3 })));
        Box::pin(async { Ok(()) })
    }
}

/// The input of a command that never reads it.
struct DeafStdin;

impl sandbox::execution::ExecutionInput for DeafStdin {
    fn write_input(&self, _bytes: bytes::Bytes) -> LocalFuture<'_, Result<(), sandbox::Error>> {
        Box::pin(std::future::pending())
    }

    fn close_input(&self) -> LocalFuture<'_, Result<(), sandbox::Error>> {
        Box::pin(std::future::pending())
    }
}

/// A command that exits as soon as it is asked to.
struct FakeCommand {
    events: CommandEvents,
    calls: Rc<RefCell<Vec<String>>>,
}

impl ProgramProcess for FakeCommand {
    fn terminate(&self) -> LocalFuture<'_, Result<(), Error>> {
        self.calls.borrow_mut().push("terminate".into());
        let _sent = self.events.send(Ok(sandbox::execution::ExecutionEvent::Exited(
            sandbox::execution::ExitStatus { code: 143 },
        )));
        Box::pin(async { Ok(()) })
    }

    fn kill(&self) -> LocalFuture<'_, Result<(), Error>> {
        self.calls.borrow_mut().push("kill".into());
        Box::pin(async { Ok(()) })
    }
}

/// A connection to a guest's port whose server echoes what it is sent, then closes once the client has.
struct EchoConnection;

impl GuestBytes for EchoConnection {
    fn relay<'a>(
        self: Box<Self>,
        mut reader: Box<dyn tokio::io::AsyncRead + Unpin + 'a>,
        mut writer: Box<dyn tokio::io::AsyncWrite + Unpin + 'a>,
    ) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            tokio::io::copy(&mut reader, &mut writer).await?;
            writer.shutdown().await?;
            Ok(())
        })
    }
}

impl StreamApi for FakeStreams {
    fn attach_session<'a>(
        &'a self,
        agent: &'a str,
        name: &'a agent::sessions::SessionName,
        size: sandbox::terminal::TerminalSize,
    ) -> LocalFuture<'a, Result<(agent::sessions::Session, Program), Error>> {
        Box::pin(async move {
            let terminal = self.start(agent, size)?;
            let session = serde_json::from_value(serde_json::json!({
                "id": "00000000-0000-0000-0000-000000000001",
                "agentId": "00000000-0000-0000-0000-000000000002",
                "agent": agent,
                "name": name,
                "harness": "claudeCode",
                "createdAt": "2026-08-25T00:00:00Z",
                "status": {"state": "waitingForInput", "lifecycle": {"state": "running"}}
            }))
            .expect("test session");
            Ok((session, terminal))
        })
    }

    fn open_terminal<'a>(
        &'a self,
        agent: &'a str,
        spec: TerminalSpec,
        size: sandbox::terminal::TerminalSize,
    ) -> LocalFuture<'a, Result<Program, Error>> {
        Box::pin(async move {
            let terminal = self.start(agent, size)?;
            self.calls.borrow_mut().push(format!(
                "open {} {:?} {:?}",
                spec.command.join(" "),
                spec.environment,
                spec.working_directory
            ));
            Ok(terminal)
        })
    }

    /// Starts a command that, without input, prints its command line and runs until it is stopped, and with input
    /// echoes it, as [`FakeStdin`] says.
    fn exec<'a>(
        &'a self,
        agent: &'a str,
        command: &'a [String],
        input: bool,
    ) -> LocalFuture<'a, Result<Program, Error>> {
        use sandbox::execution::ExecutionEvent;
        Box::pin(async move {
            if agent == "missing" {
                return Err(Error::NotFound);
            }
            self.calls
                .borrow_mut()
                .push(format!("exec {} input={input}", command.join(" ")));
            let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
            if !input {
                let _sent = events.send(Ok(ExecutionEvent::Stdout(command.join(" ").into())));
            }
            self.commands.borrow_mut().push(events.clone());
            let stdin = input.then(|| {
                if self.deaf {
                    Rc::new(DeafStdin) as Rc<dyn sandbox::execution::ExecutionInput>
                } else {
                    Rc::new(FakeStdin { events: events.clone() }) as Rc<dyn sandbox::execution::ExecutionInput>
                }
            });
            Ok(Program::execution(
                stdin,
                received(receiver),
                Box::new(FakeCommand {
                    events,
                    calls: self.calls.clone(),
                }),
            ))
        })
    }

    /// Connects to port 8080, where [`EchoConnection`] listens, and to no other.
    fn dial<'a>(
        &'a self,
        agent: &'a str,
        port: u16,
        sandbox: Option<&'a ::sandbox::SandboxId>,
    ) -> LocalFuture<'a, Result<Box<dyn GuestBytes>, Error>> {
        Box::pin(async move {
            let in_sandbox = sandbox.map_or_else(String::new, |sandbox| format!(" in {sandbox}"));
            self.calls.borrow_mut().push(format!("dial {agent}:{port}{in_sandbox}"));
            if port != 8080 {
                return Err(Error::Invalid(format!("nothing listens on port {port}")));
            }
            Ok(Box::new(EchoConnection) as Box<dyn GuestBytes>)
        })
    }

    /// Runs the sign-in in a terminal, whose credential is all it shows.
    fn sign_in<'a>(
        &'a self,
        agent: &'a str,
        sign_in: agent::sign_in::SandboxSignIn,
        size: sandbox::terminal::TerminalSize,
        keep: KeepCredential,
    ) -> LocalFuture<'a, Result<Program, Error>> {
        Box::pin(async move {
            let program = self.start(agent, size)?;
            self.calls
                .borrow_mut()
                .push(format!("sign in to {} in {agent}", sign_in.definition));
            let (keeping, kept) = (self.keeping.clone(), self.kept.clone());
            let (reads_its_agent, agent) = (self.reads_its_agent.clone(), agent.to_owned());
            Ok(program.finishing(agent::sign_in::Shown::new(1024), |shown| {
                Box::pin(async move {
                    if let Some(keeping) = keeping {
                        keeping.notified().await;
                    }
                    if let Some(control_plane) = reads_its_agent {
                        let there = control_plane.get(&agent).await;
                        if !there.is_ok_and(|agent| agent.metadata.deletion_timestamp.is_none()) {
                            let ended = Ended::NotKept("the sign-in's agent is gone".into());
                            kept.borrow_mut().push(ended.clone());
                            return ended;
                        }
                    }
                    let credential = zeroize::Zeroizing::new(String::from_utf8_lossy(shown.as_bytes()).into_owned());
                    let ended = keep(credential)
                        .await
                        .map_or_else(|error| Ended::NotKept(error.to_string()), Ended::SignedIn);
                    kept.borrow_mut().push(ended.clone());
                    ended
                })
            }))
        })
    }

    fn upgrade_blockers(&self) -> Vec<String> {
        self.upgrade_blockers.clone()
    }
}

fn api_with_streams(streams: FakeStreams) -> (ApiFixture, Rc<FakeStreams>) {
    let streams = Rc::new(streams);
    let fixture = api_serving(
        Rc::new(ControlPlane::new(
            Rc::new(InMemoryAgentStore::new()),
            Rc::new(IgnoreNotifications),
        )),
        None,
        Some(streams.clone()),
    );
    (fixture, streams)
}

/// A client of `fixture`'s server over the socket agentd listens on, rather than a stream in memory, for what the
/// system's sockets decide, such as how a connection's end reaches the other side. The directory holds the socket.
async fn over_socket(fixture: &ApiFixture) -> (Client, tempfile::TempDir) {
    // Not the system's temporary directory, which on Windows is under the user's `AppData`, since a test run inside a
    // packaged app, such as from a shell the Claude desktop app starts, cannot connect to a socket there. Short names
    // keep the path within what a socket's address holds.
    let directory = tempfile::Builder::new()
        .prefix("s")
        .rand_bytes(4)
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("a directory for the socket");
    let path = directory.path().join("s");
    let server = fixture.server.clone();
    let serving = path.clone();
    let mut serve = tokio::task::spawn_local(async move { server.serve_path(&serving).await });
    let client = Client::for_path(path);
    let listening = async {
        while client.health().await.is_err() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::select! {
        () = listening => {}
        stopped = &mut serve => panic!("the server stopped: {stopped:?}"),
        () = tokio::time::sleep(Duration::from_secs(5)) => panic!("the server does not listen within 5 s"),
    }
    (client, directory)
}

fn session_name(name: &str) -> agent::sessions::SessionName {
    agent::sessions::SessionName::new(name).expect("session name")
}

fn terminal_size(rows: u16, columns: u16) -> sandbox::terminal::TerminalSize {
    sandbox::terminal::TerminalSize::new(rows, columns).expect("terminal size")
}

const fn drew(bytes: &'static [u8]) -> Output {
    Output::Bytes(bytes::Bytes::from_static(bytes))
}

#[tokio::test(flavor = "local")]
async fn an_attached_session_relays_its_terminal_from_the_first_byte() {
    let (fixture, streams) = api_with_streams(FakeStreams {
        greeting: Some(b"welcome"),
        ..FakeStreams::default()
    });

    let (session, terminal) = fixture
        .client
        .attach_session("worker", session_name("main"), terminal_size(24, 80))
        .await
        .expect("attach");
    assert_eq!(session.name.as_str(), "main");
    let (mut input, mut output) = terminal.split();
    // Drawn before the client read anything, so it arrived with the response.
    assert_eq!(output.next().await.expect("output"), drew(b"welcome"));

    input.resize(terminal_size(50, 132)).await.expect("resize");
    input.input(bytes::Bytes::from_static(b"ls\r")).await.expect("input");
    assert_eq!(output.next().await.expect("echo"), drew(b"ls\r"));
    assert_eq!(streams.calls(), ["start 24x80", "resize 50x132"]);
}

#[tokio::test(flavor = "local")]
async fn a_detach_puts_the_terminal_back_then_says_it_detached() {
    let (fixture, streams) = api_with_streams(FakeStreams::default());
    let (_session, terminal) = fixture
        .client
        .attach_session("worker", session_name("main"), terminal_size(24, 80))
        .await
        .expect("attach");
    let (mut input, mut output) = terminal.split();

    input.detach().await.expect("detach");

    assert_eq!(output.next().await.expect("last output"), drew(b"bye"));
    assert_eq!(
        output.next().await.expect("ended"),
        Output::Ended(Ended::Detached),
        "tmux's code 1 after SIGTERM is a detach, as agentd asked for it"
    );
    let closed = output.next().await.expect_err("nothing follows");
    assert!(matches!(&closed, Error::Io(error) if error.kind() == std::io::ErrorKind::UnexpectedEof));
    assert_eq!(streams.calls(), ["start 24x80", "terminate"]);
}

#[tokio::test(flavor = "local")]
async fn a_program_that_exits_by_itself_says_its_code() {
    let (fixture, streams) = api_with_streams(FakeStreams::default());
    let (_session, terminal) = fixture
        .client
        .attach_session("worker", session_name("main"), terminal_size(24, 80))
        .await
        .expect("attach");
    let (_input, mut output) = terminal.split();

    streams.programs.borrow()[0]
        .send(Ok(sandbox::terminal::TerminalEvent::Exited(
            sandbox::execution::ExitStatus { code: 3 },
        )))
        .expect("program");

    assert_eq!(output.next().await.expect("ended"), Output::Ended(Ended::Exited(3)));
    assert_eq!(streams.calls(), ["start 24x80"]);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_client_that_goes_away_detaches_and_a_stubborn_program_is_killed() {
    let (fixture, streams) = api_with_streams(FakeStreams {
        stubborn: true,
        ..FakeStreams::default()
    });
    let spec = TerminalSpec {
        command: vec!["bash".into(), "-l".into()],
        ..TerminalSpec::default()
    };
    let terminal = fixture
        .client
        .open_terminal("worker", spec, terminal_size(24, 80))
        .await
        .expect("open");

    drop(terminal);

    streams.wait_for("terminate").await;
    let asked = tokio::time::Instant::now();
    streams.wait_for("kill").await;
    assert!(asked.elapsed() >= Duration::from_secs(2), "the program had its grace");
}

#[tokio::test(flavor = "local")]
async fn a_terminal_of_its_own_carries_its_command_environment_and_folder() {
    let (fixture, streams) = api_with_streams(FakeStreams::default());
    let spec = TerminalSpec {
        command: vec!["bash".into(), "-l".into()],
        environment: [("TERM".to_owned(), "xterm-256color".to_owned())].into(),
        working_directory: Some("/work".into()),
    };

    let _terminal = fixture
        .client
        .open_terminal("worker", spec, terminal_size(30, 100))
        .await
        .expect("open");

    assert_eq!(
        streams.calls(),
        [
            "start 30x100",
            r#"open bash -l {"TERM": "xterm-256color"} Some("/work")"#
        ]
    );
    let error = fixture
        .client
        .open_terminal("worker", TerminalSpec::default(), terminal_size(30, 100))
        .await
        .expect_err("no command");
    assert!(
        matches!(&error, Error::Rpc(error) if error.is_invalid_params()),
        "{error:?}"
    );
}

#[tokio::test(flavor = "local")]
async fn a_dial_names_what_it_connects_to_and_refuses_a_kind_it_does_not_know() {
    let (fixture, streams) = api_with_streams(FakeStreams::default());
    let (mut raw_client, raw_server) = tokio::io::duplex(4096);
    let api = fixture.server.clone();
    tokio::task::spawn_local(async move {
        let _ignored = api.serve_connection(raw_server).await;
    });
    let mut reader = BufReader::new(&mut raw_client);
    for (id, params, expected) in [
        (
            1,
            r#"{"name":"worker","target":{"unix":{"path":"/run/app.sock"}}}"#,
            "unknown variant `unix`",
        ),
        (2, r#"{"name":"worker","port":8080}"#, "unknown field `port`"),
        (
            3,
            r#"{"name":"worker","target":{"tcp":{"port":8080,"host":"10.0.0.1"}}}"#,
            "unknown field `host`",
        ),
        (
            4,
            r#"{"name":"worker","target":{"tcp":{"port":0}}}"#,
            "port must not be zero",
        ),
    ] {
        let request = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"agents.v1.dial","params":{params}}}"#);
        reader
            .get_mut()
            .write_all(format!("{request}\n").as_bytes())
            .await
            .expect("write request");
        let mut response = String::new();
        reader.read_line(&mut response).await.expect("read response");
        let response: serde_json::Value = serde_json::from_str(&response).expect("JSON-RPC response");
        assert_eq!(response["error"]["code"], -32602, "{params}: {response}");
        let message = response["error"]["message"].as_str().expect("message");
        assert!(message.contains(expected), "{params}: {message}");
    }
    assert!(streams.calls.borrow().is_empty(), "nothing is dialed");
}

#[tokio::test(flavor = "local")]
async fn a_refused_terminal_leaves_the_connection_serving_json() {
    let (fixture, streams) = api_with_streams(FakeStreams::default());
    let (mut raw_client, raw_server) = tokio::io::duplex(4096);
    let api = fixture.server.clone();
    tokio::task::spawn_local(async move {
        let _ignored = api.serve_connection(raw_server).await;
    });
    let mut reader = BufReader::new(&mut raw_client);
    for (id, method, params, code) in [
        (
            1,
            "sessions.v1.attach",
            r#"{"agent":"missing","name":"main","size":{"rows":24,"columns":80}}"#,
            -32004,
        ),
        (
            2,
            "sessions.v1.attach",
            r#"{"agent":"worker","name":"main","size":{"rows":0,"columns":80}}"#,
            -32602,
        ),
        (
            3,
            "agents.v1.terminal",
            r#"{"name":"worker","command":["bash"],"size":{"rows":24,"columns":0}}"#,
            -32602,
        ),
    ] {
        let request = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#);
        reader
            .get_mut()
            .write_all(format!("{request}\n").as_bytes())
            .await
            .expect("write request");
        let mut response = String::new();
        reader.read_line(&mut response).await.expect("read response");
        let response: serde_json::Value = serde_json::from_str(&response).expect("JSON-RPC response");
        assert_eq!(response["error"]["code"], code, "{response}");
    }

    reader
        .get_mut()
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"control.v1.health\"}\n")
        .await
        .expect("write request");
    let mut response = String::new();
    reader.read_line(&mut response).await.expect("read response");
    let response: serde_json::Value = serde_json::from_str(&response).expect("JSON-RPC response");
    assert_eq!(response["id"], 4, "{response}");
    assert!(response["result"]["protocolVersion"].is_string(), "{response}");
    assert_eq!(streams.calls(), Vec::<String>::new());
}

#[tokio::test(flavor = "local")]
async fn an_agentd_without_terminals_says_so() {
    let fixture = api();
    let error = fixture
        .client
        .attach_session("worker", session_name("main"), terminal_size(24, 80))
        .await
        .expect_err("no terminals");
    assert!(matches!(&error, Error::Rpc(error) if error.code == -32601), "{error:?}");
}

#[tokio::test(flavor = "local")]
async fn no_stream_opens_while_agentd_prepares_for_an_upgrade() {
    let (fixture, streams) = api_with_streams(FakeStreams::default());
    let readiness_gate = Rc::new(Notify::new());
    *fixture.upgrade_gates.readiness.borrow_mut() = Some(readiness_gate.clone());
    let shutdown_client = Client::new(Rc::new(InProcessConnector {
        server: fixture.server.clone(),
    }));
    let checking = fixture.upgrade_gates.readiness_started.notified();
    let shutdown = tokio::task::spawn_local(async move { shutdown_client.shutdown_for_upgrade().await });
    checking.await;

    let attached = fixture
        .client
        .attach_session("worker", session_name("main"), terminal_size(24, 80))
        .await
        .expect_err("preparing for an upgrade");
    let dialed = fixture
        .client
        .dial("worker", DialTarget::Tcp { port: 8080 }, None)
        .await
        .expect_err("preparing for an upgrade");

    for error in [attached, dialed] {
        assert!(matches!(&error, Error::Rpc(error) if error.code == -32010), "{error:?}");
    }
    assert_eq!(streams.calls(), Vec::<String>::new());
    // Its second look at the sessions goes through without waiting.
    *fixture.upgrade_gates.readiness.borrow_mut() = None;
    readiness_gate.notify_one();
    shutdown.await.expect("shutdown task").expect("shutdown");
}

#[tokio::test(flavor = "local")]
async fn a_running_program_holds_an_upgrade_back() {
    let (fixture, _streams) = api_with_streams(FakeStreams {
        upgrade_blockers: vec!["agent/worker (a program running)".into()],
        ..FakeStreams::default()
    });

    let error = fixture
        .client
        .shutdown_for_upgrade()
        .await
        .expect_err("a running program blocks shutdown");

    assert!(
        matches!(&error, Error::Rpc(error) if error.is_invalid_params() && error.message.contains("agent/worker (a program running)")),
        "{error:?}"
    );
    fixture.client.health().await.expect("daemon remains available");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn agentd_stopping_ends_a_terminal_and_says_why() {
    let (fixture, streams) = api_with_streams(FakeStreams::default());
    let spec = TerminalSpec {
        command: vec!["bash".into()],
        ..TerminalSpec::default()
    };
    let terminal = fixture
        .client
        .open_terminal("worker", spec, terminal_size(24, 80))
        .await
        .expect("open");
    let (_input, mut output) = terminal.split();

    fixture.client.shutdown_for_upgrade().await.expect("shutdown");

    assert_eq!(output.next().await.expect("last output"), drew(b"bye"));
    assert_eq!(
        output.next().await.expect("ended"),
        Output::Ended(Ended::Error("agentd is stopping".into()))
    );
    assert!(streams.calls().contains(&"terminate".to_owned()));
}

#[tokio::test(flavor = "local")]
async fn a_program_that_takes_no_input_still_draws_and_can_be_detached() {
    let (fixture, streams) = api_with_streams(FakeStreams {
        deaf: true,
        ..FakeStreams::default()
    });
    let (_session, terminal) = fixture
        .client
        .attach_session("worker", session_name("main"), terminal_size(24, 80))
        .await
        .expect("attach");
    let (mut input, mut output) = terminal.split();

    input.input(bytes::Bytes::from_static(b"pasted")).await.expect("input");
    streams.programs.borrow()[0]
        .send(Ok(sandbox::terminal::TerminalEvent::Output(bytes::Bytes::from_static(
            b"busy",
        ))))
        .expect("program");
    assert_eq!(output.next().await.expect("output"), drew(b"busy"));

    input.detach().await.expect("detach");
    assert_eq!(output.next().await.expect("last output"), drew(b"bye"));
    assert_eq!(output.next().await.expect("ended"), Output::Ended(Ended::Detached));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_client_still_leaves_after_more_input_than_a_program_that_takes_none_is_held_for() {
    let (fixture, streams) = api_with_streams(FakeStreams {
        deaf: true,
        ..FakeStreams::default()
    });
    let (_session, terminal) = fixture
        .client
        .attach_session("worker", session_name("main"), terminal_size(24, 80))
        .await
        .expect("attach");
    let (mut input, output) = terminal.split();

    tokio::time::timeout(
        Duration::from_secs(60),
        input.input(bytes::Bytes::from(vec![b'x'; 1024 * 1024])),
    )
    .await
    .expect("agentd reads the client's frames again")
    .expect("input");
    drop((input, output));

    streams.wait_for("terminate").await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_paste_behind_a_slow_resize_reaches_the_program_whole() {
    let (fixture, streams) = api_with_streams(FakeStreams {
        resize_takes: Duration::from_secs(6),
        ..FakeStreams::default()
    });
    let (_session, terminal) = fixture
        .client
        .attach_session("worker", session_name("main"), terminal_size(24, 80))
        .await
        .expect("attach");
    let (mut input, mut output) = terminal.split();
    input.resize(terminal_size(30, 100)).await.expect("resize");
    streams.wait_for("resize 30x100").await;
    // Most of the program's time for a full queue would be gone if it counted from the resize.
    tokio::time::sleep(Duration::from_millis(5500)).await;

    let pasted = 256 * 1024;
    let echoed = async {
        let mut echoed = 0;
        while echoed < pasted {
            match output.next().await.expect("output") {
                Output::Bytes(bytes) => echoed += bytes.len(),
                Output::ErrorBytes(_) => panic!("a terminal has no error output"),
                Output::Ended(ended) => panic!("the terminal ended: {ended:?}"),
            }
        }
        echoed
    };
    let (sent, echoed) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(input.input(bytes::Bytes::from(vec![b'x'; pasted])), echoed)
    })
    .await
    .expect("the program takes the whole paste");
    sent.expect("input");
    assert_eq!(echoed, pasted);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_sandbox_that_does_not_answer_still_has_its_program_killed() {
    let (fixture, streams) = api_with_streams(FakeStreams {
        hung: true,
        ..FakeStreams::default()
    });
    let (_session, terminal) = fixture
        .client
        .attach_session("worker", session_name("main"), terminal_size(24, 80))
        .await
        .expect("attach");
    drop(terminal);

    streams.wait_for("terminate").await;
    streams.wait_for("kill").await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_client_that_stops_reading_does_not_keep_agentd_from_stopping() {
    let (fixture, streams) = api_with_streams(FakeStreams {
        stubborn: true,
        ..FakeStreams::default()
    });
    let spec = TerminalSpec {
        command: vec!["yes".into()],
        ..TerminalSpec::default()
    };
    let _unread = fixture
        .client
        .open_terminal("worker", spec, terminal_size(24, 80))
        .await
        .expect("open");
    // Far more than the connection holds, so the relay waits on the client.
    for _ in 0..32 {
        streams.programs.borrow()[0]
            .send(Ok(sandbox::terminal::TerminalEvent::Output(bytes::Bytes::from(
                vec![b'y'; 64 * 1024],
            ))))
            .expect("program");
    }
    tokio::time::sleep(Duration::from_millis(10)).await;

    fixture.client.shutdown_for_upgrade().await.expect("shutdown");

    streams.wait_for("terminate").await;
    streams.wait_for("kill").await;
}

#[tokio::test(flavor = "local")]
async fn a_command_keeps_its_output_and_error_apart_and_ends_with_its_code() {
    let (fixture, streams) = api_with_streams(FakeStreams::default());
    let command = fixture
        .client
        .exec("worker", vec!["cat".into()], true)
        .await
        .expect("exec");
    let (mut input, mut output) = command.split();

    input.input(bytes::Bytes::from_static(b"hello")).await.expect("input");
    assert_eq!(output.next().await.expect("output"), drew(b"hello"));
    input.end_of_input().await.expect("end of input");
    assert_eq!(
        output.next().await.expect("error output"),
        Output::ErrorBytes(bytes::Bytes::from_static(b"end of input"))
    );
    assert_eq!(output.next().await.expect("ended"), Output::Ended(Ended::Exited(3)));
    assert_eq!(streams.calls(), ["exec cat input=true"]);
}

#[tokio::test(flavor = "local")]
async fn a_command_without_input_refuses_what_only_input_or_a_terminal_takes() {
    let (fixture, streams) = api_with_streams(FakeStreams::default());
    for (refused, name) in [(Some(bytes::Bytes::from_static(b"x")), "input"), (None, "resize")] {
        let command = fixture
            .client
            .exec("worker", vec!["sleep".into(), "1".into()], false)
            .await
            .expect("exec");
        let (mut input, mut output) = command.split();
        assert_eq!(output.next().await.expect("output"), drew(b"sleep 1"));
        match refused {
            Some(bytes) => input.input(bytes).await.expect("input"),
            None => input.resize(terminal_size(24, 80)).await.expect("resize"),
        }
        assert_eq!(
            output.next().await.expect("ended"),
            Output::Ended(Ended::Error(format!(
                "the client sent a frame this stream does not take: {name}"
            )))
        );
    }
    assert_eq!(
        streams.calls(),
        [
            "exec sleep 1 input=false",
            "terminate",
            "exec sleep 1 input=false",
            "terminate"
        ]
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn closing_a_commands_connection_ends_the_command() {
    let (fixture, streams) = api_with_streams(FakeStreams::default());
    let command = fixture
        .client
        .exec("worker", vec!["cat".into()], true)
        .await
        .expect("exec");

    drop(command);

    streams.wait_for("terminate").await;
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn closing_a_commands_connection_ends_the_command_while_its_input_waits() {
    let (fixture, streams) = api_with_streams(FakeStreams {
        deaf: true,
        ..FakeStreams::default()
    });
    let command = fixture
        .client
        .exec("worker", vec!["sleep".into()], true)
        .await
        .expect("exec");
    let (mut input, output) = command.split();
    // More than the relay holds, so it stops reading the client.
    let piece = bytes::Bytes::from(vec![b'x'; 16 * 1024]);
    for _ in 0..8 {
        let sent = tokio::time::timeout(Duration::from_secs(1), input.input(piece.clone())).await;
        if sent.is_err() {
            break;
        }
    }

    drop((input, output));

    streams.wait_for("terminate").await;
}

#[tokio::test(flavor = "local")]
async fn a_command_that_leaves_its_input_unread_ends_with_its_code_over_agentds_socket() {
    let (fixture, streams) = api_with_streams(FakeStreams {
        deaf: true,
        ..FakeStreams::default()
    });
    let (client, _directory) = over_socket(&fixture).await;
    let command = client.exec("worker", vec!["head".into()], true).await.expect("exec");
    let (mut input, mut output) = command.split();
    // More than the relay holds, so agentd has input it never read when the command exits.
    let piece = bytes::Bytes::from(vec![b'x'; 16 * 1024]);
    for _ in 0..8 {
        if tokio::time::timeout(Duration::from_secs(1), input.input(piece.clone()))
            .await
            .is_err()
        {
            break;
        }
    }

    streams.commands.borrow()[0]
        .send(Ok(sandbox::execution::ExecutionEvent::Exited(
            sandbox::execution::ExitStatus { code: 3 },
        )))
        .expect("command");

    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Output::Ended(ended) = output.next().await? {
                return Ok::<_, Error>(ended);
            }
        }
    })
    .await
    .expect("the command's end within 5 s");
    assert_eq!(ended.expect("how the command ended"), Ended::Exited(3));
    drop(input);
}

#[tokio::test(flavor = "local")]
async fn a_connection_to_a_port_passes_on_each_end_over_agentds_socket() {
    use tokio::io::AsyncReadExt as _;
    let (fixture, _streams) = api_with_streams(FakeStreams::default());
    let (client, _directory) = over_socket(&fixture).await;
    let mut connection = client
        .dial("worker", DialTarget::Tcp { port: 8080 }, None)
        .await
        .expect("dial");

    connection.write_all(b"ping").await.expect("write");
    connection.shutdown().await.expect("end of what the client sends");
    let mut echoed = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), connection.read_to_end(&mut echoed))
        .await
        .expect("the guest's end within 5 s")
        .expect("read until the guest closes");

    assert_eq!(echoed, b"ping");
}

#[tokio::test(flavor = "local")]
async fn a_connection_to_a_port_carries_bytes_both_ways_and_its_end() {
    use tokio::io::AsyncReadExt as _;
    let (fixture, streams) = api_with_streams(FakeStreams::default());
    let mut connection = fixture
        .client
        .dial("worker", DialTarget::Tcp { port: 8080 }, None)
        .await
        .expect("dial");

    connection.write_all(b"GET / HTTP/1.0\r\n\r\n").await.expect("write");
    connection.shutdown().await.expect("end of what the client sends");
    let mut echoed = Vec::new();
    connection
        .read_to_end(&mut echoed)
        .await
        .expect("read until the guest closes");

    assert_eq!(echoed, b"GET / HTTP/1.0\r\n\r\n");
    let sandbox: ::sandbox::SandboxId = "00000000-0000-4000-8000-000000000001".parse().expect("a sandbox ID");
    drop(
        fixture
            .client
            .dial("worker", DialTarget::Tcp { port: 8080 }, Some(&sandbox))
            .await
            .expect("dial"),
    );
    assert_eq!(
        streams.calls(),
        [
            "dial worker:8080",
            "dial worker:8080 in 00000000-0000-4000-8000-000000000001"
        ]
    );
    let refused = fixture
        .client
        .dial("worker", DialTarget::Tcp { port: 9 }, None)
        .await
        .expect_err("nothing listens");
    assert!(refused.to_string().contains("nothing listens on port 9"), "{refused}");
    let error = fixture
        .client
        .dial("worker", DialTarget::Tcp { port: 0 }, None)
        .await
        .expect_err("port 0");
    assert!(
        matches!(&error, Error::Rpc(error) if error.is_invalid_params()),
        "{error:?}"
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_sign_in_keeps_its_credential_though_its_client_leaves_while_it_does() {
    use sandbox::terminal::TerminalEvent;
    let fixture = bundled::Fixture::with_internal_sign_ins(&["sign-in-github"]);
    let keeping = Rc::new(Notify::new());
    let streams = Rc::new(FakeStreams {
        keeping: Some(keeping.clone()),
        reads_its_agent: Some(fixture.control_plane.clone()),
        ..FakeStreams::default()
    });
    let api = api_serving(fixture.control_plane.clone(), None, Some(streams.clone()));
    let (ran, lease) = api.client.run_sign_in("sign-in-github").await.expect("sign-in agent");
    let agent = ran.agent.metadata.name;
    let keep = agent::sign_in::Keep::Github {
        login: "bots".into(),
        user: None,
    };
    let terminal = api
        .client
        .sign_in(&agent, keep, terminal_size(24, 80))
        .await
        .expect("sign in");
    let program = streams.programs.borrow()[0].clone();
    program
        .send(Ok(TerminalEvent::Output(bytes::Bytes::from_static(
            b"github_pat_FAKE_good",
        ))))
        .expect("program");
    program
        .send(Ok(TerminalEvent::Exited(sandbox::execution::ExitStatus { code: 0 })))
        .expect("program");

    // As when agentctl exits, which closes both the stream and its lease on the agent.
    drop((terminal, lease));
    streams.wait_for("kill").await;
    // Past the time agentd gives a program it killed, after which it stops relaying it.
    tokio::time::sleep(Duration::from_secs(10)).await;
    let error = api
        .client
        .shutdown_for_upgrade()
        .await
        .expect_err("a sign-in being kept blocks an upgrade");
    assert!(
        error.to_string().contains(&format!("agent/{agent} (signing in)")),
        "{error}"
    );
    keeping.notify_one();
    tokio::time::sleep(Duration::from_millis(10)).await;

    assert!(
        matches!(streams.kept.borrow().as_slice(), [Ended::SignedIn(_)]),
        "{:?}",
        streams.kept.borrow()
    );
    let gone = fixture.control_plane.get(&agent).await;
    assert!(
        gone.as_ref()
            .map_or(true, |agent| agent.metadata.deletion_timestamp.is_some()),
        "the sign-in agent is deleted once kept: {gone:?}"
    );
    api.client
        .shutdown_for_upgrade()
        .await
        .expect("nothing holds the upgrade back once the sign-in is kept");
}

#[tokio::test(flavor = "local")]
async fn a_sign_in_keeps_its_credential_in_agentd_and_says_what_it_kept() {
    use agent::sign_in::{Keep, Kept};
    use sandbox::terminal::TerminalEvent;
    let fixture = bundled::Fixture::with_internal_sign_ins(&["sign-in-github", "sign-in-codex"]);
    let streams = Rc::new(FakeStreams::default());
    let api = api_serving(fixture.control_plane.clone(), None, Some(streams.clone()));
    let (ran, _lease) = api.client.run_sign_in("sign-in-github").await.expect("sign-in agent");
    let agent = ran.agent.metadata.name;
    let keep = |login: &str| Keep::Github {
        login: login.into(),
        user: None,
    };

    for (index, (shown, ended)) in [
        (
            "github_pat_FAKE_good",
            Ended::SignedIn(Kept::Account(agent::accounts::Login::Github(agent::github::Login {
                account: github_account("bots"),
                missing_scopes: Vec::new(),
            }))),
        ),
        (
            "github_pat_FAKE_bad",
            Ended::NotKept("GitHub rejected the token".into()),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let terminal = api
            .client
            .sign_in(&agent, keep("bots"), terminal_size(24, 80))
            .await
            .expect("sign in");
        let (_input, mut output) = terminal.split();
        let program = streams.programs.borrow()[index].clone();
        program
            .send(Ok(TerminalEvent::Output(bytes::Bytes::from_static(shown.as_bytes()))))
            .expect("program");
        program
            .send(Ok(TerminalEvent::Exited(sandbox::execution::ExitStatus { code: 0 })))
            .expect("program");
        assert_eq!(
            output.next().await.expect("output"),
            Output::Bytes(bytes::Bytes::from_static(shown.as_bytes()))
        );
        assert_eq!(output.next().await.expect("ended"), Output::Ended(ended));
    }
    assert_eq!(
        streams.calls(),
        [
            "start 24x80",
            &format!("sign in to sign-in-github in {agent}"),
            "start 24x80",
            &format!("sign in to sign-in-github in {agent}"),
        ]
    );

    let (codex, _lease) = api.client.run_sign_in("sign-in-codex").await.expect("sign-in agent");
    let error = api
        .client
        .sign_in(&codex.agent.metadata.name, keep("bots"), terminal_size(24, 80))
        .await
        .expect_err("another sign-in's agent");
    assert!(
        error
            .to_string()
            .contains(r#"is not a sign-in agent run from "sign-in-github""#),
        "{error}"
    );
    let error = api
        .client
        .sign_in("missing", keep("bots"), terminal_size(24, 80))
        .await
        .expect_err("no such agent");
    assert!(matches!(&error, Error::Rpc(error) if error.code == -32004), "{error:?}");
    assert_eq!(streams.calls().len(), 4, "no other sign-in started");
}

/// Answers each request on a local port with the next of `bodies`, as JSON with status 200, and the last one again
/// after them, so device sign-ins never reach the real GitHub. Returns the base URL.
async fn fake_github(bodies: Vec<&'static str>) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    tokio::task::spawn_local(async move {
        let mut answered = 0;
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = [0_u8; 4096];
            let _read = stream.read(&mut request).await;
            let body = bodies[answered.min(bodies.len() - 1)];
            answered += 1;
            let _written = stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
        }
    });
    base
}

#[tokio::test(flavor = "local")]
async fn a_device_sign_in_runs_in_agentd_without_an_agent_and_keeps_the_token_once_confirmed() {
    use agent::sign_in::Kept;
    let github = agent::github::device::Endpoints {
        github: fake_github(vec![
            r#"{"device_code":"DEVICE","user_code":"ABCD-1234","verification_uri":"https://github.com/login/device","expires_in":900,"interval":0}"#,
            r#"{"access_token":"ghu_FAKE_good"}"#,
        ])
        .await,
        api: fake_github(vec![r#"{"login":"bots-bot","id":42,"name":"Bots","email":"bots@example.com"}"#]).await,
    };
    let fixture = bundled::Fixture::new();
    let streams = Rc::new(FakeStreams::default());
    let api = api_serving_github(fixture.control_plane.clone(), None, Some(streams.clone()), Some(github));

    let terminal = api
        .client
        .device_sign_in("bots", None, "Iv23liFAKE", terminal_size(24, 80))
        .await
        .expect("sign in");
    let (mut input, mut output) = terminal.split();
    let mut shown = String::new();
    while !shown.ends_with("[y/N] ") {
        match output.next().await.expect("output") {
            Output::Bytes(bytes) => shown.push_str(&String::from_utf8_lossy(&bytes)),
            other => panic!("{other:?} after {shown}"),
        }
    }
    assert!(shown.contains("ABCD-1234"), "{shown}");
    assert!(shown.contains("https://github.com/login/device"), "{shown}");
    assert!(!shown.contains("ghu_FAKE_good"), "the token is never shown: {shown}");
    input.input(bytes::Bytes::from_static(b"y\r")).await.expect("typed");
    let ended = loop {
        match output.next().await.expect("output") {
            Output::Bytes(_) => {}
            Output::Ended(ended) => break ended,
            other @ Output::ErrorBytes(_) => panic!("{other:?}"),
        }
    };
    assert_eq!(
        ended,
        Ended::SignedIn(Kept::Account(agent::accounts::Login::Github(agent::github::Login {
            account: github_account("bots"),
            missing_scopes: Vec::new(),
        })))
    );
    assert!(streams.calls().is_empty(), "no sign-in agent ran");

    let error = api
        .client
        .device_sign_in("bots", None, " ", terminal_size(24, 80))
        .await
        .expect_err("refused");
    assert!(error.to_string().contains("the app's client ID is required"), "{error}");
}

#[tokio::test(flavor = "local")]
async fn device_sign_ins_are_limited_and_hold_an_upgrade_back_until_they_end() {
    // Every sign-in waits for its approval, as none polls before the test ends.
    let code = r#"{"device_code":"DEVICE","user_code":"ABCD-1234","verification_uri":"https://github.com/login/device","expires_in":900,"interval":600}"#;
    let github = agent::github::device::Endpoints {
        github: fake_github(vec![code]).await,
        api: fake_github(vec!["{}"]).await,
    };
    let fixture = bundled::Fixture::new();
    let streams = Rc::new(FakeStreams::default());
    let api = api_serving_github(fixture.control_plane.clone(), None, Some(streams), Some(github));
    let sign_in = |login: &'static str| {
        api.client
            .device_sign_in(login, None, "Iv23liFAKE", terminal_size(24, 80))
    };
    let cancel = async |terminal: agent::control_api::RemoteProgram| {
        let (mut input, mut output) = terminal.split();
        input.input(bytes::Bytes::from_static(b"\x03")).await.expect("typed");
        while !matches!(output.next().await.expect("output"), Output::Ended(_)) {}
    };

    let mut running = Vec::new();
    for login in ["bots", "Bots", "other", "third"] {
        running.push(sign_in(login).await.expect("within the limit"));
    }
    let error = sign_in("fifth").await.expect_err("over the limit");
    assert!(error.to_string().contains("the most it allows"), "{error}");

    // The first of two that keep the same login, which the second still holds.
    cancel(running.remove(0)).await;
    let error = api.client.shutdown_for_upgrade().await.expect_err("sign-ins run");
    for login in ["bots", "other", "third"] {
        assert!(
            error.to_string().contains(&format!("github/{login} (signing in)")),
            "{error}"
        );
    }
    running.push(sign_in("fifth").await.expect("a place is free again"));

    for terminal in running {
        cancel(terminal).await;
    }
    api.client
        .shutdown_for_upgrade()
        .await
        .expect("nothing holds the upgrade back once every sign-in has ended");
}
