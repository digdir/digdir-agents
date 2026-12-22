#![allow(clippy::expect_used, clippy::panic)]

use crate::support;

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

use agent::{
    AgentId, Condition, ConditionStatus, Error, Recheck, Status,
    control_plane::{AgentRecord, AgentStore as _, Convergence, WaitPolicy},
    local::home::ControlPlaneHome,
    persistence,
    resources::Changes,
    sandbox::{
        Assignment as SandboxAssignment, PlatformAdapter, PlatformSetup, Provider, ProviderEnsureOutcome, ProviderId,
    },
    sessions::{NewSession, Reconcile, SessionId, SessionName, SessionReports as _, SessionRequest, SessionStore as _},
};
use sandbox::{
    EnsureSandboxRequest, LocalFuture, Platform, SandboxHandle, SandboxService,
    execution::{ExecutionEvent, ExitStatus, Program},
    memory as sandbox_memory,
    network::{NetworkEndpointSelection, PacketMedium},
};
use tempfile::TempDir;
use tokio::sync::Notify;

struct BlockingReconcile {
    slow: SessionId,
    slow_calls: Rc<Cell<usize>>,
    active_slow: Rc<Cell<usize>>,
    started: Rc<Notify>,
    release: Rc<Notify>,
}

fn is_session_observation(spec: &sandbox::execution::ExecutionSpec) -> bool {
    matches!(
        spec.program(),
        Program::Command { executable, args }
            if executable.as_str() == "/bin/sh"
                && args.iter().any(|argument| argument.contains("session_activity"))
    )
}

struct BlockingAgentReady {
    database: persistence::Database,
    started: Rc<Notify>,
    release: Rc<Notify>,
}

impl Reconcile<AgentId> for BlockingAgentReady {
    fn reconcile(&self, id: AgentId) -> LocalFuture<'_, Result<Recheck, Error>> {
        Box::pin(async move {
            self.started.notify_one();
            self.release.notified().await;
            let record = self.database.get(id).await?;
            self.database
                .update_status(
                    id,
                    record.agent.metadata.generation,
                    Status::observed(
                        record.agent.metadata.generation,
                        Some(SandboxAssignment::Materialized {
                            provider: ProviderId::new("memory")?,
                            id: "3f978c33-4d43-4ea4-b58d-10b90ef166af"
                                .parse()
                                .map_err(|error| Error::Database(format!("test sandbox ID: {error}")))?,
                            harnesses: record.agent.spec.harnesses.iter().map(|i| i.kind).collect(),
                            skills: std::collections::BTreeMap::new(),
                            logins: std::collections::BTreeMap::new(),
                        }),
                        vec![Condition {
                            kind: "Ready".into(),
                            status: ConditionStatus::True,
                            reason: "SandboxReady".into(),
                            message: String::new(),
                            last_transition_time: None,
                        }],
                    ),
                )
                .await
                .map(|_| Recheck::Periodically)
        })
    }
}

struct MarkSessionReady(persistence::Database);

struct NoopAgentReconcile;

impl Reconcile<AgentId> for NoopAgentReconcile {
    fn reconcile(&self, _id: AgentId) -> LocalFuture<'_, Result<Recheck, Error>> {
        Box::pin(async { Ok(Recheck::Periodically) })
    }
}

impl Reconcile<SessionId> for MarkSessionReady {
    fn reconcile(&self, id: SessionId) -> LocalFuture<'_, Result<Recheck, Error>> {
        Box::pin(async move {
            self.0
                .update_session_lifecycle(id, agent::sessions::Lifecycle::running(), 0)
                .await
                .map(|()| Recheck::Periodically)
        })
    }
}

struct NoopPlatform;

impl PlatformAdapter for NoopPlatform {
    fn supports(&self, platform: &Platform) -> bool {
        platform.os == "linux"
    }

    fn setup<'a>(
        &'a self,
        _record: &'a AgentRecord,
        _sandbox: &'a SandboxHandle,
        _harnesses: &'a [agent::Harness],
        _accounts: &'a agent::sandbox::AccountSetup,
        _steps: &'a sandbox::SandboxProgress,
    ) -> LocalFuture<'a, Result<PlatformSetup, Error>> {
        Box::pin(async { Ok(PlatformSetup::default()) })
    }
}

struct MemoryProvider {
    id: ProviderId,
    service: SandboxService,
}

impl Provider for MemoryProvider {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    fn supports<'a>(&'a self, _record: &'a AgentRecord) -> LocalFuture<'a, Result<bool, Error>> {
        Box::pin(async { Ok(true) })
    }

    fn ensure<'a>(
        &'a self,
        record: &'a AgentRecord,
        environment: std::collections::BTreeMap<String, String>,
        _progress: sandbox::ProgressReporter,
    ) -> LocalFuture<'a, Result<ProviderEnsureOutcome, Error>> {
        Box::pin(async move {
            let spec = record
                .agent
                .spec
                .sandbox
                .resolve_from(&record.source_directory, &Platform::native("linux").architecture)
                .expect("Sandbox spec");
            let sandbox = self
                .service
                .ensure(&EnsureSandboxRequest::new(record.sandbox_name()?, spec).with_environment(environment))
                .await
                .map_err(Error::from)?;
            Ok(ProviderEnsureOutcome {
                sandbox,
                logins: std::collections::BTreeMap::new(),
                nested_sandboxes: None,
                runtime_restarted: false,
                harnesses: record
                    .agent
                    .spec
                    .harnesses
                    .iter()
                    .map(|installation| installation.kind)
                    .collect(),
                accounts: agent::sandbox::AccountSetup::default(),
            })
        })
    }

    fn open<'a>(
        &'a self,
        record: &'a AgentRecord,
        id: &'a sandbox::SandboxId,
    ) -> LocalFuture<'a, Result<SandboxHandle, Error>> {
        Box::pin(async move {
            self.service
                .open(id, record.agent.spec.sandbox.resolved_retention_policy())
                .await
                .map_err(Error::from)
        })
    }

    fn root_filesystem_usage<'a>(
        &'a self,
        id: &'a sandbox::SandboxId,
    ) -> LocalFuture<'a, Result<sandbox::RootFilesystemUsage, Error>> {
        Box::pin(async move { self.service.root_filesystem_usage(id).await.map_err(Error::from) })
    }

    fn stop<'a>(&'a self, record: &'a AgentRecord) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(async move { self.service.stop(&record.sandbox_name()?).await.map_err(Error::from) })
    }

    fn kill<'a>(&'a self, record: &'a AgentRecord) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(async move { self.service.kill(&record.sandbox_name()?).await.map_err(Error::from) })
    }

    fn release<'a>(&'a self, record: &'a AgentRecord) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            self.service
                .release(
                    &record.sandbox_name()?,
                    record.agent.spec.sandbox.resolved_retention_policy(),
                )
                .await
                .map_err(Error::from)
        })
    }

    fn ensure_volume(
        &self,
        request: sandbox::volume::EnsureVolumeRequest,
        progress: sandbox::ProgressReporter,
    ) -> LocalFuture<'_, Result<sandbox::volume::Volume, Error>> {
        Box::pin(async move { Ok(self.service.ensure_volume(request).forward(&progress).await?) })
    }

    fn find_volume<'a>(
        &'a self,
        name: &'a sandbox::volume::VolumeName,
    ) -> LocalFuture<'a, Result<sandbox::volume::Volume, Error>> {
        Box::pin(async move { Ok(self.service.find_volume(name).await?) })
    }

    fn delete_volume<'a>(&'a self, id: &'a sandbox::volume::VolumeId) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(async move { Ok(self.service.delete_volume(id).await?) })
    }

    fn host_disk(&self) -> LocalFuture<'_, Result<Option<agent::local::disk::DiskSpace>, Error>> {
        Box::pin(async { Ok(None) })
    }
}

impl Reconcile<SessionId> for BlockingReconcile {
    fn reconcile(&self, id: SessionId) -> LocalFuture<'_, Result<Recheck, Error>> {
        Box::pin(async move {
            if id == self.slow {
                assert_eq!(self.active_slow.replace(self.active_slow.get() + 1), 0);
                let call = self.slow_calls.get() + 1;
                self.slow_calls.set(call);
                if call == 1 {
                    self.started.notify_one();
                    self.release.notified().await;
                }
                self.active_slow.set(0);
            }
            Ok(Recheck::Periodically)
        })
    }
}

fn ready_record(name: &str, id: AgentId) -> AgentRecord {
    let mut resource = support::agent(name);
    resource.metadata.generation = 1;
    resource.status = Status::observed(
        1,
        Some(SandboxAssignment::Materialized {
            provider: ProviderId::new("memory").expect("Provider ID"),
            id: "3f978c33-4d43-4ea4-b58d-10b90ef166af".parse().expect("Sandbox ID"),
            harnesses: resource.spec.harnesses.iter().map(|i| i.kind).collect(),
            skills: std::collections::BTreeMap::new(),
            logins: std::collections::BTreeMap::new(),
        }),
        vec![Condition {
            kind: "Ready".into(),
            status: ConditionStatus::True,
            reason: "SandboxReady".into(),
            message: String::new(),
            last_transition_time: None,
        }],
    );
    AgentRecord {
        id,
        source_directory: PathBuf::from("/source"),
        manifest_path: None,
        env_file: None,
        agent: resource,
        optional_mount_sources: std::collections::BTreeMap::new(),
        volume_revisions: std::collections::BTreeMap::new(),
        origin: agent::Origin::Local,
        lifetime: agent::Lifetime::UntilDeleted,
        bindings: std::collections::BTreeMap::new(),
        exposed_files: std::collections::BTreeSet::new(),
    }
}

/// A throwaway sandbox service and tmux runtime for session service tests that
/// never reach the runtime (they resolve with `WaitPolicy::FirstPass`).
fn unused_sandboxes() -> Rc<agent::sandbox::Service> {
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider: Rc<dyn Provider> = Rc::new(MemoryProvider {
        id: ProviderId::new("memory").expect("Provider ID"),
        service: SandboxService::new(backend),
    });
    Rc::new(
        agent::sandbox::Service::new([provider], [Rc::new(NoopPlatform) as Rc<dyn PlatformAdapter>])
            .expect("Agent sandbox service"),
    )
}

fn tmux_runtime() -> Rc<dyn agent::sessions::SessionRuntime> {
    Rc::new(agent::sessions::Tmux)
}

/// A scripted session runtime: records deliveries and launches, serves a
/// conversation the test appends to.
struct FakeRuntime {
    /// Whether the harness process is present; a launch is expected when it is not.
    present: Cell<bool>,
    fail_observe_once: Cell<bool>,
    attached: Cell<bool>,
    stop_calls: Cell<usize>,
    fail_stop_once: Cell<bool>,
    stops_failing: Cell<bool>,
    /// Seconds since the harness's last terminal or transcript activity.
    idle_seconds: Cell<u64>,
    fail_start: Cell<bool>,
    delivery_delay: Cell<Duration>,
    fail_transcript: Cell<bool>,
    /// How many of the next reads of the conversation fail.
    failed_reads: Cell<u32>,
    delivered: Notify,
    hold_completion: Cell<bool>,
    release_completion: Notify,
    ready_without_report: Cell<bool>,
    fail_input_ready_once: Cell<bool>,
    launch_started: Notify,
    /// Holds the next observation until `release_observe`, after `observe_started`.
    hold_observe: Cell<bool>,
    observe_started: Notify,
    release_observe: Notify,
    conversation: RefCell<Vec<agent::sessions::Turn>>,
    /// What the conversation shows that no report says.
    conversation_signals: Cell<agent::sessions::TurnSignals>,
    /// The prompts the conversation was marked for, and how many by the time of the last delivery.
    marks: RefCell<Vec<String>>,
    marks_at_delivery: Cell<Option<usize>>,
    sent: RefCell<Vec<String>>,
    launches: RefCell<Vec<(Option<String>, Option<String>)>>,
    launch_tokens: RefCell<Vec<agent::sessions::LaunchToken>>,
    /// The sessions a terminal was started for.
    terminals: RefCell<Vec<String>>,
}

impl Default for FakeRuntime {
    fn default() -> Self {
        Self {
            present: Cell::new(true),
            fail_observe_once: Cell::new(false),
            attached: Cell::new(false),
            stop_calls: Cell::new(0),
            fail_stop_once: Cell::new(false),
            stops_failing: Cell::new(false),
            idle_seconds: Cell::new(0),
            fail_start: Cell::new(false),
            delivery_delay: Cell::new(Duration::ZERO),
            fail_transcript: Cell::new(false),
            failed_reads: Cell::new(0),
            delivered: Notify::new(),
            hold_completion: Cell::new(false),
            release_completion: Notify::new(),
            ready_without_report: Cell::new(false),
            fail_input_ready_once: Cell::new(false),
            launch_started: Notify::new(),
            hold_observe: Cell::new(false),
            observe_started: Notify::new(),
            release_observe: Notify::new(),
            conversation: RefCell::default(),
            conversation_signals: Cell::default(),
            marks: RefCell::new(Vec::new()),
            marks_at_delivery: Cell::new(None),
            sent: RefCell::default(),
            launches: RefCell::default(),
            launch_tokens: RefCell::default(),
            terminals: RefCell::default(),
        }
    }
}

fn user_turn(text: &str) -> agent::sessions::Turn {
    agent::sessions::Turn {
        messages: vec![agent::sessions::Message {
            role: agent::sessions::Role::User,
            parts: vec![agent::sessions::Part::Text { text: text.into() }],
        }],
    }
}

fn assistant_text(text: &str) -> agent::sessions::Message {
    agent::sessions::Message {
        role: agent::sessions::Role::Assistant,
        parts: vec![agent::sessions::Part::Text { text: text.into() }],
    }
}

impl agent::sessions::SessionRuntime for FakeRuntime {
    fn observe<'a>(
        &'a self,
        _session: &'a agent::sessions::Session,
        _sandbox: &'a SandboxHandle,
    ) -> LocalFuture<'a, Result<agent::sessions::Observation, Error>> {
        if self.fail_observe_once.replace(false) {
            return Box::pin(async { Err(Error::Session("injected observation failure".into())) });
        }
        let hold = self.hold_observe.replace(false);
        Box::pin(async move {
            if hold {
                self.observe_started.notify_one();
                self.release_observe.notified().await;
            }
            Ok(if self.present.get() {
                agent::sessions::Observation::Alive {
                    attached: self.attached.get(),
                    idle_seconds: self.idle_seconds.get(),
                }
            } else {
                agent::sessions::Observation::Missing
            })
        })
    }

    fn start<'a>(
        &'a self,
        _session: &'a agent::sessions::Session,
        _sandbox: &'a SandboxHandle,
        _context: agent::sessions::LaunchContext<'a>,
        token: &'a agent::sessions::LaunchToken,
        resume: Option<&'a str>,
        initial_prompt: Option<&'a str>,
    ) -> LocalFuture<'a, Result<(), Error>> {
        self.launches
            .borrow_mut()
            .push((resume.map(str::to_owned), initial_prompt.map(str::to_owned)));
        self.launch_tokens.borrow_mut().push(token.clone());
        self.launch_started.notify_one();
        let fail = self.fail_start.get();
        self.present.set(!fail);
        Box::pin(async move {
            if fail {
                Err(Error::Session("injected uncertain launch".into()))
            } else {
                Ok(())
            }
        })
    }

    fn stop<'a>(
        &'a self,
        _session: &'a agent::sessions::Session,
        _sandbox: &'a SandboxHandle,
    ) -> LocalFuture<'a, Result<(), Error>> {
        self.stop_calls.set(self.stop_calls.get() + 1);
        if self.fail_stop_once.replace(false) || self.stops_failing.get() {
            return Box::pin(async { Err(Error::Session("injected stop failure".into())) });
        }
        self.present.set(false);
        Box::pin(async { Ok(()) })
    }

    /// Ready, as the tmux runtime is, once the launch has reported anything, without its grace.
    /// Before that, as `ready_without_report` says, as a screen would.
    fn input_ready<'a>(
        &'a self,
        session: &'a agent::sessions::Session,
        _sandbox: &'a SandboxHandle,
    ) -> LocalFuture<'a, Result<bool, Error>> {
        if self.fail_input_ready_once.replace(false) {
            return Box::pin(async { Err(Error::Session("injected readiness failure".into())) });
        }
        let activity = &session.status.reported.activity;
        let reported = activity.phase == agent::sessions::Phase::Ready
            || activity.blocked.is_some()
            || activity.last_event_at.is_some();
        Box::pin(async move { Ok(reported || self.ready_without_report.get()) })
    }

    fn prompt<'a>(
        &'a self,
        _session: &'a agent::sessions::Session,
        _sandbox: &'a SandboxHandle,
        prompt: &'a str,
    ) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            tokio::time::sleep(self.delivery_delay.get()).await;
            self.marks_at_delivery.set(Some(self.marks.borrow().len()));
            self.sent.borrow_mut().push(prompt.to_owned());
            self.conversation.borrow_mut().push(user_turn(prompt));
            self.delivered.notify_one();
            if self.hold_completion.get() {
                self.release_completion.notified().await;
            }
            Ok(())
        })
    }

    fn turns<'a>(
        &'a self,
        _session: &'a agent::sessions::Session,
        _sandbox: &'a SandboxHandle,
        last: Option<usize>,
    ) -> LocalFuture<'a, Result<Vec<agent::sessions::Turn>, Error>> {
        let mut turns = self.conversation.borrow().clone();
        if let Some(last) = last
            && turns.len() > last
        {
            turns.drain(0..turns.len() - last);
        }
        Box::pin(async move {
            if self.fail_transcript.get() {
                return Err(Error::Session("transcript unavailable".into()));
            }
            Ok(turns)
        })
    }

    fn mark_conversation<'a>(
        &'a self,
        _session: &'a agent::sessions::Session,
        _sandbox: &'a SandboxHandle,
        prompt: &'a str,
    ) -> LocalFuture<'a, Result<agent::sessions::ConversationMark, Error>> {
        self.marks.borrow_mut().push(prompt.to_owned());
        Box::pin(async { Ok(agent::sessions::ConversationMark::default()) })
    }

    fn follow_conversation<'a>(
        &'a self,
        _session: &'a agent::sessions::Session,
        _sandbox: &'a SandboxHandle,
        _mark: &'a mut agent::sessions::ConversationMark,
    ) -> LocalFuture<'a, Result<agent::sessions::TurnSignals, Error>> {
        Box::pin(async move {
            let failed = self.failed_reads.get();
            if self.fail_transcript.get() || failed > 0 {
                self.failed_reads.set(failed.saturating_sub(1));
                return Err(Error::Session("transcript unavailable".into()));
            }
            Ok(self.conversation_signals.get())
        })
    }

    fn terminal<'a>(
        &'a self,
        session: &'a agent::sessions::Session,
        sandbox: &'a SandboxHandle,
        size: sandbox::terminal::TerminalSize,
    ) -> LocalFuture<'a, Result<sandbox::terminal::StartedTerminalExecution, Error>> {
        self.terminals.borrow_mut().push(session.name.to_string());
        let spec = sandbox::execution::ExecutionSpec::command(sandbox::SandboxPath::new("/usr/bin/tmux"), []);
        let request = sandbox::terminal::StartTerminalExecutionRequest::new(spec, size);
        Box::pin(async move { Ok(sandbox.start_terminal_execution(request).await?) })
    }
}

/// A database, a materialized memory sandbox for agent `worker`, and one
/// Running session `s1` launched with `token`; with `started`, its harness has
/// already reported its start (native ID and conversation location).
/// The agent's materialized assignment, observing exactly these harnesses.
fn observing(record: &AgentRecord, harnesses: &[agent::Harness]) -> SandboxAssignment {
    let Some(SandboxAssignment::Materialized { provider, id, .. }) = &record.agent.status.sandbox else {
        panic!("the fixture agent has a materialized sandbox");
    };
    SandboxAssignment::Materialized {
        provider: provider.clone(),
        id: id.clone(),
        harnesses: harnesses.to_vec(),
        skills: std::collections::BTreeMap::new(),
        logins: std::collections::BTreeMap::new(),
    }
}

/// Observes every declared harness, as a convergence with all host logins present would.
fn observe_all_harnesses(record: &mut AgentRecord) {
    let declared = record
        .agent
        .spec
        .harnesses
        .iter()
        .map(|installation| installation.kind)
        .collect();
    if let Some(SandboxAssignment::Materialized { harnesses, .. }) = &mut record.agent.status.sandbox {
        *harnesses = declared;
    }
}

async fn running_session(
    directory: &TempDir,
    token: &str,
    started: bool,
) -> (
    persistence::Database,
    Rc<agent::sandbox::Service>,
    agent::sessions::Session,
) {
    let database = persistence::Database::open(&directory.path().join("agent.db")).expect("database");
    let agent_id = "38f41de4-6ff7-4679-ae46-678bc61e4dcb".parse().expect("Agent ID");
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider_service =
        SandboxService::new(backend).with_network_backend(Rc::new(sandbox_memory::NetworkBackend::for_endpoint(
            "memory",
            NetworkEndpointSelection::Packet(PacketMedium::Ethernet),
        )));
    let mut record = ready_record("worker", agent_id);
    let spec = record
        .agent
        .spec
        .sandbox
        .resolve_from(&record.source_directory, &Platform::native("linux").architecture)
        .expect("Sandbox spec");
    let sandbox = provider_service
        .ensure(&EnsureSandboxRequest::new(
            record.sandbox_name().expect("Sandbox name"),
            spec,
        ))
        .await
        .expect("materialized sandbox");
    record.agent.status.sandbox = Some(SandboxAssignment::Materialized {
        provider: ProviderId::new("memory").expect("Provider ID"),
        id: sandbox.id().clone(),
        harnesses: Vec::new(),
        skills: std::collections::BTreeMap::new(),
        logins: std::collections::BTreeMap::new(),
    });
    observe_all_harnesses(&mut record);
    database.put(record, 0).await.expect("Agent");
    let provider: Rc<dyn Provider> = Rc::new(MemoryProvider {
        id: ProviderId::new("memory").expect("Provider ID"),
        service: provider_service,
    });
    let sandboxes = Rc::new(
        agent::sandbox::Service::new([provider], [Rc::new(NoopPlatform) as Rc<dyn PlatformAdapter>])
            .expect("Agent sandbox service"),
    );
    let session = database
        .ensure_session(
            "worker",
            &SessionName::new("s1").expect("name"),
            NewSession::for_harness(agent::Harness::ClaudeCode),
        )
        .await
        .expect("Session");
    let activation = database.activate_session(session.id).await.expect("activate");
    database
        .update_session_lifecycle(session.id, agent::sessions::Lifecycle::running(), activation)
        .await
        .expect("running");
    database
        .record_session_launch(
            session.id,
            agent::sessions::LaunchRecord {
                token: token.parse().expect("launch token"),
                sandbox: sandbox.id().to_string(),
                launched_at: time::OffsetDateTime::now_utc().unix_timestamp(),
                attempts: 1,
            },
        )
        .await
        .expect("launch bookkeeping");
    if started {
        let token: agent::sessions::LaunchToken = token.parse().expect("launch token");
        database
            .apply_reported_evidence(
                session.id,
                &token,
                uuid::Uuid::new_v4(),
                agent::sessions::Evidence::Started {
                    conversation: "native-0".into(),
                    transcript: Some("/home/agent/conversation.jsonl".into()),
                },
                time::OffsetDateTime::now_utc() - time::Duration::seconds(5),
            )
            .await
            .expect("start report");
    }
    let session = database.get_session(session.id).await.expect("Session");
    (database, sandboxes, session)
}

async fn resume_fixture(
    directory: &TempDir,
    token: &str,
) -> (
    persistence::Database,
    Rc<FakeRuntime>,
    Rc<agent::sessions::Reconciler>,
    agent::sessions::Session,
) {
    let (database, sandboxes, session) = running_session(directory, token, true).await;
    database
        .reset_session_launch_attempts(session.id)
        .await
        .expect("reset backoff");
    let runtime = Rc::new(FakeRuntime::default());
    runtime.present.set(false);
    let reconciler = Rc::new(agent::sessions::Reconciler::new(
        Rc::new(database.clone()),
        Rc::new(agent::sessions::AgentSandboxes::new(
            Rc::new(database.clone()),
            sandboxes,
        )),
        runtime.clone(),
        "http://platform-api".into(),
    ));
    (database, runtime, reconciler, session)
}

async fn interrupt_resume_after_start(
    database: &persistence::Database,
    runtime: &FakeRuntime,
    reconciler: &Rc<agent::sessions::Reconciler>,
    session: &agent::sessions::Session,
) {
    let reconciling = {
        let reconciler = reconciler.clone();
        let id = session.id;
        tokio::task::spawn_local(async move { reconciler.reconcile(id).await })
    };
    runtime.launch_started.notified().await;
    let token = runtime.launch_tokens.borrow().last().expect("launch token").clone();
    database
        .apply_reported_evidence(
            session.id,
            &token,
            uuid::Uuid::new_v4(),
            agent::sessions::Evidence::Started {
                conversation: "native-0".into(),
                transcript: Some("/home/agent/conversation.jsonl".into()),
            },
            time::OffsetDateTime::now_utc() - time::Duration::seconds(5),
        )
        .await
        .expect("resumed start report");
    reconciling.abort();
    reconciling.await.expect_err("reconciliation interrupted");
}

#[tokio::test(flavor = "local")]
#[allow(clippy::too_many_lines)]
async fn prompt_waits_for_completion_and_turns_are_read_separately() {
    const TOKEN: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, true).await;
    let session_store: Rc<dyn agent::sessions::SessionStore> = Rc::new(database.clone());
    let agent_store: Rc<dyn agent::control_plane::AgentStore> = Rc::new(database.clone());
    let runtime = Rc::new(FakeRuntime::default());
    // An earlier exchange the hook counter never saw (it was folded before a
    // relaunch); it remains available through the separate turns operation.
    let mut earlier = user_turn("earlier prompt");
    earlier.messages.push(assistant_text("earlier answer"));
    runtime.conversation.borrow_mut().push(earlier);
    let (agent_controller, agent_wakeup) = agent::control_plane::Controller::new(
        agent_store.clone(),
        Rc::new(NoopAgentReconcile),
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected agent reconciliation error: {error}")),
    );
    let (session_controller, session_wakeup) = agent::sessions::Controller::new(
        session_store.clone(),
        Rc::new(MarkSessionReady(database.clone())),
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected session reconciliation error: {error}")),
    );
    let agent_task = tokio::task::spawn_local(agent_controller.run());
    let session_task = tokio::task::spawn_local(session_controller.run());
    let service = Rc::new(agent::sessions::Service::new(
        session_store.clone(),
        Rc::new(agent::sessions::AgentSandboxes::new(agent_store.clone(), sandboxes)),
        runtime.clone(),
        Convergence::new(agent_wakeup, agent_store, Changes::new()),
        session_wakeup,
    ));
    let name = SessionName::new("s1").expect("name");

    let sending_service = service.clone();
    let sending_name = name.clone();
    let delivered = runtime.delivered.notified();
    let send = tokio::task::spawn_local(async move {
        sending_service
            .prompt(
                "worker",
                &sending_name,
                "do the thing",
                true,
                Some(Duration::from_secs(10)),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), delivered)
        .await
        .expect("prompt delivery");
    assert_eq!(runtime.sent.borrow().as_slice(), ["do the thing"]);
    assert!(
        !send.is_finished(),
        "the wait blocks until the harness reports the turn complete"
    );

    // The harness works, then reports the turn complete through the hook; the
    // Platform API folds it durably for the service to poll.
    let token: agent::sessions::LaunchToken = TOKEN.parse().expect("token");
    database
        .apply_reported_evidence(
            session.id,
            &token,
            uuid::Uuid::new_v4(),
            agent::sessions::Evidence::Working { turn: None },
            time::OffsetDateTime::now_utc(),
        )
        .await
        .expect("fold");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!send.is_finished(), "working is not done");
    runtime
        .conversation
        .borrow_mut()
        .last_mut()
        .expect("the sent turn")
        .messages
        .push(assistant_text("did the thing"));
    database
        .apply_reported_evidence(
            session.id,
            &token,
            uuid::Uuid::new_v4(),
            agent::sessions::Evidence::TurnEnded {
                turn: None,
                outcome: agent::sessions::Outcome::Completed,
            },
            time::OffsetDateTime::now_utc(),
        )
        .await
        .expect("fold");

    send.await.expect("send task").expect("turn completed");

    // Without wait the delivery returns immediately and reads nothing.
    service
        .prompt("worker", &name, "and another", false, None)
        .await
        .expect("send");
    assert_eq!(runtime.sent.borrow().last().map(String::as_str), Some("and another"));

    agent_task.abort();
    session_task.abort();
}

#[tokio::test(flavor = "local")]
async fn prompt_wait_reports_a_failed_session_instead_of_hanging() {
    let directory = TempDir::new().expect("temporary directory");
    let harness = ServiceHarness::start(&directory, "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee").await;
    let mut waiting = harness.prompt("do the thing");
    harness.await_delivery(&mut waiting).await;
    // No activity report arrives. The wait finds the failure on its next poll.
    harness
        .database
        .update_session_lifecycle(
            harness.session.id,
            agent::sessions::Lifecycle::failed("harness exited"),
            1,
        )
        .await
        .expect("failed");
    let error = waiting
        .await
        .expect("send task")
        .expect_err("a failed session ends the wait");
    assert!(error.to_string().contains("harness exited"), "{error}");
    harness.finish();
}

#[tokio::test(flavor = "local")]
#[allow(clippy::too_many_lines)]
async fn prompt_wait_handles_mid_turn_input_after_a_late_start_report() {
    const TOKEN: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, false).await;
    let session_store: Rc<dyn agent::sessions::SessionStore> = Rc::new(database.clone());
    let agent_store: Rc<dyn agent::control_plane::AgentStore> = Rc::new(database.clone());
    let runtime = Rc::new(FakeRuntime::default());
    let (agent_controller, agent_wakeup) = agent::control_plane::Controller::new(
        agent_store.clone(),
        Rc::new(NoopAgentReconcile),
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected agent reconciliation error: {error}")),
    );
    let (session_controller, session_wakeup) = agent::sessions::Controller::new(
        session_store.clone(),
        Rc::new(MarkSessionReady(database.clone())),
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected session reconciliation error: {error}")),
    );
    let agent_task = tokio::task::spawn_local(agent_controller.run());
    let session_task = tokio::task::spawn_local(session_controller.run());
    let service = Rc::new(agent::sessions::Service::new(
        session_store.clone(),
        Rc::new(agent::sessions::AgentSandboxes::new(agent_store.clone(), sandboxes)),
        runtime.clone(),
        Convergence::new(agent_wakeup, agent_store, Changes::new()),
        session_wakeup,
    ));
    let name = SessionName::new("s1").expect("name");
    let token: agent::sessions::LaunchToken = TOKEN.parse().expect("token");

    // The session has launched but its harness has not reported its start:
    // nothing is delivered until it does.
    let sending_service = service.clone();
    let sending_name = name.clone();
    let send = tokio::task::spawn_local(async move {
        sending_service
            .prompt(
                "worker",
                &sending_name,
                "steer left",
                true,
                Some(Duration::from_secs(10)),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(runtime.sent.borrow().is_empty(), "no delivery before the start report");

    // The harness starts on its first prompt and is mid-turn when it reports.
    runtime.conversation.borrow_mut().push(user_turn("first prompt"));
    database
        .apply_reported_evidence(
            session.id,
            &token,
            uuid::Uuid::new_v4(),
            agent::sessions::Evidence::Started {
                conversation: "native-1".into(),
                transcript: Some("/home/agent/t.jsonl".into()),
            },
            time::OffsetDateTime::now_utc(),
        )
        .await
        .expect("start report");
    // The event is stamped in the past so the input-readiness grace is over.
    database
        .apply_reported_evidence(
            session.id,
            &token,
            uuid::Uuid::new_v4(),
            agent::sessions::Evidence::Working { turn: None },
            time::OffsetDateTime::now_utc() - time::Duration::seconds(5),
        )
        .await
        .expect("fold");
    tokio::time::timeout(Duration::from_secs(1), runtime.delivered.notified())
        .await
        .expect("delivery after the readiness poll");
    assert_eq!(
        runtime.sent.borrow().as_slice(),
        ["steer left"],
        "delivered once the start is reported"
    );
    // The fake appended the steering input as a new turn; a real harness folds
    // it into the running turn, so model that: merge it back.
    let steer = runtime.conversation.borrow_mut().pop().expect("steer turn");
    runtime
        .conversation
        .borrow_mut()
        .last_mut()
        .expect("running turn")
        .messages
        .extend(steer.messages);
    runtime
        .conversation
        .borrow_mut()
        .last_mut()
        .expect("running turn")
        .messages
        .push(assistant_text("went left"));
    database
        .apply_reported_evidence(
            session.id,
            &token,
            uuid::Uuid::new_v4(),
            agent::sessions::Evidence::TurnEnded {
                turn: None,
                outcome: agent::sessions::Outcome::Completed,
            },
            time::OffsetDateTime::now_utc(),
        )
        .await
        .expect("fold");

    send.await.expect("send task").expect("turn completed");
    agent_task.abort();
    session_task.abort();
}

/// A session service over a started `s1` with a fake runtime, with a database
/// the test writes harness reports through.
struct ServiceHarness {
    database: persistence::Database,
    runtime: Rc<FakeRuntime>,
    service: Rc<agent::sessions::Service>,
    session: agent::sessions::Session,
    token: agent::sessions::LaunchToken,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl ServiceHarness {
    async fn start(directory: &TempDir, token: &str) -> Self {
        Self::start_with_report(directory, token, true).await
    }

    async fn start_with_report(directory: &TempDir, token: &str, started: bool) -> Self {
        Self::start_with(directory, token, started, false).await
    }

    /// Starts with the real session reconciler, which launches and resumes harnesses through the
    /// fake runtime, instead of one that only marks the session running.
    async fn start_reconciled(directory: &TempDir, token: &str) -> Self {
        Self::start_with(directory, token, true, true).await
    }

    async fn start_with(directory: &TempDir, token: &str, started: bool, reconciled: bool) -> Self {
        let (database, sandboxes, session) = running_session(directory, token, started).await;
        let session_store: Rc<dyn agent::sessions::SessionStore> = Rc::new(database.clone());
        let agent_store: Rc<dyn agent::control_plane::AgentStore> = Rc::new(database.clone());
        let runtime = Rc::new(FakeRuntime::default());
        let (agent_controller, agent_wakeup) = agent::control_plane::Controller::new(
            agent_store.clone(),
            Rc::new(NoopAgentReconcile),
            Duration::from_mins(1),
            Rc::new(|_, error| panic!("unexpected agent reconciliation error: {error}")),
        );
        let session_reconciler: Rc<dyn Reconcile<SessionId>> = if reconciled {
            Rc::new(agent::sessions::Reconciler::new(
                session_store.clone(),
                Rc::new(agent::sessions::AgentSandboxes::new(
                    agent_store.clone(),
                    sandboxes.clone(),
                )),
                runtime.clone(),
                "http://platform-api".into(),
            ))
        } else {
            Rc::new(MarkSessionReady(database.clone()))
        };
        let (session_controller, session_wakeup) = agent::sessions::Controller::new(
            session_store.clone(),
            session_reconciler,
            Duration::from_mins(1),
            Rc::new(|_, error| panic!("unexpected session reconciliation error: {error}")),
        );
        let tasks = vec![
            tokio::task::spawn_local(agent_controller.run()),
            tokio::task::spawn_local(session_controller.run()),
        ];
        // The controller's startup pass writes a lifecycle. Finish it here so
        // it cannot land after a lifecycle the test writes itself.
        session_wakeup
            .reconcile(session.id)
            .await
            .expect("startup session reconciliation");
        let service = Rc::new(agent::sessions::Service::new(
            session_store,
            Rc::new(agent::sessions::AgentSandboxes::new(agent_store.clone(), sandboxes)),
            runtime.clone(),
            Convergence::new(agent_wakeup, agent_store, Changes::new()),
            session_wakeup,
        ));
        Self {
            database,
            runtime,
            service,
            session,
            token: token.parse().expect("token"),
            tasks,
        }
    }

    /// Stops the harness after inactivity, as the session reconciler does, leaving the session Idle.
    async fn stop_idle(&self) {
        self.report(ended()).await;
        let generation = self
            .database
            .activate_session(self.session.id)
            .await
            .expect("activation");
        self.database
            .update_session_lifecycle(self.session.id, agent::sessions::Lifecycle::idle(), generation)
            .await
            .expect("Idle session");
        // An idle stop leaves no relaunch backoff behind.
        self.database
            .reset_session_launch_attempts(self.session.id)
            .await
            .expect("launch attempts");
        self.runtime.present.set(false);
    }

    /// Reports one piece of evidence for the current launch, as the Platform API would.
    async fn report(&self, event: agent::sessions::Evidence) {
        self.database
            .apply_reported_evidence(
                self.session.id,
                &self.token,
                uuid::Uuid::new_v4(),
                event,
                time::OffsetDateTime::now_utc(),
            )
            .await
            .expect("fold")
            .into_activity()
            .expect("current launch");
    }

    fn append_to_last_turn(&self, message: agent::sessions::Message) {
        self.runtime
            .conversation
            .borrow_mut()
            .last_mut()
            .expect("a turn")
            .messages
            .push(message);
    }

    fn prompt(&self, text: &'static str) -> tokio::task::JoinHandle<Result<(), Error>> {
        let service = self.service.clone();
        tokio::task::spawn_local(async move {
            service
                .prompt(
                    "worker",
                    &SessionName::new("s1").expect("name"),
                    text,
                    true,
                    Some(Duration::from_secs(10)),
                )
                .await
        })
    }

    async fn await_delivery(&self, answer: &mut tokio::task::JoinHandle<Result<(), Error>>) {
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                () = self.runtime.delivered.notified() => {},
                result = answer => panic!("prompt finished before delivery acknowledgement: {result:?}"),
            }
        })
        .await
        .expect("prompt delivery acknowledgement");
    }

    fn finish(self) {
        for task in self.tasks {
            task.abort();
        }
        drop(self.database);
    }
}

#[tokio::test(flavor = "local")]
async fn upgrade_preflight_reports_work_and_terminal_attachments() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "10101010-1010-4010-8010-101010101010").await;
    assert_eq!(
        harness
            .service
            .upgrade_readiness()
            .await
            .expect("starting blockers")
            .blockers,
        ["session/worker/s1 (starting)"],
        "a harness that started but cannot take input yet may be resuming its conversation"
    );
    harness.report(working()).await;
    assert_eq!(
        harness
            .service
            .upgrade_readiness()
            .await
            .expect("working blockers")
            .blockers,
        ["session/worker/s1 (working)"]
    );

    harness
        .database
        .set_session_archived("worker", &harness.session.name, true)
        .await
        .expect("archive");
    assert_eq!(
        harness
            .service
            .upgrade_readiness()
            .await
            .expect("archiving blockers")
            .blockers,
        ["session/worker/s1 (working)"],
        "an archive waiting for the turn does not let an upgrade cut it short"
    );
    harness
        .database
        .set_session_archived("worker", &harness.session.name, false)
        .await
        .expect("unarchive");

    harness.report(ended()).await;
    assert_eq!(
        harness.service.upgrade_readiness().await.expect("quiescent").blockers,
        Vec::<String>::new()
    );
    harness.runtime.attached.set(true);
    assert_eq!(
        harness
            .service
            .upgrade_readiness()
            .await
            .expect("attachment blockers")
            .blockers,
        ["session/worker/s1 (terminal attached)"]
    );
    harness.finish();

    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start_with_report(&directory, "11111111-1111-4111-8111-111111111111", false).await;
    assert_eq!(
        harness
            .service
            .upgrade_readiness()
            .await
            .expect("missing native ID")
            .warnings,
        ["session/worker/s1 will start a new conversation"]
    );
    harness.finish();
}

/// A session can report Working long after its turn is over, such as a Codex turn that failed without
/// saying so. Such a session holds back an upgrade only while its harness moves.
#[tokio::test(flavor = "local")]
async fn upgrade_preflight_waits_only_for_a_working_session_that_moves() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "12121212-1212-4212-8212-121212121212").await;
    harness
        .database
        .apply_reported_evidence(
            harness.session.id,
            &harness.token,
            uuid::Uuid::new_v4(),
            agent::sessions::Evidence::Working { turn: None },
            time::OffsetDateTime::now_utc() - time::Duration::hours(1),
        )
        .await
        .expect("fold")
        .into_activity()
        .expect("current launch");
    assert_eq!(
        harness
            .database
            .get_session(harness.session.id)
            .await
            .expect("session")
            .status
            .state,
        agent::sessions::State::Working
    );

    harness.runtime.idle_seconds.set(3_600);
    assert_eq!(
        harness.service.upgrade_readiness().await.expect("quiet").blockers,
        Vec::<String>::new(),
        "a quiet harness is not working on a turn"
    );

    harness.runtime.idle_seconds.set(5);
    assert_eq!(
        harness.service.upgrade_readiness().await.expect("moving").blockers,
        ["session/worker/s1 (working)"],
        "a harness whose terminal moved recently is"
    );

    harness.runtime.idle_seconds.set(3_600);
    harness
        .database
        .apply_reported_evidence(
            harness.session.id,
            &harness.token,
            uuid::Uuid::new_v4(),
            agent::sessions::Evidence::Working { turn: None },
            time::OffsetDateTime::now_utc(),
        )
        .await
        .expect("fold")
        .into_activity()
        .expect("current launch");
    assert_eq!(
        harness.service.upgrade_readiness().await.expect("reporting").blockers,
        ["session/worker/s1 (working)"],
        "a harness that reported a moment ago is, however quiet its terminal"
    );
    harness.finish();
}

#[tokio::test(flavor = "local")]
async fn daemon_owned_relaunch_marker_is_retryable_and_removed_after_success() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "20202020-2020-4020-8020-202020202020").await;
    harness.report(ended()).await;
    let home = ControlPlaneHome::resolve(Some(directory.path())).expect("home");
    let matched_generation = harness
        .database
        .activate_session(harness.session.id)
        .await
        .expect("matched activation");
    harness
        .database
        .update_session_lifecycle(
            harness.session.id,
            agent::sessions::Lifecycle::idle(),
            matched_generation,
        )
        .await
        .expect("Idle session");
    let marker = home.pending_session_relaunch_path();
    std::fs::write(&marker, br#"{"buildVersion":"another-build"}"#).expect("write mismatched marker");
    let mismatch = agent::upgrade::consume_pending_session_relaunch(&home, &harness.service)
        .await
        .expect_err("wrong daemon build");
    assert!(mismatch.to_string().contains("another-build"));
    assert!(marker.exists(), "a mismatched daemon retains the marker");
    std::fs::write(
        &marker,
        serde_json::to_vec(&serde_json::json!({"buildVersion": agent::build_version()})).expect("marker"),
    )
    .expect("write marker");

    harness.runtime.attached.set(true);
    agent::upgrade::consume_pending_session_relaunch(&home, &harness.service)
        .await
        .expect_err("attachment prevents relaunch");
    assert!(marker.exists(), "failed pass retains its marker");

    harness.runtime.attached.set(false);
    agent::upgrade::consume_pending_session_relaunch(&home, &harness.service)
        .await
        .expect("relaunch");
    assert!(!marker.exists(), "successful pass removes its marker");
    assert!(!harness.runtime.present.get(), "the harness is stopped");
    let stops = harness.runtime.stop_calls.get();
    let reactivated = harness
        .database
        .get_session(harness.session.id)
        .await
        .expect("reactivated session");
    assert_eq!(
        reactivated.status.lifecycle.state,
        agent::sessions::LifecycleState::Idle
    );
    // Activating again lands past the generation the marker pass requested.
    assert!(
        harness
            .database
            .activate_session(harness.session.id)
            .await
            .expect("activation after marker")
            > matched_generation + 1,
        "the marker pass must request a new activation"
    );
    assert_eq!(
        harness
            .database
            .session_launch_state(harness.session.id)
            .await
            .expect("launch state")
            .expect("launch")
            .attempts,
        0
    );

    harness
        .service
        .relaunch_after_upgrade()
        .await
        .expect("idempotent retry");
    assert_eq!(harness.runtime.stop_calls.get(), stops, "a retry stops nothing again");
    harness.finish();
}

#[tokio::test(flavor = "local")]
async fn upgrade_reactivates_an_idle_session_whose_runtime_is_already_missing() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "30303030-3030-4030-8030-303030303030").await;
    harness.report(ended()).await;
    let matched_generation = harness
        .database
        .activate_session(harness.session.id)
        .await
        .expect("matched activation");
    harness
        .database
        .update_session_lifecycle(
            harness.session.id,
            agent::sessions::Lifecycle::idle(),
            matched_generation,
        )
        .await
        .expect("Idle session");
    harness.runtime.present.set(false);

    harness
        .service
        .relaunch_after_upgrade()
        .await
        .expect("request relaunch");

    assert!(
        harness
            .database
            .activate_session(harness.session.id)
            .await
            .expect("activation after upgrade")
            > matched_generation + 1,
        "the upgrade must request an activation before reconciliation"
    );
    assert_eq!(harness.runtime.stop_calls.get(), 0);
    harness.finish();
}

#[tokio::test(flavor = "local")]
async fn prompt_waits_for_one_more_completion_without_reading_the_transcript() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "11111111-1111-4111-8111-111111111111").await;
    harness.runtime.fail_transcript.set(true);
    // A previous completion does not satisfy this invocation. Neither does a
    // permission wait in the current turn.
    harness.report(ended()).await;
    let mut waiting = harness.prompt("continue");
    harness.await_delivery(&mut waiting).await;
    for event in [working(), blocked()] {
        harness.report(event).await;
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut waiting)
            .await
            .is_err()
    );
    harness.report(ended()).await;
    tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("completion reports")
        .expect("task")
        .expect("prompt");
    harness.finish();
}

/// An agent that turns unready for a moment, such as a slow version probe on a loaded host, holds
/// its sessions at Starting while their harnesses go on. A turn that ends then still ends the wait.
#[tokio::test(flavor = "local")]
async fn prompt_wait_ends_with_a_turn_that_ends_while_the_session_reads_starting() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "c5c5c5c5-c5c5-4c5c-8c5c-c5c5c5c5c5c5").await;
    harness.runtime.fail_transcript.set(true);
    let mut waiting = harness.prompt("go");
    harness.await_delivery(&mut waiting).await;
    harness.report(working()).await;
    harness
        .database
        .update_session_lifecycle(
            harness.session.id,
            agent::sessions::Lifecycle::starting("Agent \"worker\" is not ready"),
            0,
        )
        .await
        .expect("held at starting");
    harness.report(ended()).await;
    let held = harness.database.get_session(harness.session.id).await.expect("Session");
    assert_eq!(held.status.state, agent::sessions::State::Starting);
    tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("the turn's completion ends the wait")
        .expect("task")
        .expect("prompt");
    harness.finish();
}

#[tokio::test(flavor = "local")]
async fn prompt_waits_for_a_turn_that_started_before_delivery_finished() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "22222222-2222-4222-8222-222222222222").await;
    harness.runtime.fail_transcript.set(true);
    harness.runtime.hold_completion.set(true);
    harness.report(working()).await;
    let mut waiting = harness.prompt("queued input");
    harness.await_delivery(&mut waiting).await;
    // The current turn finishes and queued input starts before delivery returns.
    harness.report(ended()).await;
    harness.report(working()).await;
    assert!(!waiting.is_finished(), "delivery must finish first");
    harness.runtime.release_completion.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut waiting)
            .await
            .is_err()
    );
    harness.report(ended()).await;
    tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("completion reports")
        .expect("task")
        .expect("prompt");
    harness.finish();
}

#[tokio::test(flavor = "local")]
async fn prompt_wait_ends_when_the_conversation_shows_a_turn_end_nothing_reported() {
    // Claude Code reports nothing when the operator presses Esc, or refuses a tool call at the
    // permission prompt, and Codex nothing when a turn ends on a model error. Only the conversation
    // shows that the turn ended.
    let interrupted = agent::sessions::TurnSignals {
        interrupted: true,
        ..Default::default()
    };
    let failed = agent::sessions::TurnSignals {
        failed: true,
        ..Default::default()
    };
    for signals in [interrupted, failed] {
        for reports in [vec![working()], vec![working(), blocked()]] {
            let directory = TempDir::new().expect("directory");
            let harness = ServiceHarness::start(&directory, "33333333-3333-4333-8333-333333333333").await;
            let mut waiting = harness.prompt("run the slow command");
            harness.await_delivery(&mut waiting).await;
            assert_eq!(
                harness.runtime.marks_at_delivery.get(),
                Some(1),
                "the wait marks where the conversation ends once, before delivery"
            );
            assert_eq!(
                *harness.runtime.marks.borrow(),
                ["run the slow command"],
                "the conversation is followed for the prompt"
            );
            for event in &reports {
                harness.report(event.clone()).await;
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(1500), &mut waiting)
                    .await
                    .is_err(),
                "the turn is not over after {reports:?}"
            );
            harness.runtime.conversation_signals.set(signals);
            tokio::time::timeout(Duration::from_secs(3), waiting)
                .await
                .unwrap_or_else(|_| panic!("{signals:?} ends the wait"))
                .expect("task")
                .expect("prompt");
            harness.finish();
        }
    }
}

/// A read of the conversation can fail for a moment, such as when an exec into the sandbox does.
/// That says nothing of a prompt queued behind the turn that ended, so the read is tried again.
#[tokio::test(flavor = "local")]
async fn prompt_wait_reads_the_conversation_again_after_a_failed_read() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "f7f7f7f7-f7f7-4f7f-8f7f-f7f7f7f7f7f7").await;
    harness.report(working()).await;
    let mut waiting = harness.prompt("reply with exactly SECOND");
    harness.await_delivery(&mut waiting).await;
    harness.runtime.conversation_signals.set(agent::sessions::TurnSignals {
        pending: true,
        ..agent::sessions::TurnSignals::default()
    });
    harness.runtime.failed_reads.set(1);
    harness.report(ended()).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(2500), &mut waiting)
            .await
            .is_err(),
        "a failed read after the running turn ended does not end the wait, and the next read shows \
         the queued prompt's turn follows"
    );
    // A read that succeeds starts the count of failed reads again, so a later failure is tried
    // again too.
    harness.runtime.failed_reads.set(1);
    assert!(
        tokio::time::timeout(Duration::from_millis(2500), &mut waiting)
            .await
            .is_err(),
        "a later failed read is tried again"
    );
    harness
        .runtime
        .conversation_signals
        .set(agent::sessions::TurnSignals::default());
    tokio::time::timeout(Duration::from_secs(3), waiting)
        .await
        .expect("the queued prompt's turn ends the wait")
        .expect("task")
        .expect("prompt");
    harness.finish();
}

#[tokio::test(flavor = "local")]
async fn prompt_wait_follows_a_prompt_queued_behind_the_running_turn() {
    // Claude Code reports a prompt it queues behind the running turn as submitted at once, and
    // reports nothing when the queued prompt's turn starts. Only its conversation shows the queue.
    for further_completion in [true, false] {
        let directory = TempDir::new().expect("directory");
        let harness = ServiceHarness::start(&directory, "55555555-5555-4555-8555-555555555555").await;
        harness.report(working()).await;
        let mut waiting = harness.prompt("reply with exactly SECOND");
        harness.await_delivery(&mut waiting).await;
        harness.report(working()).await;
        // The operator interrupts the running turn, which reports nothing, and the queued prompt's
        // turn follows.
        harness.runtime.conversation_signals.set(agent::sessions::TurnSignals {
            interrupted: true,
            pending: true,
            ..agent::sessions::TurnSignals::default()
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(1500), &mut waiting)
                .await
                .is_err(),
            "the running turn was interrupted, and the queued prompt's turn follows"
        );
        harness.runtime.conversation_signals.set(agent::sessions::TurnSignals {
            pending: true,
            ..agent::sessions::TurnSignals::default()
        });
        harness.report(ended()).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(2500), &mut waiting)
                .await
                .is_err(),
            "the running turn ended, and the queued prompt's turn follows"
        );
        harness
            .runtime
            .conversation_signals
            .set(agent::sessions::TurnSignals::default());
        if further_completion {
            harness.report(ended()).await;
        }
        // Without a further report, the conversation shows the end the hook's report arrived
        // before.
        tokio::time::timeout(Duration::from_secs(3), waiting)
            .await
            .expect("the queued prompt's turn ends the wait")
            .expect("task")
            .expect("prompt");
        harness.finish();
    }
}

#[tokio::test(flavor = "local")]
async fn prompt_settles_after_completion_and_follows_turns_started_in_the_window() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "22222222-2222-4222-8222-222222222222").await;
    harness.runtime.fail_transcript.set(true);
    let mut waiting = harness.prompt("steer or queue");
    harness.await_delivery(&mut waiting).await;
    harness.report(ended()).await;
    for _ in 0..2 {
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err(),
            "a completion must settle before returning"
        );
        harness.report(working()).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut waiting)
                .await
                .is_err(),
            "a turn started during settling must complete"
        );
        harness.report(agent::sessions::Evidence::Waiting).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut waiting)
                .await
                .is_err(),
            "a permission wait does not complete the new turn"
        );
        harness.report(ended()).await;
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut waiting)
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("settled completion")
        .expect("task")
        .expect("prompt");
    harness.finish();
}

#[tokio::test(flavor = "local")]
async fn the_first_prompt_can_start_an_unreported_conversation() {
    for wait in [false, true] {
        let directory = TempDir::new().expect("temporary directory");
        let harness = ServiceHarness::start(&directory, "44444444-4444-4444-8444-444444444444").await;
        harness
            .database
            .clear_session_report(harness.session.id)
            .await
            .expect("no conversation yet");
        harness.runtime.ready_without_report.set(true);
        let service = harness.service.clone();
        let mut answer = tokio::task::spawn_local(async move {
            service
                .prompt(
                    "worker",
                    &SessionName::new("s1").expect("name"),
                    "first input",
                    wait,
                    Some(Duration::from_secs(10)),
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), harness.runtime.delivered.notified())
            .await
            .expect("first input must not wait for its own start report");
        if wait {
            assert!(!answer.is_finished(), "delivery alone is not turn completion");
            harness
                .database
                .apply_reported_evidence(
                    harness.session.id,
                    &harness.token,
                    uuid::Uuid::new_v4(),
                    agent::sessions::Evidence::Started {
                        conversation: "new-conversation".into(),
                        transcript: Some("/new.jsonl".into()),
                    },
                    time::OffsetDateTime::now_utc(),
                )
                .await
                .expect("start report");
            harness.append_to_last_turn(assistant_text("first answer"));
            harness.report(ended()).await;
        }
        (&mut answer).await.expect("task").expect("prompt");
        harness.finish();
    }
}

#[tokio::test(flavor = "local")]
async fn a_prompt_without_wait_still_waits_for_the_harness_to_report_in() {
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) =
        running_session(&directory, "33333333-3333-4333-8333-333333333333", false).await;
    let session_store: Rc<dyn agent::sessions::SessionStore> = Rc::new(database.clone());
    let agent_store: Rc<dyn agent::control_plane::AgentStore> = Rc::new(database.clone());
    let runtime = Rc::new(FakeRuntime::default());
    let (agent_controller, agent_wakeup) = agent::control_plane::Controller::new(
        agent_store.clone(),
        Rc::new(NoopAgentReconcile),
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected agent reconciliation error: {error}")),
    );
    let (session_controller, session_wakeup) = agent::sessions::Controller::new(
        session_store.clone(),
        Rc::new(MarkSessionReady(database.clone())),
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected session reconciliation error: {error}")),
    );
    let agent_task = tokio::task::spawn_local(agent_controller.run());
    let session_task = tokio::task::spawn_local(session_controller.run());
    let service = Rc::new(agent::sessions::Service::new(
        session_store,
        Rc::new(agent::sessions::AgentSandboxes::new(agent_store.clone(), sandboxes)),
        runtime.clone(),
        Convergence::new(agent_wakeup, agent_store, Changes::new()),
        session_wakeup,
    ));
    let fire_and_forget = {
        let service = service.clone();
        tokio::task::spawn_local(async move {
            service
                .prompt("worker", &SessionName::new("s1").expect("name"), "go", false, None)
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        runtime.sent.borrow().is_empty(),
        "nothing is pasted into a harness that has not reported in"
    );
    let token: agent::sessions::LaunchToken = "33333333-3333-4333-8333-333333333333".parse().expect("token");
    database
        .apply_reported_evidence(
            session.id,
            &token,
            uuid::Uuid::new_v4(),
            agent::sessions::Evidence::Started {
                conversation: "native-1".into(),
                transcript: None,
            },
            time::OffsetDateTime::now_utc() - time::Duration::seconds(5),
        )
        .await
        .expect("start report");
    fire_and_forget.await.expect("task").expect("delivered");
    assert_eq!(runtime.sent.borrow().as_slice(), ["go"]);
    assert_eq!(
        database
            .get_session(session.id)
            .await
            .expect("session")
            .status
            .reported
            .activity
            .phase,
        agent::sessions::Phase::Ready,
        "the readiness the prompt waited for was recorded"
    );
    agent_task.abort();
    session_task.abort();
}

#[tokio::test(flavor = "local")]
async fn a_failed_initial_launch_recovers_without_replaying_the_prompt() {
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, _) = running_session(&directory, "ffffffff-ffff-4fff-8fff-ffffffffffff", true).await;
    let session = database
        .ensure_session(
            "worker",
            &SessionName::new("uncertain").expect("name"),
            NewSession {
                initial_prompt: Some("perform once".into()),
                ..NewSession::for_harness(agent::Harness::ClaudeCode)
            },
        )
        .await
        .expect("Session");
    database.activate_session(session.id).await.expect("activate");
    let runtime = Rc::new(FakeRuntime::default());
    runtime.present.set(false);
    runtime.fail_start.set(true);
    let reconciler = agent::sessions::Reconciler::new(
        Rc::new(database.clone()),
        Rc::new(agent::sessions::AgentSandboxes::new(
            Rc::new(database.clone()),
            sandboxes,
        )),
        runtime.clone(),
        "http://platform-api".into(),
    );
    reconciler.reconcile(session.id).await.expect_err("failed launch");
    assert_eq!(
        runtime.launches.borrow().as_slice(),
        [(None, Some("perform once".into()))]
    );
    database
        .reset_session_launch_attempts(session.id)
        .await
        .expect("reset backoff");
    runtime.fail_start.set(false);
    reconciler.reconcile(session.id).await.expect("automatic recovery");
    assert_eq!(
        runtime.launches.borrow().as_slice(),
        [(None, Some("perform once".into())), (None, None)]
    );
    assert_eq!(
        database
            .get_session(session.id)
            .await
            .expect("Session")
            .status
            .lifecycle
            .state,
        agent::sessions::LifecycleState::Running
    );
}

#[tokio::test(flavor = "local")]
async fn a_fresh_launch_carries_the_first_prompt_and_a_resume_does_not() {
    const TOKEN: &str = "ffffffff-ffff-4fff-8fff-ffffffffffff";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, existing) = running_session(&directory, TOKEN, true).await;
    let sandbox_id = database
        .session_launch_state(existing.id)
        .await
        .expect("launch state")
        .expect("recorded launch")
        .sandbox;
    let prompted = database
        .ensure_session(
            "worker",
            &SessionName::new("prompted").expect("name"),
            NewSession {
                initial_prompt: Some("start here".into()),
                ..NewSession::for_harness(agent::Harness::ClaudeCode)
            },
        )
        .await
        .expect("Session");
    database.activate_session(prompted.id).await.expect("activate");
    let runtime = Rc::new(FakeRuntime::default());
    runtime.present.set(false);
    let reconciler = agent::sessions::Reconciler::new(
        Rc::new(database.clone()),
        Rc::new(agent::sessions::AgentSandboxes::new(
            Rc::new(database.clone()),
            sandboxes,
        )),
        runtime.clone(),
        "http://platform-api".into(),
    );

    reconciler.reconcile(prompted.id).await.expect("first launch");
    assert_eq!(
        runtime.launches.borrow().as_slice(),
        [(None, Some("start here".to_owned()))],
        "the first launch starts on the first prompt"
    );
    // A fresh conversation later (nothing reported to resume) starts empty.
    // Clear the crash backoff the first launch armed so the pass relaunches now.
    database
        .reset_session_launch_attempts(prompted.id)
        .await
        .expect("reset attempts");
    runtime.present.set(false);
    reconciler.reconcile(prompted.id).await.expect("fresh relaunch");
    assert_eq!(
        runtime.launches.borrow().last().expect("second launch"),
        &(None, None),
        "a sandbox replacement does not replay the task"
    );

    // Once the harness has reported a conversation, a relaunch resumes it and
    // does not repeat the prompt.
    let token: agent::sessions::LaunchToken = "abababab-abab-4bab-8bab-abababababab".parse().expect("token");
    database
        .record_session_launch(
            prompted.id,
            agent::sessions::LaunchRecord {
                token: token.clone(),
                sandbox: sandbox_id,
                launched_at: 0,
                attempts: 1,
            },
        )
        .await
        .expect("launch bookkeeping");
    database
        .apply_reported_evidence(
            prompted.id,
            &token,
            uuid::Uuid::new_v4(),
            agent::sessions::Evidence::Started {
                conversation: "native-1".into(),
                transcript: Some("/home/agent/t.jsonl".into()),
            },
            time::OffsetDateTime::now_utc(),
        )
        .await
        .expect("start report");
    runtime.present.set(false);
    runtime.ready_without_report.set(true);
    reconciler.reconcile(prompted.id).await.expect("relaunch");
    assert_eq!(
        runtime.launches.borrow().last().expect("third launch"),
        &(Some("native-1".to_owned()), None)
    );
    let relaunched = database.get_session(prompted.id).await.expect("Session");
    assert_eq!(
        relaunched.status.reported.harness_transcript_path.as_deref(),
        Some("/home/agent/t.jsonl"),
        "a relaunch in the same sandbox keeps the reported conversation"
    );
    assert_eq!(
        relaunched.status.state,
        agent::sessions::State::WaitingForInput,
        "a resumed harness settles once its input is visible"
    );
}

#[tokio::test(flavor = "local")]
async fn a_resumed_start_report_settles_at_waiting_for_input() {
    const TOKEN: &str = "45454545-4545-4545-8545-454545454545";
    let directory = TempDir::new().expect("temporary directory");
    let (database, runtime, reconciler, session) = resume_fixture(&directory, TOKEN).await;

    let reconciling = {
        let reconciler = reconciler.clone();
        tokio::task::spawn_local(async move { reconciler.reconcile(session.id).await })
    };
    runtime.launch_started.notified().await;
    let token = runtime.launch_tokens.borrow().last().expect("launch token").clone();
    database
        .apply_reported_evidence(
            session.id,
            &token,
            uuid::Uuid::new_v4(),
            agent::sessions::Evidence::Started {
                conversation: "native-0".into(),
                transcript: Some("/home/agent/conversation.jsonl".into()),
            },
            time::OffsetDateTime::now_utc() - time::Duration::seconds(5),
        )
        .await
        .expect("resumed start report");
    runtime.ready_without_report.set(true);
    reconciling.await.expect("task").expect("reconciliation");

    assert_eq!(
        database.get_session(session.id).await.expect("Session").status.state,
        agent::sessions::State::WaitingForInput
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn an_unready_resumed_harness_is_stopped_and_fails() {
    const TOKEN: &str = "56565656-5656-4565-8565-565656565656";
    let directory = TempDir::new().expect("temporary directory");
    let (database, runtime, reconciler, session) = resume_fixture(&directory, TOKEN).await;

    let reconciling = {
        let reconciler = reconciler.clone();
        tokio::task::spawn_local(async move { reconciler.reconcile(session.id).await })
    };
    runtime.launch_started.notified().await;
    tokio::time::advance(Duration::from_secs(16)).await;
    let error = reconciling
        .await
        .expect("task")
        .expect_err("an unready resume must fail");

    assert!(error.to_string().contains("did not become ready"), "{error}");
    assert!(!runtime.present.get(), "the unready harness is stopped");
    assert_eq!(
        database.get_session(session.id).await.expect("Session").status.state,
        agent::sessions::State::Failed
    );
}

#[tokio::test(flavor = "local")]
async fn interrupted_resume_readiness_is_finished_by_the_next_reconciliation() {
    const TOKEN: &str = "67676767-6767-4767-8767-676767676767";
    let directory = TempDir::new().expect("temporary directory");
    let (database, runtime, reconciler, session) = resume_fixture(&directory, TOKEN).await;

    interrupt_resume_after_start(&database, runtime.as_ref(), &reconciler, &session).await;
    runtime.ready_without_report.set(true);

    reconciler.reconcile(session.id).await.expect("retry readiness");
    assert_eq!(
        database.get_session(session.id).await.expect("Session").status.state,
        agent::sessions::State::WaitingForInput
    );
}

#[tokio::test(flavor = "local")]
async fn observation_failure_preserves_pending_resume_readiness() {
    const TOKEN: &str = "89898989-8989-4898-8989-898989898989";
    let directory = TempDir::new().expect("temporary directory");
    let (database, runtime, reconciler, session) = resume_fixture(&directory, TOKEN).await;
    interrupt_resume_after_start(&database, runtime.as_ref(), &reconciler, &session).await;

    runtime.fail_observe_once.set(true);
    reconciler.reconcile(session.id).await.expect_err("observation failure");
    let interrupted = database.get_session(session.id).await.expect("Session");
    assert_eq!(
        interrupted.status.lifecycle.state,
        agent::sessions::LifecycleState::Resuming
    );
    assert!(
        interrupted
            .status
            .lifecycle
            .failure
            .is_some_and(|failure| failure.contains("observation failure"))
    );
    runtime.ready_without_report.set(true);
    reconciler.reconcile(session.id).await.expect("retry readiness");

    assert_eq!(
        database.get_session(session.id).await.expect("Session").status.state,
        agent::sessions::State::WaitingForInput
    );
}

#[tokio::test(flavor = "local")]
async fn temporarily_unready_agent_preserves_pending_resume_readiness() {
    const TOKEN: &str = "90909090-9090-4909-8909-909090909090";
    let directory = TempDir::new().expect("temporary directory");
    let (database, runtime, reconciler, session) = resume_fixture(&directory, TOKEN).await;
    interrupt_resume_after_start(&database, runtime.as_ref(), &reconciler, &session).await;

    let owner = database.get(session.agent_id).await.expect("Agent");
    database
        .update_status(session.agent_id, owner.agent.metadata.generation, Status::default())
        .await
        .expect("temporarily unready agent");
    reconciler.reconcile(session.id).await.expect("observe unready agent");
    assert_eq!(
        database
            .get_session(session.id)
            .await
            .expect("Session")
            .status
            .lifecycle
            .state,
        agent::sessions::LifecycleState::Resuming
    );
    database
        .update_status(session.agent_id, owner.agent.metadata.generation, owner.agent.status)
        .await
        .expect("restore ready agent");
    runtime.ready_without_report.set(true);
    reconciler.reconcile(session.id).await.expect("retry readiness");

    assert_eq!(
        database.get_session(session.id).await.expect("Session").status.state,
        agent::sessions::State::WaitingForInput
    );
}

#[tokio::test(flavor = "local")]
async fn transient_resume_readiness_failure_is_retried() {
    const TOKEN: &str = "78787878-7878-4787-8787-787878787878";
    let directory = TempDir::new().expect("temporary directory");
    let (database, runtime, reconciler, session) = resume_fixture(&directory, TOKEN).await;
    runtime.ready_without_report.set(true);
    runtime.fail_input_ready_once.set(true);

    reconciler.reconcile(session.id).await.expect("retry readiness");
    assert_eq!(
        database.get_session(session.id).await.expect("Session").status.state,
        agent::sessions::State::WaitingForInput
    );
}

/// A session service over a two-harness agent whose installations declare
/// manifest defaults: Claude Code (default) selects `fable`, Codex `high` effort.
struct SelectionFixture {
    database: persistence::Database,
    record: agent::control_plane::AgentRecord,
    service: agent::sessions::Service,
    agent_task: tokio::task::JoinHandle<()>,
    session_task: tokio::task::JoinHandle<()>,
}

async fn selection_fixture(directory: &TempDir) -> SelectionFixture {
    let database = persistence::Database::open(&directory.path().join("agent.db")).expect("database");
    let agent_id = "38f41de4-6ff7-4679-ae46-678bc61e4dcb".parse().expect("Agent ID");
    let mut record = ready_record("worker", agent_id);
    record.agent.spec.harnesses[0].default = true;
    record.agent.spec.harnesses[0].defaults.model = Some(agent::Model::new("fable").expect("model"));
    record.agent.spec.harnesses.push(agent::HarnessSpec {
        kind: agent::Harness::Codex,
        version: Some("0.149.1".into()),
        login: agent::harness::LoginSet::default(),
        auth: agent::HarnessAuthMode::Mediated,
        optional: true,
        default: false,
        defaults: agent::ModelSelection {
            model: None,
            effort: Some(agent::Effort::new("high").expect("effort")),
        },
    });
    observe_all_harnesses(&mut record);
    database.put(record.clone(), 0).await.expect("Agent");
    let agent_store: Rc<dyn agent::control_plane::AgentStore> = Rc::new(database.clone());
    let session_store: Rc<dyn agent::sessions::SessionStore> = Rc::new(database.clone());
    let (agent_controller, agent_wakeup) = agent::control_plane::Controller::new(
        agent_store.clone(),
        Rc::new(NoopAgentReconcile),
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected agent reconciliation error: {error}")),
    );
    let (session_controller, session_wakeup) = agent::sessions::Controller::new(
        session_store.clone(),
        Rc::new(MarkSessionReady(database.clone())),
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected session reconciliation error: {error}")),
    );
    let agent_task = tokio::task::spawn_local(agent_controller.run());
    let session_task = tokio::task::spawn_local(session_controller.run());
    let service = agent::sessions::Service::new(
        session_store,
        Rc::new(agent::sessions::AgentSandboxes::new(
            agent_store.clone(),
            unused_sandboxes(),
        )),
        tmux_runtime(),
        Convergence::new(agent_wakeup, agent_store, Changes::new()),
        session_wakeup,
    );

    SelectionFixture {
        database,
        record,
        service,
        agent_task,
        session_task,
    }
}

/// The original race: a session admitted before its agent had ever converged.
///
/// Admission cannot know whether an optional harness will be installed, because nothing has been
/// observed yet, so the session is persisted and activated. Convergence then omits Codex. The
/// reconciler must park the session rather than launch a harness the image ships but nothing
/// authenticated — and must start it once a later convergence installs Codex.
#[tokio::test(flavor = "local")]
async fn a_session_admitted_before_convergence_is_parked_until_its_optional_harness_is_installed() {
    let directory = TempDir::new().expect("temporary directory");
    let database = persistence::Database::open(&directory.path().join("agent.db")).expect("database");
    let agent_id: AgentId = "38f41de4-6ff7-4679-ae46-678bc61e4dcb".parse().expect("Agent ID");
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider_service =
        SandboxService::new(backend).with_network_backend(Rc::new(sandbox_memory::NetworkBackend::for_endpoint(
            "memory",
            NetworkEndpointSelection::Packet(PacketMedium::Ethernet),
        )));
    let mut record = ready_record("worker", agent_id);
    record.agent.spec.harnesses.push(agent::HarnessSpec {
        kind: agent::Harness::Codex,
        version: None,
        login: agent::harness::LoginSet::default(),
        auth: agent::HarnessAuthMode::Mediated,
        optional: true,
        default: false,
        defaults: agent::ModelSelection::default(),
    });
    let spec = record
        .agent
        .spec
        .sandbox
        .resolve_from(&record.source_directory, &Platform::native("linux").architecture)
        .expect("Sandbox spec");
    let sandbox = provider_service
        .ensure(&EnsureSandboxRequest::new(
            record.sandbox_name().expect("Sandbox name"),
            spec,
        ))
        .await
        .expect("materialized sandbox");
    // Convergence found no Codex host login, so it installed and observed only Claude Code.
    record.agent.status.sandbox = Some(SandboxAssignment::Materialized {
        provider: ProviderId::new("memory").expect("Provider ID"),
        id: sandbox.id().clone(),
        harnesses: vec![agent::Harness::ClaudeCode],
        skills: std::collections::BTreeMap::new(),
        logins: std::collections::BTreeMap::new(),
    });
    database.put(record.clone(), 0).await.expect("Agent");
    let provider: Rc<dyn Provider> = Rc::new(MemoryProvider {
        id: ProviderId::new("memory").expect("Provider ID"),
        service: provider_service,
    });
    let sandboxes = Rc::new(
        agent::sandbox::Service::new([provider], [Rc::new(NoopPlatform) as Rc<dyn PlatformAdapter>])
            .expect("Agent sandbox service"),
    );

    // The session was admitted on Codex before the agent had observed anything.
    let session = database
        .ensure_session(
            "worker",
            &SessionName::new("s1").expect("name"),
            NewSession::for_harness(agent::Harness::Codex),
        )
        .await
        .expect("Session");
    database.activate_session(session.id).await.expect("activate");

    let runtime = Rc::new(FakeRuntime::default());
    runtime.present.set(false);
    let reconciler = Rc::new(agent::sessions::Reconciler::new(
        Rc::new(database.clone()),
        Rc::new(agent::sessions::AgentSandboxes::new(
            Rc::new(database.clone()),
            sandboxes,
        )),
        runtime.clone(),
        "http://platform-api".into(),
    ));

    reconciler
        .reconcile(session.id)
        .await
        .expect("parked rather than failed");
    let parked = database.get_session(session.id).await.expect("Session");
    assert_eq!(parked.status.lifecycle.state, agent::sessions::LifecycleState::Starting);
    assert!(
        parked
            .status
            .lifecycle
            .failure
            .as_deref()
            .is_some_and(|reason| reason.contains("does not carry harness")),
        "the parked reason names the missing harness: {:?}",
        parked.status.lifecycle.failure
    );
    assert!(
        runtime.launch_tokens.borrow().is_empty(),
        "an uninstalled harness must not be launched"
    );

    // `agentctl codex login`, and the next agent convergence installs and observes it.
    observe_all_harnesses(&mut record);
    database
        .update_status(agent_id, record.agent.metadata.generation, record.agent.status.clone())
        .await
        .expect("observed status");

    reconciler.reconcile(session.id).await.expect("starts once installed");
    assert!(
        !runtime.launch_tokens.borrow().is_empty(),
        "the session starts once its harness is installed"
    );
}

/// An agent that turns unready, such as when its version probe is slow on a loaded host, keeps
/// launches back, but a harness that already runs goes on: its session stays Running, so it still
/// takes prompts. Once the harness is gone, the session is held as before, and so is a resume.
#[tokio::test(flavor = "local")]
async fn a_running_harness_stays_running_while_its_agent_is_not_ready() {
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) =
        running_session(&directory, "d6d6d6d6-d6d6-4d6d-8d6d-d6d6d6d6d6d6", true).await;
    let mut record = database.get(session.agent_id).await.expect("Agent");
    record.agent.status.conditions = vec![Condition {
        kind: "Ready".into(),
        status: ConditionStatus::False,
        reason: "ConvergenceFailed".into(),
        message: "pi --version did not finish within 5s".into(),
        last_transition_time: None,
    }];
    database
        .update_status(record.id, record.agent.metadata.generation, record.agent.status.clone())
        .await
        .expect("not ready");
    let runtime = Rc::new(FakeRuntime::default());
    let reconciler = Rc::new(agent::sessions::Reconciler::new(
        Rc::new(database.clone()),
        Rc::new(agent::sessions::AgentSandboxes::new(
            Rc::new(database.clone()),
            sandboxes,
        )),
        runtime.clone(),
        "http://platform-api".into(),
    ));

    reconciler.reconcile(session.id).await.expect("reconciled");
    let running = database.get_session(session.id).await.expect("Session");
    assert_eq!(running.status.lifecycle.state, agent::sessions::LifecycleState::Running);
    assert_eq!(running.status.lifecycle.failure, None);

    runtime.present.set(false);
    reconciler.reconcile(session.id).await.expect("held rather than failed");
    let held = database.get_session(session.id).await.expect("Session");
    assert_eq!(held.status.lifecycle.state, agent::sessions::LifecycleState::Starting);
    assert!(
        held.status
            .lifecycle
            .failure
            .as_deref()
            .is_some_and(|reason| reason.contains("pi --version")),
        "the held reason says why the agent is not ready: {:?}",
        held.status.lifecycle.failure
    );
    assert!(
        runtime.launch_tokens.borrow().is_empty(),
        "nothing is launched while the agent is not ready"
    );

    runtime.present.set(true);
    // A resume waits for the agent, as a launch does, and leaves the harness it resumed alone.
    database
        .update_session_lifecycle(session.id, agent::sessions::Lifecycle::resuming(), 1)
        .await
        .expect("resuming");
    assert_eq!(
        database
            .get_session(session.id)
            .await
            .expect("Session")
            .status
            .lifecycle
            .state,
        agent::sessions::LifecycleState::Resuming
    );
    reconciler.reconcile(session.id).await.expect("held rather than failed");
    let resuming = database.get_session(session.id).await.expect("Session");
    assert_eq!(
        resuming.status.lifecycle.state,
        agent::sessions::LifecycleState::Resuming
    );
    assert!(
        resuming
            .status
            .lifecycle
            .failure
            .as_deref()
            .is_some_and(|reason| reason.contains("pi --version")),
        "the resume is held for the agent: {:?}",
        resuming.status.lifecycle.failure
    );
    assert!(runtime.present.get(), "the resumed harness is not stopped");
}

/// A session on a harness the agent's sandbox does not carry is refused, Ready or not.
///
/// A failed convergence pass keeps a valid observation, so the refusal must still apply: the agent
/// materialized its sandbox and observed only Claude Code, then a later pass failed and cleared
/// readiness while preserving that observation. Gating on readiness would defer there, bind the
/// name to Codex, and then skip the post-convergence check when `converge` returns the failure.
#[tokio::test(flavor = "local")]
async fn a_session_on_a_harness_the_agent_does_not_carry_is_refused_without_persisting() {
    let directory = TempDir::new().expect("temporary directory");
    let SelectionFixture {
        database,
        record,
        service,
        agent_task,
        session_task,
    } = selection_fixture(&directory).await;
    let not_ready = vec![Condition {
        kind: "Ready".into(),
        status: ConditionStatus::False,
        reason: "SshAccessFailed".into(),
        message: "ssh access failed".into(),
        last_transition_time: None,
    }];

    for conditions in [record.agent.status.conditions.clone(), not_ready] {
        let generation = database.get(record.id).await.expect("Agent").agent.metadata.generation;
        database
            .update_status(
                record.id,
                generation,
                Status::observed(
                    record.agent.metadata.generation,
                    Some(observing(&record, &[agent::Harness::ClaudeCode])),
                    conditions.clone(),
                ),
            )
            .await
            .expect("observed status");

        let name = SessionName::new("codex-session").expect("name");
        let error = service
            .ensure(
                "worker",
                &name,
                SessionRequest {
                    harness: Some(agent::Harness::Codex),
                    ..SessionRequest::default()
                },
                WaitPolicy::FirstPass,
            )
            .await
            .expect_err("an uninstalled optional harness is refused");
        assert!(
            error.to_string().contains("is not installed"),
            "{conditions:?}: {error}"
        );
        assert!(matches!(
            database.get_agent_session("worker", &name).await,
            Err(Error::NotFound)
        ));
    }

    agent_task.abort();
    session_task.abort();
}

#[tokio::test(flavor = "local")]
async fn session_ensure_resolves_explicit_and_implicit_harnesses() {
    let directory = TempDir::new().expect("temporary directory");
    let SelectionFixture {
        database,
        service,
        agent_task,
        session_task,
        ..
    } = selection_fixture(&directory).await;

    let invalid_name = SessionName::new("invalid-prompt").expect("name");
    let oversized_prompt = "'".repeat(17_000);
    let error = service
        .ensure(
            "worker",
            &invalid_name,
            SessionRequest {
                initial_prompt: Some(oversized_prompt.clone()),
                ..SessionRequest::default()
            },
            WaitPolicy::FirstPass,
        )
        .await
        .expect_err("oversized initial prompt");
    assert!(error.to_string().contains("encoded launch argument"));
    assert!(matches!(
        database.get_agent_session("worker", &invalid_name).await,
        Err(Error::NotFound)
    ));

    let explicit = service
        .ensure(
            "worker",
            &SessionName::new("explicit").expect("name"),
            SessionRequest {
                harness: Some(agent::Harness::Codex),
                ..SessionRequest::default()
            },
            WaitPolicy::FirstPass,
        )
        .await
        .expect("explicit harness session");
    let implicit = service
        .ensure(
            "worker",
            &SessionName::new("implicit").expect("name"),
            SessionRequest::default(),
            WaitPolicy::FirstPass,
        )
        .await
        .expect("implicit default session");

    assert_eq!(explicit.harness, agent::Harness::Codex);
    assert_eq!(implicit.harness, agent::Harness::ClaudeCode);

    let conflict = service
        .ensure(
            "worker",
            &SessionName::new("explicit").expect("name"),
            SessionRequest {
                harness: Some(agent::Harness::ClaudeCode),
                ..SessionRequest::default()
            },
            WaitPolicy::FirstPass,
        )
        .await
        .expect_err("an existing session keeps its harness");
    assert!(conflict.to_string().contains("already uses harness \"codex\""));

    agent_task.abort();
    session_task.abort();
}

#[tokio::test(flavor = "local")]
async fn a_session_on_an_agent_without_a_harness_is_refused_without_persisting() {
    let directory = TempDir::new().expect("temporary directory");
    let SelectionFixture {
        database,
        service,
        agent_task,
        session_task,
        ..
    } = selection_fixture(&directory).await;
    let mut runner = ready_record(
        "runner",
        "0b5f1a2e-0a46-4d0c-9f43-3f1c2d8e6a71".parse().expect("Agent ID"),
    );
    runner.agent.spec.harnesses.clear();
    database.put(runner, 0).await.expect("Agent");

    let name = SessionName::new("s1").expect("name");
    let error = service
        .ensure("runner", &name, SessionRequest::default(), WaitPolicy::FirstPass)
        .await
        .expect_err("an agent without a harness runs no sessions");
    assert!(error.to_string().contains("declares no harness"), "{error}");
    assert!(matches!(
        database.get_agent_session("runner", &name).await,
        Err(Error::NotFound)
    ));

    agent_task.abort();
    session_task.abort();
}

impl SelectionFixture {
    async fn ensure(&self, name: &str, request: SessionRequest) -> Result<agent::sessions::Session, Error> {
        let name = SessionName::new(name).expect("name");
        self.service
            .ensure("worker", &name, request, WaitPolicy::FirstPass)
            .await
    }
}

fn selection(model: Option<&str>, effort: Option<&str>) -> SessionRequest {
    SessionRequest {
        model_selection: agent::ModelSelection {
            model: model.map(|model| agent::Model::new(model).expect("model")),
            effort: effort.map(|effort| agent::Effort::new(effort).expect("effort")),
        },
        ..SessionRequest::default()
    }
}

fn recorded(session: &agent::sessions::Session) -> (Option<&str>, Option<&str>) {
    (
        session.model_selection.model_str(),
        session.model_selection.effort_str(),
    )
}

#[tokio::test(flavor = "local")]
async fn session_ensure_resolves_model_and_effort_with_manifest_defaults() {
    let directory = TempDir::new().expect("temporary directory");
    let fixture = selection_fixture(&directory).await;
    // Manifest defaults fill omitted selections per installation, and nothing else.
    let implicit = fixture
        .ensure("implicit", SessionRequest::default())
        .await
        .expect("implicit default session");
    assert_eq!(recorded(&implicit), (Some("fable"), None));
    let codex = fixture
        .ensure(
            "codex",
            SessionRequest {
                harness: Some(agent::Harness::Codex),
                ..SessionRequest::default()
            },
        )
        .await
        .expect("Codex session");
    assert_eq!(recorded(&codex), (None, Some("high")));

    let chosen = fixture
        .ensure("chosen", selection(Some("claude-opus-5"), Some("low")))
        .await
        .expect("explicit selections session");
    assert_eq!(chosen.harness, agent::Harness::ClaudeCode);
    assert_eq!(recorded(&chosen), (Some("claude-opus-5"), Some("low")));

    let same = fixture
        .ensure("chosen", selection(Some("claude-opus-5"), None))
        .await
        .expect("repeating the recorded selection is not a conflict");
    assert_eq!((same.id, recorded(&same)), (chosen.id, recorded(&chosen)));
    let model_conflict = fixture
        .ensure("chosen", selection(Some("fable"), None))
        .await
        .expect_err("an existing session keeps its model");
    assert!(
        model_conflict
            .to_string()
            .contains("already uses model \"claude-opus-5\", not \"fable\""),
        "{model_conflict}"
    );
    let effort_conflict = fixture
        .ensure("implicit", selection(None, Some("max")))
        .await
        .expect_err("an existing session keeps the harness default effort");
    assert!(
        effort_conflict
            .to_string()
            .contains("leaves the effort to the harness default, not \"max\""),
        "{effort_conflict}"
    );

    // A changed manifest default never reaches an existing session.
    let mut changed = fixture.record.clone();
    changed.agent.spec.harnesses[0].defaults.model = Some(agent::Model::new("claude-sonnet-5").expect("model"));
    fixture
        .database
        .put(changed, 1)
        .await
        .expect("changed manifest defaults");
    let relaunched = fixture
        .ensure("implicit", SessionRequest::default())
        .await
        .expect("existing session under changed defaults");
    assert_eq!(recorded(&relaunched), (Some("fable"), None));
    let fresh = fixture
        .ensure("fresh", SessionRequest::default())
        .await
        .expect("new session under changed defaults");
    assert_eq!(recorded(&fresh), (Some("claude-sonnet-5"), None));
    fixture.agent_task.abort();
    fixture.session_task.abort();
}

#[tokio::test(flavor = "local")]
#[allow(clippy::too_many_lines)]
async fn idle_stop_uses_guest_activity_age_and_explicit_activation_relaunches() {
    let directory = TempDir::new().expect("temporary directory");
    let database = persistence::Database::open(&directory.path().join("agent.db")).expect("database");
    let agent_id = "38f41de4-6ff7-4679-ae46-678bc61e4dcb".parse().expect("Agent ID");
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider_service = SandboxService::new(backend.clone()).with_network_backend(Rc::new(
        sandbox_memory::NetworkBackend::for_endpoint(
            "memory",
            NetworkEndpointSelection::Packet(PacketMedium::Ethernet),
        ),
    ));
    let mut record = ready_record("worker", agent_id);
    let spec = record
        .agent
        .spec
        .sandbox
        .resolve_from(&record.source_directory, &Platform::native("linux").architecture)
        .expect("Sandbox spec");
    let sandbox = provider_service
        .ensure(&EnsureSandboxRequest::new(
            record.sandbox_name().expect("Sandbox name"),
            spec,
        ))
        .await
        .expect("materialized sandbox");
    record.agent.status.sandbox = Some(SandboxAssignment::Materialized {
        provider: ProviderId::new("memory").expect("Provider ID"),
        id: sandbox.id().clone(),
        harnesses: Vec::new(),
        skills: std::collections::BTreeMap::new(),
        logins: std::collections::BTreeMap::new(),
    });
    observe_all_harnesses(&mut record);
    database.put(record, 0).await.expect("Agent");
    let session = database
        .ensure_session(
            "worker",
            &SessionName::new("idle").expect("name"),
            NewSession::for_harness(agent::Harness::ClaudeCode),
        )
        .await
        .expect("Session");
    let activation = database.activate_session(session.id).await.expect("activate session");
    database
        .update_session_lifecycle(session.id, agent::sessions::Lifecycle::running(), activation)
        .await
        .expect("running status");
    database
        .record_session_launch(
            session.id,
            agent::sessions::LaunchRecord {
                token: "dddddddd-dddd-4ddd-8ddd-dddddddddddd".parse().expect("launch token"),
                sandbox: sandbox.id().to_string(),
                launched_at: time::OffsetDateTime::now_utc().unix_timestamp(),
                attempts: 4,
            },
        )
        .await
        .expect("launch bookkeeping");

    backend.queue_execution_events_matching(
        is_session_observation,
        vec![
            ExecutionEvent::Started { process_id: None },
            ExecutionEvent::Stdout("0 1900\n".into()),
            ExecutionEvent::Exited(ExitStatus { code: 0 }),
        ],
    );
    let provider: Rc<dyn Provider> = Rc::new(MemoryProvider {
        id: ProviderId::new("memory").expect("Provider ID"),
        service: provider_service,
    });
    let sandboxes = Rc::new(
        agent::sandbox::Service::new([provider], [Rc::new(NoopPlatform) as Rc<dyn PlatformAdapter>])
            .expect("Agent sandbox service"),
    );
    let sessions: Rc<dyn agent::sessions::SessionStore> = Rc::new(database.clone());
    let agents: Rc<dyn agent::control_plane::AgentStore> = Rc::new(database.clone());
    let reconciler = agent::sessions::Reconciler::new(
        sessions,
        Rc::new(agent::sessions::AgentSandboxes::new(agents, sandboxes)),
        tmux_runtime(),
        "http://platform-api".into(),
    );

    reconciler.reconcile(session.id).await.expect("idle reconciliation");
    let idle = database.get_session(session.id).await.expect("Idle session");
    assert_eq!(idle.status.lifecycle.state, agent::sessions::LifecycleState::Idle);
    assert_eq!(
        database
            .session_launch_state(session.id)
            .await
            .expect("launch state")
            .expect("recorded launch")
            .attempts,
        0,
        "an idle stop must not contribute to crash backoff"
    );
    reconciler
        .reconcile(session.id)
        .await
        .expect("stable Idle reconciliation");
    assert_eq!(
        database
            .get_session(session.id)
            .await
            .expect("Idle session")
            .status
            .lifecycle
            .state,
        agent::sessions::LifecycleState::Idle,
        "periodic passes must leave Idle sessions stopped"
    );

    database
        .activate_session(session.id)
        .await
        .expect("explicit reactivation");
    backend.queue_execution_events_matching(
        is_session_observation,
        vec![
            ExecutionEvent::Started { process_id: None },
            ExecutionEvent::Exited(ExitStatus { code: 10 }),
        ],
    );
    reconciler
        .reconcile(session.id)
        .await
        .expect("reactivation reconciliation");
    assert_eq!(
        database
            .get_session(session.id)
            .await
            .expect("running session")
            .status
            .lifecycle
            .state,
        agent::sessions::LifecycleState::Running
    );
}

#[tokio::test(flavor = "local")]
async fn session_ensure_persists_intent_before_waiting_for_agent_convergence() {
    let directory = TempDir::new().expect("temporary directory");
    let database = persistence::Database::open(&directory.path().join("agent.db")).expect("database");
    let agent_store: Rc<dyn agent::control_plane::AgentStore> = Rc::new(database.clone());
    let session_store: Rc<dyn agent::sessions::SessionStore> = Rc::new(database.clone());
    let started = Rc::new(Notify::new());
    let release = Rc::new(Notify::new());
    let agent_reconciler: Rc<dyn Reconcile<AgentId>> = Rc::new(BlockingAgentReady {
        database: database.clone(),
        started: started.clone(),
        release: release.clone(),
    });
    let session_reconciler: Rc<dyn Reconcile<SessionId>> = Rc::new(MarkSessionReady(database.clone()));
    let (agent_controller, agent_wakeup) = agent::control_plane::Controller::new(
        agent_store.clone(),
        agent_reconciler,
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected agent reconciliation error: {error}")),
    );
    let (session_controller, session_wakeup) = agent::sessions::Controller::new(
        session_store.clone(),
        session_reconciler,
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected session reconciliation error: {error}")),
    );
    let agent_task = tokio::task::spawn_local(agent_controller.run());
    let session_task = tokio::task::spawn_local(session_controller.run());
    tokio::time::sleep(Duration::from_millis(20)).await;

    let agent_id = "38f41de4-6ff7-4679-ae46-678bc61e4dcb".parse().expect("Agent ID");
    let mut resource = support::agent("worker");
    resource.metadata.generation = 1;
    database
        .put(
            AgentRecord {
                id: agent_id,
                source_directory: PathBuf::from("/source"),
                manifest_path: None,
                env_file: None,
                agent: resource,
                optional_mount_sources: std::collections::BTreeMap::new(),
                volume_revisions: std::collections::BTreeMap::new(),
                origin: agent::Origin::Local,
                lifetime: agent::Lifetime::UntilDeleted,
                bindings: std::collections::BTreeMap::new(),
                exposed_files: std::collections::BTreeSet::new(),
            },
            0,
        )
        .await
        .expect("Agent");
    let service = Rc::new(agent::sessions::Service::new(
        session_store,
        Rc::new(agent::sessions::AgentSandboxes::new(
            agent_store.clone(),
            unused_sandboxes(),
        )),
        tmux_runtime(),
        Convergence::new(agent_wakeup, agent_store, Changes::new()),
        session_wakeup,
    ));
    let ensure_service = service.clone();
    let ensure = tokio::task::spawn_local(async move {
        ensure_service
            .ensure(
                "worker",
                &SessionName::new("s1").expect("name"),
                SessionRequest::default(),
                WaitPolicy::FirstPass,
            )
            .await
    });

    started.notified().await;
    let sessions = database.list_agent_sessions("worker").await.expect("Sessions");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].name.as_str(), "s1");
    assert_eq!(
        sessions[0].status.lifecycle.state,
        agent::sessions::LifecycleState::Starting
    );
    release.notify_one();
    let session = ensure.await.expect("ensure task").expect("ready session");

    assert_eq!(session.name.as_str(), "s1");
    assert_eq!(session.status.lifecycle.state, agent::sessions::LifecycleState::Running);
    agent_task.abort();
    session_task.abort();
}

#[tokio::test(flavor = "local")]
async fn controller_is_concurrent_across_sessions_and_serial_per_session() {
    let directory = TempDir::new().expect("temporary directory");
    let database = persistence::Database::open(&directory.path().join("agent.db")).expect("database");
    let agent_id = "38f41de4-6ff7-4679-ae46-678bc61e4dcb".parse().expect("Agent ID");
    database.put(ready_record("worker", agent_id), 0).await.expect("Agent");

    let session_store: Rc<dyn agent::sessions::SessionStore> = Rc::new(database.clone());
    let slow = database
        .ensure_session(
            "worker",
            &SessionName::new("slow").expect("name"),
            NewSession::for_harness(agent::Harness::ClaudeCode),
        )
        .await
        .expect("slow session");
    let slow_calls = Rc::new(Cell::new(0));
    let started = Rc::new(Notify::new());
    let release = Rc::new(Notify::new());
    let reconciler: Rc<dyn Reconcile<SessionId>> = Rc::new(BlockingReconcile {
        slow: slow.id,
        slow_calls: slow_calls.clone(),
        active_slow: Rc::new(Cell::new(0)),
        started: started.clone(),
        release: release.clone(),
    });
    let (controller, wakeup) = agent::sessions::Controller::new(
        session_store,
        reconciler,
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected reconciliation error: {error}")),
    );
    let controller_task = tokio::task::spawn_local(controller.run());

    // The startup scan performs the first slow pass and blocks it.
    started.notified().await;
    let first_wakeup = wakeup.clone();
    let first = tokio::task::spawn_local(async move { first_wakeup.reconcile(slow.id).await });
    let rerun_wakeup = wakeup.clone();
    let rerun = tokio::task::spawn_local(async move { rerun_wakeup.reconcile(slow.id).await });

    let fast = database
        .ensure_session(
            "worker",
            &SessionName::new("fast").expect("name"),
            NewSession::for_harness(agent::Harness::ClaudeCode),
        )
        .await
        .expect("fast session");
    tokio::time::timeout(Duration::from_secs(1), wakeup.reconcile(fast.id))
        .await
        .expect("fast session should not wait for slow session")
        .expect("fast reconciliation");

    release.notify_one();
    first.await.expect("first task").expect("first reconciliation");
    rerun.await.expect("rerun task").expect("rerun reconciliation");
    assert_eq!(slow_calls.get(), 2);
    controller_task.abort();
}

#[tokio::test(flavor = "local")]
async fn prompt_wait_does_not_follow_a_replacement_session_with_the_same_name() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "44444444-4444-4444-8444-444444444444").await;
    let mut waiting = harness.prompt("continue");
    harness.await_delivery(&mut waiting).await;
    // Ensure the waiter will reread on its next activity poll.
    harness.report(ended()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    harness.database.mark_deleting("worker").await.expect("delete");
    harness
        .database
        .finalize_deletion(harness.session.agent_id, 1)
        .await
        .expect("finalize");
    harness
        .database
        .put(
            ready_record(
                "worker",
                "f50fbec8-03a9-43ea-b65d-c15a86e9eb65".parse().expect("Agent ID"),
            ),
            0,
        )
        .await
        .expect("replacement");
    let replacement = harness
        .database
        .ensure_session(
            "worker",
            &harness.session.name,
            NewSession::for_harness(agent::Harness::ClaudeCode),
        )
        .await
        .expect("Session");
    harness
        .database
        .update_session_lifecycle(replacement.id, agent::sessions::Lifecycle::running(), 0)
        .await
        .expect("running");
    let error = tokio::time::timeout(Duration::from_secs(1), waiting)
        .await
        .expect("original session removal ends wait")
        .expect("task")
        .expect_err("original session disappeared");
    assert!(matches!(error, Error::NotFound));
    harness.finish();
}

#[tokio::test(flavor = "local")]
async fn completion_timeout_starts_after_delivery() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "44444444-4444-4444-8444-444444444444").await;
    harness.runtime.delivery_delay.set(Duration::from_millis(300));
    let started = tokio::time::Instant::now();
    let error = harness
        .service
        .prompt(
            "worker",
            &harness.session.name,
            "go",
            true,
            Some(Duration::from_millis(100)),
        )
        .await
        .expect_err("completion timeout");
    assert!(error.to_string().contains("prompt was submitted"));
    assert!(started.elapsed() >= Duration::from_millis(400));
    assert_eq!(harness.runtime.sent.borrow().as_slice(), ["go"]);
    harness.finish();
}

#[tokio::test(flavor = "local")]
async fn an_unsupported_completion_timeout_is_rejected_before_delivery() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "44444444-4444-4444-8444-444444444444").await;

    let error = harness
        .service
        .prompt(
            "worker",
            &harness.session.name,
            "go",
            true,
            Some(Duration::from_mins(31)),
        )
        .await
        .expect_err("unsupported completion timeout");

    assert!(error.to_string().contains("must not exceed 30m"));
    assert!(harness.runtime.sent.borrow().is_empty());
    harness.finish();
}

#[tokio::test(flavor = "local")]
async fn queued_deliveries_do_not_expire_and_remain_serialized() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "44444444-4444-4444-8444-444444444444").await;
    harness.runtime.hold_completion.set(true);
    let send = |text| {
        let service = harness.service.clone();
        let name = harness.session.name.clone();
        tokio::task::spawn_local(async move {
            service
                .prompt("worker", &name, text, false, Some(Duration::from_millis(50)))
                .await
        })
    };
    let mut first = send("first");
    harness.await_delivery(&mut first).await;
    let second = send("second");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!first.is_finished());
    assert!(!second.is_finished());
    assert_eq!(harness.runtime.sent.borrow().as_slice(), ["first"]);
    harness.runtime.hold_completion.set(false);
    harness.runtime.release_completion.notify_one();
    first.await.expect("task").expect("first delivery");
    second.await.expect("task").expect("second delivery");
    assert_eq!(harness.runtime.sent.borrow().as_slice(), ["first", "second"]);
    harness.finish();
}

/// A session marked for deletion is released by the session controller: the
/// harness is stopped first, and only a successful stop removes the session.
#[tokio::test(flavor = "local")]
async fn deleting_a_session_stops_its_harness_before_the_session_is_removed() {
    const TOKEN: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, true).await;
    let runtime = Rc::new(FakeRuntime::default());
    let reconciler = agent::sessions::Reconciler::new(
        Rc::new(database.clone()),
        Rc::new(agent::sessions::AgentSandboxes::new(
            Rc::new(database.clone()),
            sandboxes,
        )),
        runtime.clone(),
        "http://platform-api".into(),
    );
    let name = SessionName::new("s1").expect("name");

    database
        .mark_session_deleting("worker", &name)
        .await
        .expect("mark deleting");

    runtime.fail_stop_once.set(true);
    reconciler
        .reconcile(session.id)
        .await
        .expect_err("a harness that cannot be stopped fails the release");
    assert!(
        database
            .get_session(session.id)
            .await
            .expect("the session survives a failed release")
            .is_deleting(),
        "the request survives so a later pass retries it"
    );

    reconciler.reconcile(session.id).await.expect("release");
    assert!(!runtime.present.get(), "the retry stops the harness");
    let stops = runtime.stop_calls.get();
    assert!(matches!(database.get_session(session.id).await, Err(Error::NotFound)));
    assert_eq!(database.list_all_sessions().await.expect("sessions"), []);
    reconciler
        .reconcile(session.id)
        .await
        .expect("reconciling a removed session is a no-op");
    assert_eq!(runtime.stop_calls.get(), stops, "a removed session stops nothing");
}

/// Nothing is left to stop when the sandbox that held the harness is gone, so
/// the session is removed without touching a sandbox.
#[tokio::test(flavor = "local")]
async fn deleting_a_session_whose_sandbox_is_gone_still_removes_it() {
    const TOKEN: &str = "ffffffff-ffff-4fff-8fff-ffffffffffff";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, true).await;
    let owner = database.get(session.agent_id).await.expect("Agent record");
    database
        .update_status(session.agent_id, owner.agent.metadata.generation, Status::default())
        .await
        .expect("Agent without a materialized sandbox");
    let runtime = Rc::new(FakeRuntime::default());
    let reconciler = agent::sessions::Reconciler::new(
        Rc::new(database.clone()),
        Rc::new(agent::sessions::AgentSandboxes::new(
            Rc::new(database.clone()),
            sandboxes,
        )),
        runtime.clone(),
        "http://platform-api".into(),
    );

    database
        .mark_session_deleting("worker", &SessionName::new("s1").expect("name"))
        .await
        .expect("mark deleting");
    reconciler.reconcile(session.id).await.expect("release");

    assert_eq!(runtime.stop_calls.get(), 0);
    assert!(matches!(database.get_session(session.id).await, Err(Error::NotFound)));
}

/// `delete` hides the session immediately and returns once the controller has
/// released it, and the operations that address a session by name stop finding it.
#[tokio::test(flavor = "local")]
async fn deleting_a_session_through_the_service_releases_it_and_hides_it_at_once() {
    const TOKEN: &str = "abababab-abab-4bab-8bab-abababababab";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, true).await;
    let session_store: Rc<dyn agent::sessions::SessionStore> = Rc::new(database.clone());
    let agent_store: Rc<dyn agent::control_plane::AgentStore> = Rc::new(database.clone());
    let runtime = Rc::new(FakeRuntime::default());
    let (agent_controller, agent_wakeup) = agent::control_plane::Controller::new(
        agent_store.clone(),
        Rc::new(NoopAgentReconcile),
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected agent reconciliation error: {error}")),
    );
    let sandboxes = Rc::new(agent::sessions::AgentSandboxes::new(agent_store.clone(), sandboxes));
    let (session_controller, session_wakeup) = agent::sessions::Controller::new(
        session_store.clone(),
        Rc::new(agent::sessions::Reconciler::new(
            session_store.clone(),
            sandboxes.clone(),
            runtime.clone(),
            "http://platform-api".into(),
        )),
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected session reconciliation error: {error}")),
    );
    let agent_task = tokio::task::spawn_local(agent_controller.run());
    let session_task = tokio::task::spawn_local(session_controller.run());
    let service = agent::sessions::Service::new(
        session_store.clone(),
        sandboxes,
        runtime.clone(),
        Convergence::new(agent_wakeup, agent_store, Changes::new()),
        session_wakeup,
    );
    let name = SessionName::new("s1").expect("name");

    assert_eq!(service.list(None).await.expect("sessions").len(), 1);
    service.delete("worker", &name).await.expect("delete session");

    assert!(!runtime.present.get(), "the harness is stopped, not left running");
    assert!(matches!(service.get("worker", &name).await, Err(Error::NotFound)));
    assert_eq!(service.list(None).await.expect("sessions"), []);
    assert!(matches!(
        service.turns("worker", &name, None).await,
        Err(Error::NotFound)
    ));
    assert!(matches!(database.get_session(session.id).await, Err(Error::NotFound)));
    assert!(matches!(service.delete("worker", &name).await, Err(Error::NotFound)));

    agent_task.abort();
    session_task.abort();
}

/// A delete whose harness cannot be stopped yet reports that it is still
/// pending, rather than looking like it was refused.
#[tokio::test(flavor = "local")]
async fn a_delete_that_cannot_stop_the_harness_yet_reports_that_it_is_pending() {
    const TOKEN: &str = "bcbcbcbc-bcbc-4cbc-8cbc-bcbcbcbcbcbc";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, true).await;
    let session_store: Rc<dyn agent::sessions::SessionStore> = Rc::new(database.clone());
    let agent_store: Rc<dyn agent::control_plane::AgentStore> = Rc::new(database.clone());
    let runtime = Rc::new(FakeRuntime::default());
    runtime.stops_failing.set(true);
    let (agent_controller, agent_wakeup) = agent::control_plane::Controller::new(
        agent_store.clone(),
        Rc::new(NoopAgentReconcile),
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected agent reconciliation error: {error}")),
    );
    let sandboxes = Rc::new(agent::sessions::AgentSandboxes::new(agent_store.clone(), sandboxes));
    let (session_controller, session_wakeup) = agent::sessions::Controller::new(
        session_store.clone(),
        Rc::new(agent::sessions::Reconciler::new(
            session_store.clone(),
            sandboxes.clone(),
            runtime.clone(),
            "http://platform-api".into(),
        )),
        Duration::from_mins(1),
        Rc::new(|_, _| {}),
    );
    let agent_task = tokio::task::spawn_local(agent_controller.run());
    let session_task = tokio::task::spawn_local(session_controller.run());
    let service = agent::sessions::Service::new(
        session_store.clone(),
        sandboxes,
        runtime.clone(),
        Convergence::new(agent_wakeup, agent_store, Changes::new()),
        session_wakeup,
    );
    let name = SessionName::new("s1").expect("name");

    let pending = service.delete("worker", &name).await.expect_err("the stop failed");
    assert!(
        pending
            .to_string()
            .contains("is marked for deletion and will be retried"),
        "{pending}"
    );
    assert!(
        database
            .get_session(session.id)
            .await
            .expect("still marked")
            .is_deleting()
    );

    agent_task.abort();
    session_task.abort();
}

async fn turn_completed(database: &persistence::Database, session: &agent::sessions::Session, token: &str) {
    report(database, session, token, ended()).await;
}

/// Applies `evidence` as the launch `token` names reported it.
async fn report(
    database: &persistence::Database,
    session: &agent::sessions::Session,
    token: &str,
    evidence: agent::sessions::Evidence,
) {
    let applied = database
        .apply_reported_evidence(
            session.id,
            &token.parse().expect("launch token"),
            uuid::Uuid::new_v4(),
            evidence,
            time::OffsetDateTime::now_utc(),
        )
        .await
        .expect("report");
    assert!(applied.into_activity().is_some(), "the current launch reported");
}

/// A session nobody has prompted waits for input once its harness takes it, whether the harness
/// reported its start or reports nothing before its first prompt, and is looked at again soon
/// until then (#673).
#[tokio::test(flavor = "local")]
async fn an_unprompted_session_waits_for_input_once_its_harness_takes_it() {
    const TOKEN: &str = "abababab-abab-4bab-8bab-abababababab";
    for started in [false, true] {
        let directory = TempDir::new().expect("temporary directory");
        let (database, sandboxes, session) = running_session(&directory, TOKEN, started).await;
        let runtime = Rc::new(FakeRuntime::default());
        let reconciler = agent::sessions::Reconciler::new(
            Rc::new(database.clone()),
            Rc::new(agent::sessions::AgentSandboxes::new(
                Rc::new(database.clone()),
                sandboxes,
            )),
            runtime.clone(),
            "http://platform-api".into(),
        );
        let status = || async { database.get_session(session.id).await.expect("Session").status };
        if !started {
            let recheck = reconciler.reconcile(session.id).await.expect("pass");
            assert_eq!(status().await.state, agent::sessions::State::Starting);
            assert!(
                matches!(recheck, agent::Recheck::After(delay) if delay <= Duration::from_secs(15)),
                "a launch that cannot take input yet is looked at again soon, not at the next scan"
            );
            runtime.ready_without_report.set(true);
        }
        let recheck = reconciler.reconcile(session.id).await.expect("pass");
        let status = status().await;
        assert_eq!(
            status.state,
            agent::sessions::State::WaitingForInput,
            "started: {started}"
        );
        assert_eq!(status.reported.activity.phase, agent::sessions::Phase::Ready);
        assert!(matches!(recheck, agent::Recheck::Periodically));
    }
}

/// Marks the session's launch as one that handed over a prompt, `ago` before now, and returns a
/// reconciler for it.
async fn prompted_launch(
    database: &persistence::Database,
    sandboxes: Rc<agent::sandbox::Service>,
    session: &agent::sessions::Session,
    ago: time::Duration,
) -> agent::sessions::Reconciler {
    // The store records a launch as prompted when the session has a prompt to hand over, as the
    // database tests show. Here the launch is marked so directly.
    let version = database
        .get_session(session.id)
        .await
        .expect("Session")
        .status
        .reported
        .activity
        .version;
    database
        .apply_evidence_at_version(
            session.id,
            version,
            agent::sessions::Evidence::Launched { prompted: true },
            time::OffsetDateTime::now_utc() - ago,
        )
        .await
        .expect("prompted launch");
    let runtime = Rc::new(FakeRuntime::default());
    runtime.ready_without_report.set(true);
    agent::sessions::Reconciler::new(
        Rc::new(database.clone()),
        Rc::new(agent::sessions::AgentSandboxes::new(
            Rc::new(database.clone()),
            sandboxes,
        )),
        runtime,
        "http://platform-api".into(),
    )
}

/// A session created with a prompt is not ready for input when its harness first takes it: the
/// prompt it was launched with is input that has arrived.
#[tokio::test(flavor = "local")]
async fn a_session_launched_with_a_prompt_is_not_ready_before_its_turn() {
    const TOKEN: &str = "adadadad-adad-4dad-8dad-adadadadadad";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, false).await;
    let reconciler = prompted_launch(&database, sandboxes, &session, time::Duration::ZERO).await;
    let state = || async { database.get_session(session.id).await.expect("Session").status.state };
    reconciler.reconcile(session.id).await.expect("pass");
    assert_eq!(state().await, agent::sessions::State::Starting);
    report(&database, &session, TOKEN, working()).await;
    assert_eq!(state().await, agent::sessions::State::Working);
    turn_completed(&database, &session, TOKEN).await;
    assert_eq!(state().await, agent::sessions::State::WaitingForInput);
}

/// A launch whose prompt has started no turn is looked at again when the prompt's time is up, not
/// after it, so the session reads Starting no longer than that.
#[tokio::test(flavor = "local")]
async fn a_pending_launch_prompt_is_looked_at_again_when_its_time_is_up() {
    const TOKEN: &str = "a1a1a1a1-a1a1-4a1a-8a1a-a1a1a1a1a1a1";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, false).await;
    // Half this launch's age is 12 seconds, and its prompt has 5 left.
    let reconciler = prompted_launch(&database, sandboxes, &session, time::Duration::seconds(25)).await;
    let recheck = reconciler.reconcile(session.id).await.expect("pass");
    assert!(
        matches!(recheck, agent::Recheck::After(delay) if delay <= Duration::from_secs(5)),
        "{recheck:?}"
    );
}

/// A harness that dropped the prompt it was launched with, such as for a sign-in screen, waits
/// for input once the prompt's turn had time to start.
#[tokio::test(flavor = "local")]
async fn a_launch_prompt_that_starts_no_turn_does_not_hold_the_session() {
    const TOKEN: &str = "afafafaf-afaf-4faf-8faf-afafafafafaf";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, false).await;
    let reconciler = prompted_launch(&database, sandboxes, &session, time::Duration::seconds(40)).await;
    reconciler.reconcile(session.id).await.expect("pass");
    assert_eq!(
        database.get_session(session.id).await.expect("Session").status.state,
        agent::sessions::State::WaitingForInput
    );
}

/// A turn blocked on the operator does not hold an archive back: nobody is there to answer it.
#[tokio::test(flavor = "local")]
async fn archiving_does_not_wait_for_a_turn_blocked_on_the_operator() {
    const TOKEN: &str = "aeaeaeae-aeae-4eae-8eae-aeaeaeaeaeae";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, true).await;
    let runtime = Rc::new(FakeRuntime::default());
    let reconciler = agent::sessions::Reconciler::new(
        Rc::new(database.clone()),
        Rc::new(agent::sessions::AgentSandboxes::new(
            Rc::new(database.clone()),
            sandboxes,
        )),
        runtime.clone(),
        "http://platform-api".into(),
    );
    report(&database, &session, TOKEN, working()).await;
    report(&database, &session, TOKEN, blocked()).await;
    database
        .set_session_archived("worker", &session.name, true)
        .await
        .expect("archive");
    reconciler.reconcile(session.id).await.expect("archive pass");
    assert!(!runtime.present.get(), "the blocked turn did not hold the archive");
    assert_eq!(
        database.get_session(session.id).await.expect("Session").status.state,
        agent::sessions::State::Archived
    );
}

/// Archiving waits for the turn in progress, then stops the harness and keeps
/// it stopped; unarchiving leaves it stopped until the next attach.
#[tokio::test(flavor = "local")]
async fn archiving_waits_for_the_turn_and_keeps_the_harness_stopped_until_attached() {
    const TOKEN: &str = "acacacac-acac-4cac-8cac-acacacacacac";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, true).await;
    let runtime = Rc::new(FakeRuntime::default());
    let reconciler = agent::sessions::Reconciler::new(
        Rc::new(database.clone()),
        Rc::new(agent::sessions::AgentSandboxes::new(
            Rc::new(database.clone()),
            sandboxes,
        )),
        runtime.clone(),
        "http://platform-api".into(),
    );
    let name = SessionName::new("s1").expect("name");
    let state = || async { database.get_session(session.id).await.expect("Session").status.state };

    report(&database, &session, TOKEN, working()).await;
    assert_eq!(state().await, agent::sessions::State::Working);
    database
        .set_session_archived("worker", &name, true)
        .await
        .expect("archive");
    reconciler.reconcile(session.id).await.expect("archive pass");
    assert!(runtime.present.get(), "a turn in progress is not cut short");
    assert_eq!(
        state().await,
        agent::sessions::State::Archiving,
        "archived, with its harness still finishing the turn"
    );

    turn_completed(&database, &session, TOKEN).await;
    reconciler.reconcile(session.id).await.expect("archive pass");
    assert!(!runtime.present.get(), "the harness stops once the turn has ended");
    assert_eq!(state().await, agent::sessions::State::Archived);
    let stops = runtime.stop_calls.get();
    reconciler.reconcile(session.id).await.expect("periodic pass");
    assert_eq!(runtime.stop_calls.get(), stops, "an archived session is left alone");

    database
        .set_session_archived("worker", &name, false)
        .await
        .expect("unarchive");
    assert_eq!(
        state().await,
        agent::sessions::State::Idle,
        "Idle at once, before the reconciler settles its lifecycle"
    );
    reconciler.reconcile(session.id).await.expect("unarchive pass");
    assert_eq!(state().await, agent::sessions::State::Idle);
    assert!(runtime.launches.borrow().is_empty(), "unarchiving launches nothing");

    runtime.ready_without_report.set(true);
    database.activate_session(session.id).await.expect("attach");
    reconciler.reconcile(session.id).await.expect("attach pass");
    assert_eq!(
        runtime.launches.borrow().as_slice(),
        [(Some("native-0".to_owned()), None)],
        "the first attach after unarchiving resumes the conversation"
    );
}

/// An archive whose harness could not be stopped stays archived, so
/// unarchiving it never falls through to relaunching the harness.
#[tokio::test(flavor = "local")]
async fn unarchiving_after_a_failed_archive_does_not_relaunch_the_harness() {
    const TOKEN: &str = "adadadad-adad-4dad-8dad-adadadadadad";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, true).await;
    turn_completed(&database, &session, TOKEN).await;
    let runtime = Rc::new(FakeRuntime::default());
    let reconciler = agent::sessions::Reconciler::new(
        Rc::new(database.clone()),
        Rc::new(agent::sessions::AgentSandboxes::new(
            Rc::new(database.clone()),
            sandboxes,
        )),
        runtime.clone(),
        "http://platform-api".into(),
    );
    let name = SessionName::new("s1").expect("name");

    database
        .set_session_archived("worker", &name, true)
        .await
        .expect("archive");
    runtime.fail_stop_once.set(true);
    reconciler
        .reconcile(session.id)
        .await
        .expect_err("a harness that cannot be stopped fails the pass");
    let failed = database.get_session(session.id).await.expect("Session");
    assert_eq!(
        failed.status.state,
        agent::sessions::State::Archiving,
        "archived, with a harness that may still run"
    );
    assert!(failed.status.lifecycle.failure.is_some());

    database
        .set_session_archived("worker", &name, false)
        .await
        .expect("unarchive");
    assert_eq!(
        database.get_session(session.id).await.expect("Session").status.state,
        agent::sessions::State::WaitingForInput,
        "until the pass, the harness the failed stop left running reports for itself, not Idle"
    );
    reconciler.reconcile(session.id).await.expect("unarchive pass");
    let adopted = database.get_session(session.id).await.expect("Session");
    assert_eq!(
        adopted.status.lifecycle.state,
        agent::sessions::LifecycleState::Running,
        "a harness the failed stop left running is adopted"
    );
    assert!(runtime.launches.borrow().is_empty());

    database
        .set_session_archived("worker", &name, true)
        .await
        .expect("archive again");
    runtime.fail_stop_once.set(true);
    reconciler
        .reconcile(session.id)
        .await
        .expect_err("the stop fails again");
    runtime.present.set(false);
    database
        .set_session_archived("worker", &name, false)
        .await
        .expect("unarchive again");
    reconciler.reconcile(session.id).await.expect("unarchive pass");
    assert_eq!(
        database.get_session(session.id).await.expect("Session").status.state,
        agent::sessions::State::Idle,
        "with the harness gone, the session is Idle"
    );
    assert!(runtime.launches.borrow().is_empty());
}

/// A session that only looks mid-turn is archived at once: its harness has
/// exited, or it has been quiet too long to be working.
#[tokio::test(flavor = "local")]
async fn archiving_does_not_wait_for_a_turn_that_is_not_happening() {
    const TOKEN: &str = "afafafaf-afaf-4faf-8faf-afafafafafaf";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, true).await;
    let runtime = Rc::new(FakeRuntime::default());
    let reconciler = agent::sessions::Reconciler::new(
        Rc::new(database.clone()),
        Rc::new(agent::sessions::AgentSandboxes::new(
            Rc::new(database.clone()),
            sandboxes,
        )),
        runtime.clone(),
        "http://platform-api".into(),
    );
    let name = SessionName::new("s1").expect("name");
    let state = || async { database.get_session(session.id).await.expect("Session").status.state };
    // Working, as a never-prompted Claude Code session reads after its start report.
    database
        .apply_reported_evidence(
            session.id,
            &TOKEN.parse().expect("launch token"),
            uuid::Uuid::new_v4(),
            agent::sessions::Evidence::Working { turn: None },
            time::OffsetDateTime::now_utc() - time::Duration::hours(1),
        )
        .await
        .expect("an old report");
    assert_eq!(state().await, agent::sessions::State::Working);

    runtime.idle_seconds.set(3_600);
    database
        .set_session_archived("worker", &name, true)
        .await
        .expect("archive");
    reconciler.reconcile(session.id).await.expect("archive pass");
    assert!(!runtime.present.get(), "a quiet harness is not mid-turn");
    assert_eq!(state().await, agent::sessions::State::Archived);
}

/// Through the service, an archived session cannot be attached until it is
/// unarchived, and the first attach after that works.
#[tokio::test(flavor = "local")]
async fn an_archived_session_is_attached_again_only_after_unarchiving() {
    const TOKEN: &str = "aeaeaeae-aeae-4eae-8eae-aeaeaeaeaeae";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, true).await;
    turn_completed(&database, &session, TOKEN).await;
    let session_store: Rc<dyn agent::sessions::SessionStore> = Rc::new(database.clone());
    let agent_store: Rc<dyn agent::control_plane::AgentStore> = Rc::new(database.clone());
    let runtime = Rc::new(FakeRuntime::default());
    let (agent_controller, agent_wakeup) = agent::control_plane::Controller::new(
        agent_store.clone(),
        Rc::new(NoopAgentReconcile),
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected agent reconciliation error: {error}")),
    );
    let sandboxes = Rc::new(agent::sessions::AgentSandboxes::new(agent_store.clone(), sandboxes));
    let (session_controller, session_wakeup) = agent::sessions::Controller::new(
        session_store.clone(),
        Rc::new(agent::sessions::Reconciler::new(
            session_store.clone(),
            sandboxes.clone(),
            runtime.clone(),
            "http://platform-api".into(),
        )),
        Duration::from_mins(1),
        Rc::new(|_, error| panic!("unexpected session reconciliation error: {error}")),
    );
    let agent_task = tokio::task::spawn_local(agent_controller.run());
    let session_task = tokio::task::spawn_local(session_controller.run());
    let service = agent::sessions::Service::new(
        session_store.clone(),
        sandboxes,
        runtime.clone(),
        Convergence::new(agent_wakeup, agent_store, Changes::new()),
        session_wakeup,
    );
    let name = SessionName::new("s1").expect("name");
    let attach = || {
        service.ensure(
            "worker",
            &name,
            agent::sessions::SessionRequest::default(),
            WaitPolicy::FirstPass,
        )
    };

    let archived = service.set_archived("worker", &name, true).await.expect("archive");
    assert_eq!(archived.status.state, agent::sessions::State::Archived);
    let refused = attach().await.expect_err("archived sessions are not attached");
    assert!(refused.to_string().contains("is archived"), "{refused}");
    service
        .set_archived("worker", &name, true)
        .await
        .expect("archiving again is safe");

    let unarchived = service.set_archived("worker", &name, false).await.expect("unarchive");
    assert_eq!(unarchived.status.state, agent::sessions::State::Idle);
    runtime.ready_without_report.set(true);
    attach().await.expect("the first attach after unarchiving works");

    agent_task.abort();
    session_task.abort();
}

/// A failed archive pass records the session as archived, but a retry still
/// waits for the harness's turn rather than reading that as the turn's end.
#[tokio::test(flavor = "local")]
async fn a_retried_archive_pass_still_waits_for_the_turn() {
    const TOKEN: &str = "a1a1a1a1-a1a1-4a1a-8a1a-a1a1a1a1a1a1";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, true).await;
    let runtime = Rc::new(FakeRuntime::default());
    let reconciler = agent::sessions::Reconciler::new(
        Rc::new(database.clone()),
        Rc::new(agent::sessions::AgentSandboxes::new(
            Rc::new(database.clone()),
            sandboxes,
        )),
        runtime.clone(),
        "http://platform-api".into(),
    );
    database
        .set_session_archived("worker", &SessionName::new("s1").expect("name"), true)
        .await
        .expect("archive");
    runtime.fail_observe_once.set(true);
    reconciler
        .reconcile(session.id)
        .await
        .expect_err("a failed observation fails the pass");

    reconciler.reconcile(session.id).await.expect("retry");
    assert!(runtime.present.get(), "the turn in progress is not cut short");
    turn_completed(&database, &session, TOKEN).await;
    reconciler.reconcile(session.id).await.expect("retry after the turn");
    assert!(!runtime.present.get());
    assert_eq!(
        database.get_session(session.id).await.expect("Session").status.state,
        agent::sessions::State::Archived
    );
}

/// A prompt waiting for its turn keeps waiting while an archive has not yet
/// stopped the harness, and completes with the turn.
#[tokio::test(flavor = "local")]
async fn a_prompt_wait_outlasts_an_archive_that_has_not_stopped_the_harness() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "a2a2a2a2-a2a2-4a2a-8a2a-a2a2a2a2a2a2").await;
    let service = harness.service.clone();
    let name = harness.session.name.clone();
    let mut waiting = tokio::task::spawn_local(async move {
        service
            .prompt("worker", &name, "go", true, Some(Duration::from_secs(5)))
            .await
    });
    harness.await_delivery(&mut waiting).await;
    harness
        .database
        .set_session_archived("worker", &harness.session.name, true)
        .await
        .expect("archive");
    harness
        .database
        .update_session_lifecycle(
            harness.session.id,
            agent::sessions::Lifecycle::archived_with("injected stop failure"),
            0,
        )
        .await
        .expect("a failed archive pass");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!waiting.is_finished(), "the turn is still running");

    harness
        .database
        .apply_reported_evidence(
            harness.session.id,
            &harness.token,
            uuid::Uuid::new_v4(),
            agent::sessions::Evidence::TurnEnded {
                turn: None,
                outcome: agent::sessions::Outcome::Completed,
            },
            time::OffsetDateTime::now_utc(),
        )
        .await
        .expect("turn completed");
    waiting.await.expect("task").expect("the wait ends with the turn");
    harness.finish();
}

/// A client without a terminal can go on with a conversation after a pause: a prompt to an Idle
/// session resumes its harness, as an attach does, and then delivers.
#[tokio::test(flavor = "local")]
async fn a_prompt_resumes_an_idle_session_and_delivers() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start_reconciled(&directory, "a3a3a3a3-a3a3-4a3a-8a3a-a3a3a3a3a3a3").await;
    harness.stop_idle().await;
    harness.runtime.ready_without_report.set(true);

    harness
        .service
        .prompt("worker", &harness.session.name, "go on", false, None)
        .await
        .expect("the prompt resumes the session");

    assert_eq!(
        harness.runtime.launches.borrow().as_slice(),
        [(Some("native-0".to_owned()), None)],
        "the harness resumes its conversation"
    );
    assert_eq!(harness.runtime.sent.borrow().as_slice(), ["go on"]);
    harness.finish();
}

/// A second prompt that arrives while the first one resumes the session waits for the resume
/// instead of failing, since the harness takes input moments later.
#[tokio::test(flavor = "local")]
async fn a_prompt_to_a_resuming_session_waits_for_the_resume_and_delivers() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start_reconciled(&directory, "a4a4a4a4-a4a4-4a4a-8a4a-a4a4a4a4a4a4").await;
    harness.stop_idle().await;
    let prompt = |text: &'static str| {
        let service = harness.service.clone();
        let name = harness.session.name.clone();
        tokio::task::spawn_local(async move { service.prompt("worker", &name, text, false, None).await })
    };

    let first = prompt("first");
    harness.runtime.launch_started.notified().await;
    let second = prompt("second");
    // Let the second prompt see the session Resuming before the harness takes input.
    tokio::time::sleep(Duration::from_millis(300)).await;
    harness.runtime.ready_without_report.set(true);

    first
        .await
        .expect("task")
        .expect("the first prompt resumes the session");
    second
        .await
        .expect("task")
        .expect("the second prompt waits for the resume");
    assert_eq!(harness.runtime.launches.borrow().len(), 1, "the session resumes once");
    let mut sent = harness.runtime.sent.borrow().clone();
    sent.sort();
    assert_eq!(sent, ["first", "second"]);
    harness.finish();
}

/// Records the run state of the agent `worker` as `agentctl stop` and `start` do.
async fn set_worker_run_state(database: &persistence::Database, state: agent::RunState) {
    agent::control_plane::ControlPlane::new(Rc::new(database.clone()), Rc::new(support::IgnoreNotifications))
        .set_run_state("worker", state)
        .await
        .expect("run state");
}

#[tokio::test(flavor = "local")]
async fn work_in_a_stopped_agent_is_refused_without_creating_a_session() {
    const TOKEN: &str = "a1a1a1a1-a1a1-4a1a-8a1a-a1a1a1a1a1a1";
    let directory = TempDir::new().expect("temporary directory");
    let harness = ServiceHarness::start(&directory, TOKEN).await;
    set_worker_run_state(&harness.database, agent::RunState::Stopped).await;
    let stored = harness.database.get_by_name("worker").await.expect("Agent");
    assert!(
        stored.agent.spec.is_stopped(),
        "the run state is stored with the desired state"
    );
    let s1 = SessionName::new("s1").expect("name");
    let is_stopped = |error: &Error| matches!(error, Error::Stopped(name) if name == "worker");

    let error = harness
        .service
        .prompt("worker", &s1, "hello", false, None)
        .await
        .expect_err("nothing runs to prompt");
    assert!(is_stopped(&error), "{error:?}");
    let error = harness
        .service
        .turns("worker", &s1, None)
        .await
        .expect_err("no guest to read");
    assert!(is_stopped(&error), "{error:?}");
    for name in ["s1", "s2"] {
        let name = SessionName::new(name).expect("name");
        let error = harness
            .service
            .ensure("worker", &name, SessionRequest::default(), WaitPolicy::UntilConverged)
            .await
            .expect_err("nothing runs to attach to");
        assert!(is_stopped(&error), "{error:?}");
    }
    assert!(matches!(
        harness
            .database
            .get_agent_session("worker", &SessionName::new("s2").expect("name"))
            .await,
        Err(Error::NotFound)
    ));
    assert!(harness.runtime.sent.borrow().is_empty());
    harness.finish();
}

#[tokio::test(flavor = "local")]
async fn a_session_of_a_stopped_agent_goes_idle_and_the_next_attach_resumes_it() {
    const TOKEN: &str = "b2b2b2b2-b2b2-4b2b-8b2b-b2b2b2b2b2b2";
    let directory = TempDir::new().expect("temporary directory");
    let (database, runtime, reconciler, session) = resume_fixture(&directory, TOKEN).await;
    set_worker_run_state(&database, agent::RunState::Stopped).await;

    reconciler.reconcile(session.id).await.expect("idle");
    let state = |database: persistence::Database| async move {
        database.get_session(session.id).await.expect("Session").status.state
    };
    assert_eq!(state(database.clone()).await, agent::sessions::State::Idle);
    assert!(
        runtime.launch_tokens.borrow().is_empty(),
        "no harness launches in a stopped agent"
    );

    // A start alone launches nothing; the session waits for its next attach.
    set_worker_run_state(&database, agent::RunState::Running).await;
    reconciler.reconcile(session.id).await.expect("still idle");
    assert_eq!(state(database.clone()).await, agent::sessions::State::Idle);
    assert!(runtime.launch_tokens.borrow().is_empty());

    database.activate_session(session.id).await.expect("attach");
    runtime.ready_without_report.set(true);
    reconciler.reconcile(session.id).await.expect("resumed");
    assert_eq!(
        runtime
            .launches
            .borrow()
            .last()
            .and_then(|(resume, _)| resume.as_deref()),
        Some("native-0"),
        "the harness resumes its conversation"
    );
}

/// A session controller over `runtime` and an agent reconciler that settles its sessions, wired as
/// agentd wires them.
fn controllers(
    database: &persistence::Database,
    sandboxes: &Rc<agent::sandbox::Service>,
    runtime: &Rc<FakeRuntime>,
) -> (
    agent::sessions::Controller,
    agent::sessions::Wakeup,
    Rc<agent::control_plane::Reconciler>,
) {
    let store: Rc<dyn agent::sessions::SessionStore> = Rc::new(database.clone());
    let (controller, wakeup) = agent::sessions::Controller::new(
        store.clone(),
        Rc::new(agent::sessions::Reconciler::new(
            store.clone(),
            Rc::new(agent::sessions::AgentSandboxes::new(
                Rc::new(database.clone()),
                sandboxes.clone(),
            )),
            runtime.clone(),
            "http://platform-api".into(),
        )),
        Duration::from_mins(1),
        Rc::new(|_, _| {}),
    );
    let agents = agent::control_plane::Reconciler::new(
        Rc::new(database.clone()),
        sandboxes.clone(),
        agent::progress::ProvisioningState::default(),
    )
    .with_session_notifier(Rc::new(agent::sessions::AgentNotifier::new(
        store,
        wakeup.clone(),
        Rc::new(|_| {}),
    )));
    (controller, wakeup, Rc::new(agents))
}

#[tokio::test(flavor = "local")]
async fn a_session_pass_in_flight_across_a_stop_and_start_launches_no_harness() {
    const TOKEN: &str = "c3c3c3c3-c3c3-4c3c-8c3c-c3c3c3c3c3c3";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, true).await;
    let runtime = Rc::new(FakeRuntime::default());
    let (session_controller, session_wakeup, agents) = controllers(&database, &sandboxes, &runtime);
    let task = tokio::task::spawn_local(session_controller.run());
    session_wakeup.reconcile(session.id).await.expect("startup pass");

    // A pass observing the running harness is held while the agent stops.
    runtime.hold_observe.set(true);
    session_wakeup.notify(session.id);
    runtime.observe_started.notified().await;
    set_worker_run_state(&database, agent::RunState::Stopped).await;
    let stopping = tokio::task::spawn_local({
        let agents = agents.clone();
        let id = session.agent_id;
        async move { agents.reconcile(id).await }
    });
    while !database
        .get(session.agent_id)
        .await
        .expect("Agent")
        .agent
        .status
        .is_stopped()
    {
        tokio::task::yield_now().await;
    }
    // The VM took the harness with it, and nothing launches into a stopped VM.
    runtime.present.set(false);
    runtime.fail_start.set(true);
    // A start is asked for while the stop still waits for its sessions.
    set_worker_run_state(&database, agent::RunState::Running).await;
    runtime.release_observe.notify_one();
    stopping.await.expect("stop task").expect("stop pass");
    runtime.fail_start.set(false);
    let started = runtime.launch_tokens.borrow().len();
    agents.reconcile(session.agent_id).await.expect("start pass");
    session_wakeup
        .reconcile(session.id)
        .await
        .expect("a pass after the start");

    assert_eq!(
        runtime.launch_tokens.borrow().len(),
        started,
        "a start launches no harness; the next attach does"
    );
    assert_eq!(
        database.get_session(session.id).await.expect("Session").status.state,
        agent::sessions::State::Idle
    );
    task.abort();
}

#[tokio::test(flavor = "local")]
async fn a_daemon_that_crashes_while_a_restart_settles_sessions_launches_no_harness_after() {
    const TOKEN: &str = "c3c3c3c3-c3c3-4c3c-8c3c-c3c3c3c3c3c3";
    let directory = TempDir::new().expect("temporary directory");
    let (database, sandboxes, session) = running_session(&directory, TOKEN, true).await;
    let runtime = Rc::new(FakeRuntime::default());
    let (controller, wakeup, agents) = controllers(&database, &sandboxes, &runtime);
    let task = tokio::task::spawn_local(controller.run());
    wakeup.reconcile(session.id).await.expect("startup session pass");

    // A pass observing the running harness is held while the restart stops the agent.
    runtime.hold_observe.set(true);
    wakeup.notify(session.id);
    runtime.observe_started.notified().await;
    agent::control_plane::ControlPlane::new(Rc::new(database.clone()), Rc::new(NoNotifications))
        .restart("worker", false)
        .await
        .expect("restart request");
    let restarting = tokio::task::spawn_local({
        let agents = agents.clone();
        async move { agents.reconcile(session.agent_id).await }
    });
    loop {
        let record = database.get(session.agent_id).await.expect("Agent");
        if record.agent.status.is_stopped() {
            break;
        }
        tokio::task::yield_now().await;
    }
    // agentd ends while the restart waits for that pass to settle.
    restarting.abort();
    task.abort();
    let _ = restarting.await;
    let _ = task.await;
    // The VM took the harness with it. Without backoff, a relaunch would happen at once.
    runtime.present.set(false);
    database
        .reset_session_launch_attempts(session.id)
        .await
        .expect("reset launch backoff");
    assert_eq!(
        database
            .get_session(session.id)
            .await
            .expect("Session")
            .status
            .lifecycle
            .state,
        agent::sessions::LifecycleState::Running,
        "the session missed the stop"
    );

    // agentd starts again, and the agent's pass may run before the session's.
    let (new_controller, new_wakeup, restarted_agents) = controllers(&database, &sandboxes, &runtime);
    let new_sessions = tokio::task::spawn_local(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        new_controller.run().await;
    });
    restarted_agents
        .reconcile(session.agent_id)
        .await
        .expect("resume restart");
    runtime.ready_without_report.set(true);
    new_wakeup
        .reconcile(session.id)
        .await
        .expect("Session pass after recovery");
    new_sessions.abort();
    assert!(
        runtime.launch_tokens.borrow().is_empty(),
        "the restart settles the session before it starts the agent, so it stays Idle until attached"
    );
    assert_eq!(
        database.get_session(session.id).await.expect("Session").status.state,
        agent::sessions::State::Idle
    );
}

struct NoNotifications;

impl agent::control_plane::Notifier for NoNotifications {
    fn notify(&self, _id: AgentId) {}
}

#[tokio::test(flavor = "local")]
async fn an_attach_resumes_an_idle_session_and_starts_its_terminal() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start_reconciled(&directory, "a5a5a5a5-a5a5-4a5a-8a5a-a5a5a5a5a5a5").await;
    harness.stop_idle().await;
    harness.runtime.ready_without_report.set(true);

    let (session, _sandbox, _terminal) = harness
        .service
        .attach(
            "worker",
            &harness.session.name,
            sandbox::terminal::TerminalSize::DEFAULT,
        )
        .await
        .expect("the attach resumes the session");

    assert_eq!(session.status.lifecycle.state, agent::sessions::LifecycleState::Running);
    assert_eq!(
        harness.runtime.launches.borrow().as_slice(),
        [(Some("native-0".to_owned()), None)],
        "the harness resumes its conversation"
    );
    assert_eq!(harness.runtime.terminals.borrow().as_slice(), ["s1"]);
    harness.finish();
}

#[tokio::test(flavor = "local")]
async fn an_attach_to_an_archived_session_neither_resumes_it_nor_starts_a_terminal() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start_reconciled(&directory, "a6a6a6a6-a6a6-4a6a-8a6a-a6a6a6a6a6a6").await;
    harness.stop_idle().await;
    harness
        .service
        .set_archived("worker", &harness.session.name, true)
        .await
        .expect("archive");

    let error = harness
        .service
        .attach(
            "worker",
            &harness.session.name,
            sandbox::terminal::TerminalSize::DEFAULT,
        )
        .await
        .expect_err("archived");

    assert!(error.to_string().contains("is archived"), "{error}");
    assert_eq!(harness.runtime.launches.borrow().len(), 0);

    assert_eq!(harness.runtime.terminals.borrow().len(), 0);
    harness.finish();
}

#[tokio::test(flavor = "local")]
async fn an_attach_in_a_stopped_agent_is_refused() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "a7a7a7a7-a7a7-4a7a-8a7a-a7a7a7a7a7a7").await;
    set_worker_run_state(&harness.database, agent::RunState::Stopped).await;

    let error = harness
        .service
        .attach(
            "worker",
            &harness.session.name,
            sandbox::terminal::TerminalSize::DEFAULT,
        )
        .await
        .expect_err("nothing runs to attach to");

    assert!(matches!(&error, Error::Stopped(name) if name == "worker"), "{error:?}");
    assert_eq!(harness.runtime.terminals.borrow().len(), 0);
    harness.finish();
}

/// A turn starting without an ID, as a harness that gives none reports it.
const fn working() -> agent::sessions::Evidence {
    agent::sessions::Evidence::Working { turn: None }
}

/// A turn blocked on a permission prompt.
const fn blocked() -> agent::sessions::Evidence {
    agent::sessions::Evidence::Blocked {
        kind: agent::sessions::BlockerKind::Permission,
        request: None,
    }
}

/// A turn completing without an ID.
const fn ended() -> agent::sessions::Evidence {
    agent::sessions::Evidence::TurnEnded {
        turn: None,
        outcome: agent::sessions::Outcome::Completed,
    }
}

/// The prompt's turn ends and a turn that follows it at once blocks on the operator: the wait
/// ends, since the session waits for input.
#[tokio::test(flavor = "local")]
async fn the_wait_ends_on_a_turn_end_with_a_blocked_follow_up_turn() {
    let directory = TempDir::new().expect("directory");
    let harness = ServiceHarness::start(&directory, "9a9a9a9a-9a9a-4a9a-8a9a-9a9a9a9a9a9a").await;
    harness.runtime.fail_transcript.set(true);
    let mut waiting = harness.prompt("go");
    harness.await_delivery(&mut waiting).await;
    for event in [working(), ended(), working(), blocked()] {
        harness.report(event).await;
    }
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("the prompt's turn ended")
        .expect("task")
        .expect("prompt");
    harness.finish();
}
