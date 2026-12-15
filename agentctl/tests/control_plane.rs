#![allow(clippy::expect_used)]

use crate::support;

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

use agent::{
    AgentId, Condition, ConditionStatus, EnvironmentSpec, Error, FailureKind, MountSpec, NestedSandboxes, SecretSpec,
    Status,
    control_plane::{
        AgentRecord, AgentStore, ControlPlane, Controller, Convergence, HostDisk, Notifier, Reconciler, WaitPolicy,
        memory,
    },
    local::disk::{DiskSpace, LowDiskThreshold},
    progress::{OutputPosition, ProvisioningState, SandboxObserver},
    resources::Changes,
    sandbox::{
        ExecutionService, PlatformAdapter, PlatformSetup, Provider, ProviderEnsureOutcome, ProviderId, Service,
        UNRESPONSIVE_AFTER, resolve_nested_sandboxes,
    },
};
use sandbox::{
    EnsureSandboxRequest, GuestHeartbeat, LocalFuture, Platform, RetentionPolicy, RootFilesystem, SandboxHandle,
    SandboxName, SandboxPath, SandboxService,
    backend::SandboxBackend as _,
    init::InitSystem,
    memory as sandbox_memory,
    network::{NetworkEndpointSelection, PacketMedium},
};
use tokio::sync::Notify;

use support::{TempDirectory, agent};

#[derive(Default)]
struct NotificationCounter(Cell<usize>);

impl Notifier for NotificationCounter {
    fn notify(&self, _id: AgentId) {
        self.0.set(self.0.get() + 1);
    }
}

#[derive(Default)]
struct SessionNotificationCounter(Cell<usize>);

impl agent::control_plane::SessionNotifier for SessionNotificationCounter {
    fn notify(&self, _id: AgentId) {
        self.0.set(self.0.get() + 1);
    }

    fn settle(&self, id: AgentId) -> LocalFuture<'_, ()> {
        self.notify(id);
        Box::pin(async {})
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

struct Blocking {
    agent: AgentId,
    calls: Rc<Cell<usize>>,
    started: Rc<Notify>,
    release: Rc<Notify>,
}

/// A change to a directory's contents.
pub(crate) type SourceChange = Box<dyn Fn()>;

pub(crate) struct MemoryProvider {
    id: ProviderId,
    service: SandboxService,
    default_architecture: String,
    blocking: Option<Blocking>,
    report_runtime_restart: Rc<Cell<bool>>,
    /// Stops that fail before stopping anything, as a runtime that cannot be reached does.
    failing_stops: Rc<Cell<usize>>,
    /// Stops that let the guest shut down.
    stops: Rc<Cell<usize>>,
    /// Stops that ended the sandbox at once.
    kills: Rc<Cell<usize>>,
    /// Graceful stops never finish, as for a guest that ignores the shutdown; kills still do.
    hanging_stops: Rc<Cell<bool>>,
    /// Whether nested sandboxes are offered, or why not.
    nested_sandboxes_offered: Rc<RefCell<Result<(), String>>>,
    /// What preparation says of the logins it found missing.
    missing_logins: Rc<RefCell<Vec<String>>>,
    /// Runs after each directory copy is taken, as a change to the source while it is copied would.
    pub(crate) while_copying: Rc<RefCell<Option<SourceChange>>>,
    /// Volume deletions that fail, as a Provider that cannot be reached does.
    pub(crate) failing_volume_deletes: Rc<Cell<usize>>,
}

impl MemoryProvider {
    pub(crate) fn new(backend: Rc<sandbox_memory::Provider>) -> Self {
        Self {
            id: ProviderId::new("memory").expect("Provider ID"),
            service: SandboxService::new(backend).with_network_backend(Rc::new(
                sandbox_memory::NetworkBackend::for_endpoint(
                    "memory",
                    NetworkEndpointSelection::Packet(PacketMedium::Ethernet),
                ),
            )),
            default_architecture: Platform::native("linux").architecture,
            blocking: None,
            report_runtime_restart: Rc::new(Cell::new(false)),
            failing_stops: Rc::new(Cell::new(0)),
            stops: Rc::new(Cell::new(0)),
            kills: Rc::new(Cell::new(0)),
            hanging_stops: Rc::new(Cell::new(false)),
            nested_sandboxes_offered: Rc::new(RefCell::new(Err("the memory backend cannot nest".into()))),
            missing_logins: Rc::new(RefCell::new(Vec::new())),
            while_copying: Rc::new(RefCell::new(None)),
            failing_volume_deletes: Rc::new(Cell::new(0)),
        }
    }

    async fn stop_sandbox(&self, record: &AgentRecord) -> Result<(), Error> {
        if let Some(remaining) = self.failing_stops.get().checked_sub(1) {
            self.failing_stops.set(remaining);
            return Err(Error::Sandbox(sandbox::Error::Backend("runtime unreachable".into())));
        }
        self.service.stop(&record.sandbox_name()?).await.map_err(Error::from)
    }

    fn with_blocking(mut self, blocking: Blocking) -> Self {
        self.blocking = Some(blocking);
        self
    }
}

impl Provider for MemoryProvider {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    fn supports<'a>(&'a self, record: &'a AgentRecord) -> LocalFuture<'a, Result<bool, Error>> {
        Box::pin(async move { Ok(record.agent.spec.sandbox.platform.os == "linux") })
    }

    fn ensure<'a>(
        &'a self,
        record: &'a AgentRecord,
        environment: std::collections::BTreeMap<String, String>,
        _progress: sandbox::ProgressReporter,
    ) -> LocalFuture<'a, Result<ProviderEnsureOutcome, Error>> {
        Box::pin(async move {
            if let Some(blocking) = &self.blocking
                && record.id == blocking.agent
            {
                let call = blocking.calls.get() + 1;
                blocking.calls.set(call);
                if call == 1 {
                    blocking.started.notify_one();
                    blocking.release.notified().await;
                }
            }
            let nested_sandboxes = resolve_nested_sandboxes(
                record.agent.spec.sandbox.resources.nested_sandboxes,
                self.nested_sandboxes_offered.borrow().clone(),
            )?;
            let spec = record
                .agent
                .spec
                .sandbox
                .resolve_from(&record.source_directory, &self.default_architecture)?;
            // Like Microsandbox, starting a stopped sandbox restarts its runtime.
            let was_stopped = self
                .service
                .inspect(&record.sandbox_name()?)
                .await
                .is_ok_and(|sandbox| sandbox.state == sandbox::SandboxState::Stopped);
            let sandbox = self
                .service
                .ensure(
                    &EnsureSandboxRequest::new(record.sandbox_name()?, spec)
                        .with_hostname(record.sandbox_hostname()?)
                        .with_mounts(record.sandbox_mounts())
                        .with_environment(environment),
                )
                .await
                .map_err(Error::from)?;
            Ok(ProviderEnsureOutcome {
                sandbox,
                logins: std::collections::BTreeMap::new(),
                nested_sandboxes,
                runtime_restarted: self.report_runtime_restart.replace(false) || was_stopped,
                harnesses: record
                    .agent
                    .spec
                    .harnesses
                    .iter()
                    .map(|installation| installation.kind)
                    .collect(),
                accounts: agent::sandbox::AccountSetup {
                    missing_logins: self.missing_logins.borrow().clone(),
                    ..agent::sandbox::AccountSetup::default()
                },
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
        self.stops.set(self.stops.get() + 1);
        Box::pin(async move {
            if self.hanging_stops.get() {
                std::future::pending::<()>().await;
            }
            self.stop_sandbox(record).await
        })
    }

    fn kill<'a>(&'a self, record: &'a AgentRecord) -> LocalFuture<'a, Result<(), Error>> {
        self.kills.set(self.kills.get() + 1);
        Box::pin(self.stop_sandbox(record))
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
        Box::pin(async move {
            let volume = self.service.ensure_volume(request).forward(&progress).await?;
            if let Some(change) = self.while_copying.borrow().as_ref() {
                change();
            }
            Ok(volume)
        })
    }

    fn find_volume<'a>(
        &'a self,
        name: &'a sandbox::volume::VolumeName,
    ) -> LocalFuture<'a, Result<sandbox::volume::Volume, Error>> {
        Box::pin(async move { Ok(self.service.find_volume(name).await?) })
    }

    fn delete_volume<'a>(&'a self, id: &'a sandbox::volume::VolumeId) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if let Some(remaining) = self.failing_volume_deletes.get().checked_sub(1) {
                self.failing_volume_deletes.set(remaining);
                return Err(Error::Sandbox(sandbox::Error::Backend("runtime unreachable".into())));
            }
            Ok(self.service.delete_volume(id).await?)
        })
    }

    fn host_disk(&self) -> LocalFuture<'_, Result<Option<DiskSpace>, Error>> {
        Box::pin(async { Ok(None) })
    }
}

struct UnsupportedProvider {
    id: ProviderId,
}

/// A planned sandbox ensure failure.
///
/// A permanent failure fails every pass, as agentd's Providers do until the
/// manifest or `.env` changes. A transient failure fails only the pass that
/// takes it.
#[derive(Clone)]
pub(crate) enum PlannedFailure {
    Invalid(String),
    /// The sandbox provider rejects the request itself (an SDK `InvalidRequest`).
    Rejected,
    /// Floods telemetry past the lossy channel's capacity, then fails as invalid.
    InvalidAfterFlood(String),
    Transient(String),
    /// Fails transiently on every pass until `ended` is set.
    Outage {
        message: String,
        ended: Rc<Cell<bool>>,
    },
}

const TELEMETRY_FLOOD: usize = 4_096;

pub(crate) struct PlannedProvider {
    inner: MemoryProvider,
    failures: RefCell<VecDeque<PlannedFailure>>,
    /// The space it reports on the host filesystem holding its sandboxes.
    pub(crate) disk: Cell<Option<DiskSpace>>,
    /// How it answers when asked for [`Self::disk`].
    disk_measurement: Cell<Measurement>,
    /// How it answers when asked to measure a root disk.
    measurement: Cell<Measurement>,
}

/// How [`PlannedProvider`] answers when asked to measure a disk.
#[derive(Clone, Copy, Default)]
enum Measurement {
    /// As its backend measures it.
    #[default]
    Measured,
    Failing,
    /// Never, as a stalled filesystem would.
    Hanging,
}

impl PlannedProvider {
    pub(crate) fn new(
        backend: Rc<sandbox_memory::Provider>,
        failures: impl IntoIterator<Item = PlannedFailure>,
    ) -> Self {
        Self {
            inner: MemoryProvider::new(backend),
            failures: RefCell::new(failures.into_iter().collect()),
            disk: Cell::new(None),
            disk_measurement: Cell::new(Measurement::default()),
            measurement: Cell::new(Measurement::default()),
        }
    }

    fn with_host_disk(self, disk: DiskSpace) -> Self {
        self.disk.set(Some(disk));
        self
    }
}

impl Provider for PlannedProvider {
    fn id(&self) -> &ProviderId {
        self.inner.id()
    }

    fn supports<'a>(&'a self, record: &'a AgentRecord) -> LocalFuture<'a, Result<bool, Error>> {
        self.inner.supports(record)
    }

    fn ensure<'a>(
        &'a self,
        record: &'a AgentRecord,
        environment: std::collections::BTreeMap<String, String>,
        progress: sandbox::ProgressReporter,
    ) -> LocalFuture<'a, Result<ProviderEnsureOutcome, Error>> {
        let planned = {
            let mut failures = self.failures.borrow_mut();
            if matches!(failures.front(), Some(PlannedFailure::Outage { ended, .. }) if ended.get()) {
                failures.pop_front();
            }
            if matches!(failures.front(), Some(PlannedFailure::Transient(_))) {
                failures.pop_front()
            } else {
                failures.front().cloned()
            }
        };
        match planned {
            Some(PlannedFailure::Invalid(message)) => Box::pin(async move { Err(Error::Invalid(message)) }),
            Some(PlannedFailure::Rejected) => Box::pin(async move {
                Err(Error::Sandbox(sandbox::Error::Invalid {
                    field: "spec.resources.cpu",
                    reason: "fractional CPUs are not supported",
                }))
            }),
            Some(PlannedFailure::InvalidAfterFlood(message)) => Box::pin(async move {
                let _phase = progress.start_phase(sandbox::SandboxPhase::ImagePrepare).await;
                let step = progress
                    .steps()
                    .start_measured_step("Pull layer", sandbox::ProgressUnit::Bytes, None)
                    .await;
                for completed in 0..TELEMETRY_FLOOD {
                    step.report(completed as u64, None).await;
                }
                Err(Error::Invalid(message))
            }),
            Some(PlannedFailure::Transient(message) | PlannedFailure::Outage { message, .. }) => Box::pin(async move {
                let _phase = progress.start_phase(sandbox::SandboxPhase::SandboxStart).await;
                Err(Error::Sandbox(sandbox::Error::Backend(message)))
            }),
            None => self.inner.ensure(record, environment, progress),
        }
    }

    fn open<'a>(
        &'a self,
        record: &'a AgentRecord,
        id: &'a sandbox::SandboxId,
    ) -> LocalFuture<'a, Result<SandboxHandle, Error>> {
        self.inner.open(record, id)
    }

    fn root_filesystem_usage<'a>(
        &'a self,
        id: &'a sandbox::SandboxId,
    ) -> LocalFuture<'a, Result<sandbox::RootFilesystemUsage, Error>> {
        match self.measurement.get() {
            Measurement::Measured => self.inner.root_filesystem_usage(id),
            Measurement::Failing => {
                Box::pin(async { Err(Error::Sandbox(sandbox::Error::Backend("cannot read the disk".into()))) })
            }
            Measurement::Hanging => Box::pin(std::future::pending()),
        }
    }

    fn stop<'a>(&'a self, record: &'a AgentRecord) -> LocalFuture<'a, Result<(), Error>> {
        self.inner.stop(record)
    }

    fn kill<'a>(&'a self, record: &'a AgentRecord) -> LocalFuture<'a, Result<(), Error>> {
        self.inner.kill(record)
    }

    fn release<'a>(&'a self, record: &'a AgentRecord) -> LocalFuture<'a, Result<(), Error>> {
        self.inner.release(record)
    }

    fn ensure_volume(
        &self,
        request: sandbox::volume::EnsureVolumeRequest,
        progress: sandbox::ProgressReporter,
    ) -> LocalFuture<'_, Result<sandbox::volume::Volume, Error>> {
        self.inner.ensure_volume(request, progress)
    }

    fn find_volume<'a>(
        &'a self,
        name: &'a sandbox::volume::VolumeName,
    ) -> LocalFuture<'a, Result<sandbox::volume::Volume, Error>> {
        self.inner.find_volume(name)
    }

    fn delete_volume<'a>(&'a self, id: &'a sandbox::volume::VolumeId) -> LocalFuture<'a, Result<(), Error>> {
        self.inner.delete_volume(id)
    }

    fn host_disk(&self) -> LocalFuture<'_, Result<Option<DiskSpace>, Error>> {
        let disk = self.disk.get();
        match self.disk_measurement.get() {
            Measurement::Measured => Box::pin(async move { Ok(disk) }),
            Measurement::Failing => {
                Box::pin(async { Err(Error::Sandbox(sandbox::Error::Backend("cannot read the disk".into()))) })
            }
            Measurement::Hanging => Box::pin(std::future::pending()),
        }
    }
}

impl UnsupportedProvider {
    fn new() -> Self {
        Self {
            id: ProviderId::new("unsupported").expect("Provider ID"),
        }
    }
}

impl Provider for UnsupportedProvider {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    fn supports<'a>(&'a self, _record: &'a AgentRecord) -> LocalFuture<'a, Result<bool, Error>> {
        Box::pin(async { Ok(false) })
    }

    fn ensure<'a>(
        &'a self,
        _record: &'a AgentRecord,
        _environment: std::collections::BTreeMap<String, String>,
        _progress: sandbox::ProgressReporter,
    ) -> LocalFuture<'a, Result<ProviderEnsureOutcome, Error>> {
        Box::pin(async { Err(Error::Invalid("unsupported Provider was selected".into())) })
    }

    fn open<'a>(
        &'a self,
        _record: &'a AgentRecord,
        _id: &'a sandbox::SandboxId,
    ) -> LocalFuture<'a, Result<SandboxHandle, Error>> {
        Box::pin(async { Err(Error::Invalid("unsupported Provider was selected".into())) })
    }

    fn root_filesystem_usage<'a>(
        &'a self,
        _id: &'a sandbox::SandboxId,
    ) -> LocalFuture<'a, Result<sandbox::RootFilesystemUsage, Error>> {
        Box::pin(async { Err(Error::Invalid("unsupported Provider was selected".into())) })
    }

    fn stop<'a>(&'a self, _record: &'a AgentRecord) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(async { Err(Error::Invalid("unsupported Provider was selected".into())) })
    }

    fn kill<'a>(&'a self, record: &'a AgentRecord) -> LocalFuture<'a, Result<(), Error>> {
        self.stop(record)
    }

    fn release<'a>(&'a self, _record: &'a AgentRecord) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(async { Err(Error::Invalid("unsupported Provider was selected".into())) })
    }

    fn ensure_volume(
        &self,
        _request: sandbox::volume::EnsureVolumeRequest,
        _progress: sandbox::ProgressReporter,
    ) -> LocalFuture<'_, Result<sandbox::volume::Volume, Error>> {
        Box::pin(async { Err(Error::Invalid("unsupported Provider was selected".into())) })
    }

    fn find_volume<'a>(
        &'a self,
        _name: &'a sandbox::volume::VolumeName,
    ) -> LocalFuture<'a, Result<sandbox::volume::Volume, Error>> {
        Box::pin(async { Err(Error::Invalid("unsupported Provider was selected".into())) })
    }

    fn delete_volume<'a>(&'a self, _id: &'a sandbox::volume::VolumeId) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(async { Err(Error::Invalid("unsupported Provider was selected".into())) })
    }

    fn host_disk(&self) -> LocalFuture<'_, Result<Option<DiskSpace>, Error>> {
        Box::pin(async { Ok(None) })
    }
}

pub(crate) fn sandbox_service(provider: Rc<dyn Provider>) -> Rc<Service> {
    Rc::new(Service::new([provider], [Rc::new(NoopPlatform) as Rc<dyn PlatformAdapter>]).expect("Sandbox service"))
}

fn reconciler(store: Rc<dyn AgentStore>, provider: Rc<dyn Provider>) -> Reconciler {
    Reconciler::new(store, sandbox_service(provider), ProvisioningState::default())
}

struct Fixture {
    store: Rc<memory::InMemoryAgentStore>,
    backend: Rc<sandbox_memory::Provider>,
    control_plane: ControlPlane,
    reconciler: Reconciler,
}

fn fixture() -> Fixture {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider: Rc<dyn Provider> = Rc::new(MemoryProvider::new(backend.clone()));
    Fixture {
        control_plane: ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default())),
        reconciler: reconciler(store.clone(), provider),
        store,
        backend,
    }
}

fn apply_request(name: &str) -> agent::control_plane::ApplyRequest {
    apply_request_in(name, std::env::temp_dir().join("agent-platform-source"))
}

fn apply_request_in(name: &str, source_directory: PathBuf) -> agent::control_plane::ApplyRequest {
    agent::control_plane::ApplyRequest {
        manifest_path: Some(source_directory.join("agent.yaml")),
        env_file: None,
        binds: Vec::new(),
        source_directory,
        create_only: false,
        allow_exposed_files: std::collections::BTreeSet::new(),
        allow_low_disk: false,
        agent: agent(name),
    }
}

fn sandbox_name(record: &AgentRecord) -> SandboxName {
    SandboxName::new(format!("agent-{}", record.id)).expect("Agent ID should form a valid sandbox name")
}

/// The files an error says the agent would read, each within its folder and whether it is an
/// environment file. Another error is its message, so an assertion shows it.
fn exposed(error: &Error) -> Vec<(PathBuf, bool)> {
    match error {
        Error::ExposedFiles(files) => files
            .iter()
            .map(|file| (file.relative().to_path_buf(), file.environment_file.is_some()))
            .collect(),
        other => vec![(PathBuf::from(other.to_string()), false)],
    }
}

/// The paths of the files an error says the agent would read, which a client names once the person
/// agrees; none for another error.
fn agreed(error: &Error) -> std::collections::BTreeSet<PathBuf> {
    match error {
        Error::ExposedFiles(files) => files.iter().map(|file| file.path.clone()).collect(),
        _ => std::collections::BTreeSet::new(),
    }
}

async fn stored(fixture: &Fixture, name: &str) -> AgentRecord {
    fixture.store.get_by_name(name).await.expect("stored agent")
}

async fn reconcile(fixture: &Fixture, name: &str) {
    let id = stored(fixture, name).await.id;
    fixture.reconciler.reconcile(id).await.expect("reconcile");
}

#[tokio::test(flavor = "local")]
async fn apply_stores_desired_state_without_running_inline() {
    let fixture = fixture();
    let applied = fixture
        .control_plane
        .apply(apply_request("worker"))
        .await
        .expect("apply");

    assert_eq!(applied.metadata.generation, 1);
    assert_eq!(
        applied.spec.sandbox.platform.architecture,
        Some(Platform::native("linux").architecture)
    );
    assert_eq!(fixture.backend.count(), 0);
    assert_eq!(applied.status.conditions, []);
}

/// `apply` warns once the room the agents' root disks can still grow into, their capacity less
/// what the host already allocated to them, is more than the filesystem holding them has free.
#[tokio::test(flavor = "local")]
async fn apply_warns_when_the_root_disks_can_outgrow_the_free_space() {
    const GIB: u64 = 1 << 30;
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let provider = Rc::new(PlannedProvider::new(Rc::new(sandbox_memory::Provider::new()), []));
    let sandboxes = sandbox_service(provider.clone());
    let control_plane =
        ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default())).with_sandboxes(sandboxes.clone());
    let reconciler = Reconciler::new(store.clone(), sandboxes, ProvisioningState::default());
    let free = |available: u64| {
        provider.disk.set(Some(DiskSpace {
            available,
            total: 100 * GIB,
        }));
    };
    let overcommitted = |agent: &agent::Agent| {
        agent
            .status
            .conditions
            .iter()
            .find(|condition| condition.kind == Condition::HOST_DISK_OVERCOMMITTED)
            .cloned()
    };

    free(10 * GIB);
    let first = control_plane
        .apply(with_direct_root(apply_request("first")))
        .await
        .expect("apply");
    assert_eq!(overcommitted(&first), None, "4 GiB can grow into 10 GiB free");
    // Its sandbox exists now, so its disk is measured rather than taken from the manifest.
    reconciler
        .reconcile(store.get_by_name("first").await.expect("stored agent").id)
        .await
        .expect("reconcile");
    let second = control_plane
        .apply(with_direct_root(apply_request("second")))
        .await
        .expect("apply");
    assert_eq!(overcommitted(&second), None, "8 GiB can grow into 10 GiB free");

    free(6 * GIB);
    let again = control_plane
        .apply(with_direct_root(apply_request("second")))
        .await
        .expect("apply");
    let warning = overcommitted(&again).expect("8 GiB cannot grow into 6 GiB free");
    assert_eq!(warning.status, ConditionStatus::True);
    assert!(
        warning.message.contains("8.0 GiB") && warning.message.contains("6.0 GiB"),
        "says how much the disks can grow and what is free: {}",
        warning.message
    );
    assert!(
        Condition::any_ready(&control_plane.get("first").await.expect("get agent").status.conditions),
        "it is advice, and the agents run"
    );
    assert!(
        overcommitted(&store.get_by_name("second").await.expect("stored agent").agent).is_none(),
        "the warning is not stored"
    );
}

/// Applies two agents of 4 GiB each, with sandboxes, beside 6 GiB free, so that `apply` warns
/// while their disks can be measured, and returns what [`PlannedProvider`] measures them with.
async fn overcommitted_fixture() -> (ControlPlane, Rc<PlannedProvider>) {
    const GIB: u64 = 1 << 30;
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let provider = Rc::new(
        PlannedProvider::new(Rc::new(sandbox_memory::Provider::new()), []).with_host_disk(DiskSpace {
            available: 6 * GIB,
            total: 100 * GIB,
        }),
    );
    let sandboxes = sandbox_service(provider.clone());
    let control_plane =
        ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default())).with_sandboxes(sandboxes.clone());
    let reconciler = Reconciler::new(store.clone(), sandboxes, ProvisioningState::default());
    for name in ["first", "second"] {
        control_plane
            .apply(with_direct_root(apply_request(name)))
            .await
            .expect("apply");
        reconciler
            .reconcile(store.get_by_name(name).await.expect("stored agent").id)
            .await
            .expect("reconcile");
    }
    let measured = control_plane
        .apply(with_direct_root(apply_request("second")))
        .await
        .expect("apply");
    assert!(
        overcommit_warning(&measured).is_some(),
        "8 GiB cannot grow into 6 GiB free"
    );
    (control_plane, provider)
}

fn overcommit_warning(agent: &agent::Agent) -> Option<&Condition> {
    agent
        .status
        .conditions
        .iter()
        .find(|condition| condition.kind == Condition::HOST_DISK_OVERCOMMITTED)
}

/// A disk `apply` cannot measure may have grown close to its capacity already, so counting it at
/// its whole capacity could warn of growth there is no room for. `apply` leaves the warning out.
#[tokio::test(flavor = "local")]
async fn apply_leaves_the_overcommit_warning_out_when_a_disk_cannot_be_measured() {
    let (control_plane, provider) = overcommitted_fixture().await;

    provider.measurement.set(Measurement::Failing);
    let applied = control_plane
        .apply(with_direct_root(apply_request("second")))
        .await
        .expect("apply");

    assert_eq!(overcommit_warning(&applied), None);
}

/// The agent is stored before its disks are measured, so a filesystem that stalls the measurement
/// costs `apply` the warning rather than its response.
#[tokio::test(flavor = "local", start_paused = true)]
async fn apply_answers_without_the_overcommit_warning_when_measuring_stalls() {
    let (control_plane, provider) = overcommitted_fixture().await;

    provider.measurement.set(Measurement::Hanging);
    let applied = tokio::time::timeout(
        Duration::from_secs(60),
        control_plane.apply(with_direct_root(apply_request("second"))),
    )
    .await
    .expect("apply answers while the measurement stalls")
    .expect("apply");

    assert_eq!(overcommit_warning(&applied), None);
}

#[tokio::test(flavor = "local")]
async fn every_agent_reports_a_low_host_disk_until_space_returns() {
    const GIB: u64 = 1 << 30;
    let changes = Changes::new();
    let mut fixture = fixture();
    // The Provider reports the filesystem holding its sandboxes' disks, which need not be agentd's
    // home, so the warning follows what it reports.
    let provider = Rc::new(PlannedProvider::new(fixture.backend.clone(), []));
    let host_disk = HostDisk::new(
        sandbox_service(provider.clone()),
        LowDiskThreshold::Share(500),
        changes.clone(),
    );
    fixture.control_plane = ControlPlane::new(fixture.store.clone(), Rc::new(NotificationCounter::default()))
        .with_host_disk(host_disk.clone());
    for name in ["running", "pending"] {
        fixture.control_plane.apply(apply_request(name)).await.expect("apply");
    }
    reconcile(&fixture, "running").await;
    let threshold = LowDiskThreshold::Share(500);
    let host_disk_low = |agent: &agent::Agent| {
        agent
            .status
            .conditions
            .iter()
            .find(|condition| condition.kind == Condition::HOST_DISK_LOW)
            .cloned()
    };
    let reports = |available: u64| {
        provider.disk.set(Some(DiskSpace {
            available,
            total: 1_000 * GIB,
        }));
    };

    reports(100 * GIB);
    host_disk.measure(threshold).await;
    let before = changes.revision();
    reports(GIB);
    host_disk.measure(threshold).await;
    assert_ne!(changes.revision(), before, "watchers learn that the filesystem is low");
    let listed = fixture.control_plane.list().await.expect("list agents");
    assert_eq!(listed.len(), 2);
    for agent in &listed {
        let low = host_disk_low(agent).unwrap_or_else(|| panic!("{} reports the low filesystem", agent.metadata.name));
        assert_eq!(low.status, ConditionStatus::True);
        assert!(
            low.message.contains("1.0 GiB") && low.message.contains("5%"),
            "says what is free and the threshold: {}",
            low.message
        );
        assert!(low.last_transition_time.is_some());
    }
    let running = fixture.control_plane.get("running").await.expect("get agent");
    assert!(
        Condition::any_ready(&running.status.conditions),
        "a low filesystem does not stop an agent"
    );
    assert!(host_disk_low(&running).is_some());

    reconcile(&fixture, "running").await;
    assert!(
        host_disk_low(&stored(&fixture, "running").await.agent).is_none(),
        "the warning is worked out when read, not stored"
    );

    reports(100 * GIB);
    host_disk.measure(threshold).await;
    let listed = fixture.control_plane.list().await.expect("list agents");
    assert!(
        listed.iter().all(|agent| host_disk_low(agent).is_none()),
        "the warning clears"
    );
}

/// A control plane with one stopped agent, `worker`, beside a filesystem of 1,000 GiB with
/// `available` free, which the returned Provider reports and agentd has not measured yet. Below
/// 50 GiB it is low.
async fn stopped_beside_host_disk(available: u64) -> (ControlPlane, HostDisk, Rc<PlannedProvider>) {
    let fixture = fixture();
    let provider = Rc::new(PlannedProvider::new(fixture.backend.clone(), []));
    provider.disk.set(Some(DiskSpace {
        available,
        total: 1_000 * GIB,
    }));
    let host_disk = HostDisk::new(
        sandbox_service(provider.clone()),
        LowDiskThreshold::Share(500),
        Changes::new(),
    );
    let control_plane = ControlPlane::new(fixture.store.clone(), Rc::new(NotificationCounter::default()))
        .with_host_disk(host_disk.clone());
    control_plane
        .apply(agent::control_plane::ApplyRequest {
            allow_low_disk: true,
            ..apply_request("worker")
        })
        .await
        .expect("apply");
    control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    (control_plane, host_disk, provider)
}

const GIB: u64 = 1 << 30;

/// The periodic measurement can be up to 30 seconds old, and a build writes gigabytes in that
/// time, so a start is checked against the free space when it is asked for.
#[tokio::test(flavor = "local")]
async fn a_start_is_checked_against_the_free_space_when_it_is_asked_for() {
    let (control_plane, host_disk, provider) = stopped_beside_host_disk(100 * GIB).await;
    let reports = |available: u64| {
        provider.disk.set(Some(DiskSpace {
            available,
            total: 1_000 * GIB,
        }));
    };
    host_disk.measure(LowDiskThreshold::Share(500)).await;

    reports(GIB);
    let refused = control_plane.start("worker", false).await;
    assert!(
        matches!(&refused, Err(Error::Invalid(message)) if message.contains("1.0 GiB")),
        "the disk went low after the last measurement: {refused:?}"
    );
    let worker = control_plane.get("worker").await.expect("get agent");
    assert!(
        worker
            .status
            .conditions
            .iter()
            .any(|condition| condition.kind == Condition::HOST_DISK_LOW),
        "agents show what the start was refused for"
    );

    reports(100 * GIB);
    control_plane
        .start("worker", false)
        .await
        .expect("space came back after the last measurement");
}

/// agentd serves requests before its first measurement, which must not let a start through
/// unchecked.
#[tokio::test(flavor = "local")]
async fn a_start_before_the_first_measurement_is_checked() {
    let (control_plane, _host_disk, _provider) = stopped_beside_host_disk(GIB).await;

    let refused = control_plane.start("worker", false).await;
    assert!(
        matches!(&refused, Err(Error::Invalid(message)) if message.contains("1.0 GiB")),
        "{refused:?}"
    );
}

/// A fault in measuring the free space would otherwise keep every agent from starting, and an
/// earlier measurement says nothing about the space now.
#[tokio::test(flavor = "local")]
async fn a_start_goes_ahead_when_the_free_space_cannot_be_measured() {
    let (control_plane, host_disk, provider) = stopped_beside_host_disk(GIB).await;
    host_disk.measure(LowDiskThreshold::Share(500)).await;

    provider.disk_measurement.set(Measurement::Failing);
    let started = control_plane
        .start("worker", false)
        .await
        .expect("started without knowing the free space");
    assert_eq!(started.spec.run_state(), agent::RunState::Running);
}

/// A filesystem that stalls costs the start its check rather than its answer.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_start_goes_ahead_when_measuring_the_free_space_stalls() {
    let (control_plane, host_disk, provider) = stopped_beside_host_disk(GIB).await;
    host_disk.measure(LowDiskThreshold::Share(500)).await;

    provider.disk_measurement.set(Measurement::Hanging);
    let started = tokio::time::timeout(Duration::from_secs(60), control_plane.start("worker", false))
        .await
        .expect("start answers while the measurement stalls")
        .expect("started without knowing the free space");
    assert_eq!(started.spec.run_state(), agent::RunState::Running);
}

/// Clients show how much the host has left for the agents' disks, also while it is not low.
#[tokio::test(flavor = "local")]
async fn the_host_disk_reports_the_space_last_measured() {
    const GIB: u64 = 1 << 30;
    let fixture = fixture();
    let provider = Rc::new(PlannedProvider::new(fixture.backend.clone(), []));
    let host_disk = HostDisk::new(
        sandbox_service(provider.clone()),
        LowDiskThreshold::Share(500),
        Changes::new(),
    );
    let control_plane = ControlPlane::new(fixture.store.clone(), Rc::new(NotificationCounter::default()))
        .with_host_disk(host_disk.clone());
    assert_eq!(control_plane.host_disk(), None, "nothing is measured yet");

    let space = DiskSpace {
        available: 400 * GIB,
        total: 1_000 * GIB,
    };
    provider.disk.set(Some(space));
    host_disk.measure(LowDiskThreshold::Share(500)).await;
    assert_eq!(control_plane.host_disk(), Some(space));
}

#[tokio::test(flavor = "local")]
async fn an_agent_keeps_its_id_until_it_is_deleted_and_a_new_one_with_its_name_gets_another() {
    let fixture = fixture();
    let applied = fixture
        .control_plane
        .apply(apply_request("worker"))
        .await
        .expect("apply");
    let id = applied.metadata.agent_id.expect("ID on the applied agent");
    assert_eq!(id, stored(&fixture, "worker").await.id);
    assert_eq!(
        serde_json::to_value(&applied).expect("JSON")["metadata"]["agentId"],
        id.to_string()
    );

    let mut changed = apply_request("worker");
    changed.agent.spec.sandbox.resources.cpu = "3".parse().expect("CPU");
    // An agent ID in a manifest is not the client's to choose, so apply ignores it as it ignores a generation.
    changed.agent.metadata.agent_id = Some("00000000-0000-4000-8000-000000000000".parse().expect("Agent ID"));
    let reapplied = fixture.control_plane.apply(changed).await.expect("reapply");
    assert_eq!(reapplied.metadata.agent_id, Some(id));
    assert_eq!(
        stored(&fixture, "worker").await.agent.metadata.agent_id,
        None,
        "the manifest's ID is dropped, not only hidden behind agentd's"
    );
    assert_eq!(
        fixture
            .control_plane
            .get("worker")
            .await
            .expect("get")
            .metadata
            .agent_id,
        Some(id)
    );
    assert_eq!(
        fixture.control_plane.list().await.expect("list")[0].metadata.agent_id,
        Some(id)
    );

    fixture.control_plane.delete("worker").await.expect("delete");
    reconcile(&fixture, "worker").await;
    let recreated = fixture
        .control_plane
        .apply(apply_request("worker"))
        .await
        .expect("apply again");
    let new_id = recreated.metadata.agent_id.expect("ID on the new agent");
    assert_ne!(new_id, id);
    assert_eq!(new_id, stored(&fixture, "worker").await.id);
    assert!(
        stored(&fixture, "worker").await.agent.metadata.agent_id.is_none(),
        "the store keeps the id beside the agent, not in it"
    );
}

#[tokio::test(flavor = "local")]
async fn every_resource_carries_the_phase_and_the_store_keeps_none() {
    let fixture = fixture();
    let applied = fixture
        .control_plane
        .apply(apply_request("worker"))
        .await
        .expect("apply");
    assert_eq!(applied.status.phase, Some(agent::AgentPhase::Pending));

    reconcile(&fixture, "worker").await;
    let ready = fixture.control_plane.get("worker").await.expect("get");
    assert_eq!(ready.status.phase, Some(agent::AgentPhase::Ready));
    assert_eq!(
        fixture.control_plane.list().await.expect("list")[0].status.phase,
        Some(agent::AgentPhase::Ready)
    );
    assert_eq!(stored(&fixture, "worker").await.agent.status.phase, None);

    fixture
        .control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    assert_eq!(
        fixture.control_plane.get("worker").await.expect("get").status.phase,
        Some(agent::AgentPhase::Stopping)
    );

    fixture.control_plane.delete("worker").await.expect("delete");
    assert_eq!(
        fixture.control_plane.get("worker").await.expect("get").status.phase,
        Some(agent::AgentPhase::Terminating)
    );
}

#[tokio::test(flavor = "local")]
async fn lists_agents_and_resolves_the_nearest_unique_source_directory() {
    let fixture = fixture();
    let root = std::env::temp_dir().join("agent-platform-sources");
    let outer = apply_request_in("outer", root.clone());
    fixture.control_plane.apply(outer).await.expect("outer agent");
    let inner = apply_request_in("inner", root.join("nested"));
    fixture.control_plane.apply(inner).await.expect("inner agent");

    let listed = fixture.control_plane.list().await.expect("list agents");
    assert_eq!(
        listed
            .iter()
            .map(|agent| agent.metadata.name.as_str())
            .collect::<Vec<_>>(),
        vec!["inner", "outer"]
    );
    let resolved = fixture
        .control_plane
        .resolve_directory(&root.join("nested/worktree"))
        .await
        .expect("nearest agent source");
    assert_eq!(resolved.metadata.name, "inner");
}

#[tokio::test(flavor = "local")]
async fn an_agent_defined_in_a_subdirectory_resolves_from_anywhere_in_its_repository() {
    let fixture = fixture();
    let temporary = tempfile::TempDir::new().expect("temporary directory");
    let root = temporary.path().join("repository");
    std::fs::create_dir_all(root.join(".git")).expect("repository");
    std::fs::create_dir_all(root.join("agents/worker")).expect("agent directory");
    std::fs::create_dir_all(root.join("src/feature")).expect("source directory");
    let elsewhere = temporary.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("directory outside the repository");
    fixture
        .control_plane
        .apply(apply_request_in("worker", root.join("agents/worker")))
        .await
        .expect("apply");
    for directory in [root.clone(), root.join("src/feature"), root.join("agents/worker")] {
        let resolved = fixture
            .control_plane
            .resolve_directory(&directory)
            .await
            .expect("the repository's Agent");
        assert_eq!(resolved.metadata.name, "worker", "from {}", directory.display());
    }

    let inner = root.join("agents/worker/inner");
    std::fs::create_dir_all(&inner).expect("inner directory");
    fixture
        .control_plane
        .apply(apply_request_in("inner", inner.clone()))
        .await
        .expect("apply");
    for (directory, expected) in [(inner.clone(), "inner"), (root.join("agents/worker"), "worker")] {
        let resolved = fixture
            .control_plane
            .resolve_directory(&directory)
            .await
            .expect("the closest Agent");
        assert_eq!(
            resolved.metadata.name, expected,
            "a source directory is more specific than the repository"
        );
    }
    let shared = fixture.control_plane.resolve_directory(&root).await;
    assert!(
        matches!(
            &shared,
            Err(Error::Invalid(message))
                if message == "more than one agent is found here (inner, worker); pass --agent NAME or --variant VARIANT"
        ),
        "two Agents in one repository are ambiguous from its root: {shared:?}"
    );
    let outside = fixture.control_plane.resolve_directory(&elsewhere).await;
    assert!(matches!(outside, Err(Error::NotFound)), "{outside:?}");

    let monorepo = temporary.path().join("monorepo");
    std::fs::create_dir_all(monorepo.join(".git")).expect("repository");
    std::fs::create_dir_all(monorepo.join("agents/helper")).expect("agent directory");
    std::fs::create_dir_all(monorepo.join("src")).expect("source directory");
    for (name, directory) in [("root", monorepo.clone()), ("helper", monorepo.join("agents/helper"))] {
        fixture
            .control_plane
            .apply(apply_request_in(name, directory))
            .await
            .expect("apply");
    }
    let resolved = fixture
        .control_plane
        .resolve_directory(&monorepo.join("src"))
        .await
        .expect("the Agent defined at the repository's root");
    assert_eq!(
        resolved.metadata.name, "root",
        "an Agent's own directory wins over another Agent's repository at the same depth"
    );
}

#[tokio::test(flavor = "local")]
async fn agents_from_different_definitions_in_one_repository_are_ambiguous_from_elsewhere_in_it() {
    let fixture = fixture();
    let temporary = tempfile::TempDir::new().expect("temporary directory");
    let root = temporary.path().join("repository");
    std::fs::create_dir_all(root.join(".git")).expect("repository");
    for directory in ["agents/one", "agents/two"] {
        std::fs::create_dir_all(root.join(directory)).expect("agent directory");
    }
    fixture
        .control_plane
        .apply(apply_request_in("one", root.join("agents/one")))
        .await
        .expect("apply");
    let mut two = apply_request_in("two", root.join("agents/two"));
    two.manifest_path = Some(root.join("agents/two/agent.gpu.yaml"));
    fixture.control_plane.apply(two).await.expect("apply");

    let shared = fixture.control_plane.resolve_directory(&root).await;
    assert!(
        matches!(
            &shared,
            Err(Error::Invalid(message))
                if message == "more than one agent is found here (one, two); pass --agent NAME or --variant VARIANT"
        ),
        "only one is applied from agent.yaml, but they are different definitions: {shared:?}"
    );
    let gpu = agent::AgentVariantName::new("gpu").expect("variant");
    let resolved = fixture
        .control_plane
        .resolve_directory_variant(&root, Some(&gpu))
        .await
        .expect("the variant picks one");
    assert_eq!(resolved.metadata.name, "two");
    let resolved = fixture
        .control_plane
        .resolve_directory(&root.join("agents/two"))
        .await
        .expect("its own directory");
    assert_eq!(resolved.metadata.name, "two");
}

#[tokio::test(flavor = "local")]
async fn an_agent_in_agents_outside_a_repository_resolves_from_the_folder_holding_it_but_not_below() {
    let fixture = fixture();
    let temporary = tempfile::TempDir::new().expect("temporary directory");
    let home = temporary.path().join("home");
    std::fs::create_dir_all(home.join("agents/dev")).expect("agent directory");
    std::fs::create_dir_all(home.join("notes/2026")).expect("folder below the holder");
    std::fs::create_dir_all(home.join("code/project/.git")).expect("repository below the holder");
    let loose = temporary.path().join("loose");
    std::fs::create_dir_all(loose.join("helper")).expect("agent directory outside agents/");
    let elsewhere = temporary.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("directory outside the holder");
    fixture
        .control_plane
        .apply(apply_request_in("dev", home.join("agents/dev")))
        .await
        .expect("apply");
    fixture
        .control_plane
        .apply(apply_request_in("helper", loose.join("helper")))
        .await
        .expect("apply");

    for directory in [home.clone(), home.join("agents/dev")] {
        let resolved = fixture
            .control_plane
            .resolve_directory(&directory)
            .await
            .expect("the folder's Agent");
        assert_eq!(resolved.metadata.name, "dev", "from {}", directory.display());
    }
    for directory in [home.join("notes/2026"), home.join("code/project"), elsewhere, loose] {
        let resolved = fixture.control_plane.resolve_directory(&directory).await;
        assert!(
            matches!(resolved, Err(Error::NotFound)),
            "from {}: {resolved:?}",
            directory.display()
        );
    }
}

#[tokio::test(flavor = "local")]
async fn directory_resolution_selects_leaf_variants_and_prefers_the_default_manifest() {
    let fixture = fixture();
    let root = std::env::temp_dir().join("agent-platform-variant-sources");
    let default = apply_request_in("default", root.clone());
    fixture.control_plane.apply(default).await.expect("default agent");

    let mut nested = apply_request_in("nested", root.clone());
    nested.manifest_path = Some(root.join("agent.nested.yaml"));
    fixture.control_plane.apply(nested).await.expect("nested agent");

    assert_eq!(
        fixture
            .control_plane
            .resolve_directory(&root)
            .await
            .expect("default preference")
            .metadata
            .name,
        "default"
    );
    assert_eq!(
        fixture
            .control_plane
            .resolve_directory_variant(&root, Some(&agent::AgentVariantName::new("nested").expect("variant")))
            .await
            .expect("variant selection")
            .metadata
            .name,
        "nested"
    );

    let mut local = apply_request_in("local", root.clone());
    local.manifest_path = Some(root.join("agent.mine.yaml"));
    fixture.control_plane.apply(local).await.expect("local agent");
    assert_eq!(
        fixture
            .control_plane
            .resolve_directory_variant(&root, Some(&agent::AgentVariantName::new("mine").expect("variant")))
            .await
            .expect("multi-level local variant selection")
            .metadata
            .name,
        "local"
    );
    assert!(matches!(
        fixture
            .control_plane
            .resolve_directory_variant(&root, Some(&agent::AgentVariantName::new("missing").expect("variant")))
            .await,
        Err(Error::Invalid(message)) if message.contains("agent.missing.yaml")
    ));
}

#[tokio::test(flavor = "local")]
async fn directory_resolution_remains_ambiguous_without_one_default_manifest() {
    let fixture = fixture();
    let root = std::env::temp_dir().join("agent-platform-ambiguous-variant-sources");
    for (name, variant) in [("nested", "nested"), ("worktree", "worktree")] {
        let mut request = apply_request_in(name, root.clone());
        request.manifest_path = Some(root.join(format!("agent.{variant}.yaml")));
        fixture.control_plane.apply(request).await.expect("variant agent");
    }
    let error = fixture
        .control_plane
        .resolve_directory(&root)
        .await
        .expect_err("ambiguous variants");
    assert!(matches!(error, Error::Invalid(message) if message.contains("--agent NAME or --variant VARIANT")));
}

#[tokio::test(flavor = "local")]
async fn bind_mounts_resolve_from_the_manifest_and_drive_directory_inference_and_materialization() {
    let fixture = fixture();
    let temporary = TempDirectory::new("bind-mount");
    let physical_root = temporary.path().join("physical");
    std::fs::create_dir_all(&physical_root).expect("physical workspace directory");
    #[cfg(unix)]
    let root = {
        let alias = temporary.path().join("alias");
        std::os::unix::fs::symlink(&physical_root, &alias).expect("workspace alias");
        alias
    };
    #[cfg(not(unix))]
    let root = physical_root.clone();
    let manifest = root.join("agents/worktree");
    let nested = root.join("src/feature");
    std::fs::create_dir_all(&manifest).expect("manifest directory");
    std::fs::create_dir_all(&nested).expect("nested workspace directory");
    let mut request = apply_request_in("worker", manifest);
    request.agent.spec.sandbox.mounts.push(MountSpec::Bind {
        source: Some(PathBuf::from("../..")),
        target: SandboxPath::new("/home/agent/code/altinn-studio"),
        read_only: false,
        optional: false,
    });

    let applied = fixture.control_plane.apply(request).await.expect("apply");
    let MountSpec::Bind { source, .. } = &applied.spec.sandbox.mounts[0] else {
        panic!("expected bind Mount");
    };
    assert_eq!(
        source.as_deref(),
        Some(common::fs::canonicalize(&root).expect("canonical workspace").as_path())
    );
    assert_eq!(
        fixture
            .control_plane
            .resolve_directory(&nested)
            .await
            .expect("infer agent")
            .metadata
            .name,
        "worker"
    );

    reconcile(&fixture, "worker").await;
    let record = stored(&fixture, "worker").await;
    let materialized = fixture
        .backend
        .find(&sandbox_name(&record))
        .await
        .expect("materialized sandbox");
    assert_eq!(materialized.mounts, record.sandbox_mounts());
}

#[tokio::test(flavor = "local")]
async fn a_bind_mount_source_starting_with_a_tilde_resolves_below_the_home_directory() {
    let fixture = fixture();
    let temporary = TempDirectory::new("tilde-mount");
    let workspace = temporary.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace directory");
    let mut request = apply_request("worker");
    request.agent.spec.sandbox.mounts.push(MountSpec::Bind {
        source: Some(support::via_home(&workspace)),
        target: SandboxPath::new("/home/agent/code/workspace"),
        read_only: false,
        optional: false,
    });

    let applied = fixture.control_plane.apply(request).await.expect("apply");
    let MountSpec::Bind { source, .. } = &applied.spec.sandbox.mounts[0] else {
        panic!("expected bind Mount");
    };
    assert_eq!(
        source.as_deref(),
        Some(
            common::fs::canonicalize(&workspace)
                .expect("canonical workspace")
                .as_path()
        )
    );
}

#[tokio::test(flavor = "local")]
async fn api_responses_carry_provenance_without_persisting_it() {
    let fixture = fixture();
    let request = apply_request("worker");
    let expected = agent::Provenance {
        source_directory: request.source_directory.clone(),
        manifest_path: request.manifest_path.clone(),
        env_file: None,
    };

    let applied = fixture.control_plane.apply(request.clone()).await.expect("apply");
    assert_eq!(applied.status.provenance.as_ref(), Some(&expected));

    let unchanged = fixture.control_plane.apply(request).await.expect("unchanged apply");
    assert_eq!(unchanged.status.provenance.as_ref(), Some(&expected));

    let fetched = fixture.control_plane.get("worker").await.expect("get");
    assert_eq!(fetched.status.provenance.as_ref(), Some(&expected));

    let listed = fixture.control_plane.list().await.expect("list");
    assert_eq!(listed[0].status.provenance.as_ref(), Some(&expected));

    let resolved = fixture
        .control_plane
        .resolve_directory(&expected.source_directory)
        .await
        .expect("resolve directory");
    assert_eq!(resolved.status.provenance.as_ref(), Some(&expected));

    let record = stored(&fixture, "worker").await;
    assert_eq!(record.agent.status.provenance, None);
    assert_eq!(record.manifest_path, expected.manifest_path);

    reconcile(&fixture, "worker").await;
    let reconciled = fixture.control_plane.get("worker").await.expect("get after reconcile");
    assert_eq!(reconciled.status.provenance.as_ref(), Some(&expected));
    assert_ne!(reconciled.status.conditions, []);
    let record = stored(&fixture, "worker").await;
    assert_eq!(record.agent.status.provenance, None);
}

#[tokio::test(flavor = "local")]
async fn create_only_applies_reject_existing_names() {
    let fixture = fixture();
    let mut request = apply_request("worker");
    request.create_only = true;
    fixture
        .control_plane
        .apply(request.clone())
        .await
        .expect("initial create");

    let error = fixture
        .control_plane
        .apply(request.clone())
        .await
        .expect_err("repeated create must fail");
    assert!(matches!(error, Error::Invalid(message) if message.contains("already exists")));

    request.create_only = false;
    fixture.control_plane.apply(request).await.expect("upsert still works");
}

#[tokio::test(flavor = "local")]
async fn applies_keep_the_recorded_manifest_path_unless_a_new_one_is_reported() {
    let fixture = fixture();
    let request = apply_request("worker");
    let recorded = request.manifest_path.clone();
    fixture.control_plane.apply(request.clone()).await.expect("apply");

    let mut pathless = request.clone();
    pathless.manifest_path = None;
    fixture.control_plane.apply(pathless).await.expect("pathless apply");
    assert_eq!(stored(&fixture, "worker").await.manifest_path, recorded);

    let mut renamed = request.clone();
    renamed.manifest_path = Some(request.source_directory.join("worker.yml"));
    let applied = fixture
        .control_plane
        .apply(renamed.clone())
        .await
        .expect("renamed apply");
    assert_eq!(stored(&fixture, "worker").await.manifest_path, renamed.manifest_path);
    assert_eq!(
        applied
            .status
            .provenance
            .and_then(|provenance| provenance.manifest_path),
        renamed.manifest_path
    );

    let mut foreign = request;
    foreign.manifest_path = Some(PathBuf::from("/elsewhere/agent.yaml"));
    let error = fixture
        .control_plane
        .apply(foreign)
        .await
        .expect_err("manifest outside sourceDirectory must fail");
    assert!(matches!(error, Error::Invalid(message) if message.contains("manifestPath")));
}

#[tokio::test(flavor = "local")]
async fn a_name_applied_from_another_directory_is_refused_as_a_name_clash() {
    let fixture = fixture();
    fixture
        .control_plane
        .apply(apply_request("worker"))
        .await
        .expect("apply");

    let mut moved = apply_request("worker");
    moved.source_directory = std::env::temp_dir().join("agent-platform-elsewhere");
    moved.manifest_path = Some(moved.source_directory.join("agent.yaml"));
    let error = fixture
        .control_plane
        .apply(moved)
        .await
        .expect_err("directory change must fail");
    let Error::Invalid(message) = error else {
        panic!("a name taken by another directory is not an immutable field: {error:?}");
    };
    let source = apply_request("worker").source_directory;
    assert_eq!(
        message,
        format!(
            "an agent named \"worker\" was already applied from {}; choose another name in metadata.name or pass `--name`",
            source.display()
        )
    );
}

#[tokio::test(flavor = "local")]
async fn changing_a_mount_is_rejected_for_an_existing_agent() {
    let fixture = fixture();
    let root = TempDirectory::new("immutable-mount");
    let mut request = apply_request_in("worker", root.path().to_path_buf());
    request.agent.spec.sandbox.mounts.push(MountSpec::Bind {
        source: Some(PathBuf::from(".")),
        target: SandboxPath::new("/home/agent/code/first"),
        read_only: false,
        optional: false,
    });
    fixture
        .control_plane
        .apply(request.clone())
        .await
        .expect("initial apply");
    request.agent.spec.sandbox.mounts[0] = MountSpec::Bind {
        source: Some(PathBuf::from(".")),
        target: SandboxPath::new("/home/agent/code/second"),
        read_only: false,
        optional: false,
    };

    let error = fixture
        .control_plane
        .apply(request)
        .await
        .expect_err("Mounts are immutable");

    assert!(matches!(error, Error::Immutable("spec.sandbox.mounts")));
}

/// Whether an optional mount's source exists is decided when the agent is created. Applying its manifest again, with
/// a change the agent takes in place, works whether the directory has since appeared or disappeared, and its sandbox,
/// or one that replaces it, has the mounts the agent was created with.
#[tokio::test(flavor = "local")]
async fn an_optional_mount_is_decided_when_the_agent_is_created() {
    let fixture = fixture();
    let root = TempDirectory::new("optional-mount");
    let present = root.path().join("present");
    let missing = root.path().join("missing");
    std::fs::create_dir(&present).expect("present source");
    let mut request = apply_request_in("worker", root.path().to_path_buf());
    for name in ["present", "missing"] {
        request.agent.spec.sandbox.mounts.push(MountSpec::Bind {
            source: Some(PathBuf::from(name)),
            target: SandboxPath::new(format!("/home/agent/code/{name}")),
            read_only: true,
            optional: true,
        });
    }
    let observe = async || {
        reconcile(&fixture, "worker").await;
        let record = stored(&fixture, "worker").await;
        assert!(record.agent.status.is_ready(), "{:?}", record.agent.status);
        let optional_sources = record
            .agent
            .status
            .conditions
            .iter()
            .find(|condition| condition.kind == Condition::OPTIONAL_SOURCES)
            .map(|condition| (condition.status, condition.reason.clone(), condition.message.clone()))
            .expect("OptionalSources condition");
        let sandbox = fixture
            .backend
            .find(&sandbox_name(&record))
            .await
            .expect("materialized sandbox");
        (sandbox.mounts, optional_sources)
    };
    let created = (
        vec![sandbox::mount::Mount::Bind {
            source: common::fs::canonicalize(&present).expect("canonical source"),
            target: SandboxPath::new("/home/agent/code/present"),
            read_only: true,
        }],
        (
            ConditionStatus::False,
            "Missing".to_owned(),
            format!("left out spec.sandbox.mounts[1].source {}", missing.display()),
        ),
    );

    fixture
        .control_plane
        .apply(request.clone())
        .await
        .expect("a missing optional source is left out");
    assert_eq!(observe().await, created);

    std::fs::create_dir(&missing).expect("missing source appears");
    std::fs::remove_dir(&present).expect("present source disappears");
    request.agent.spec.sandbox.retention_policy = Some(RetentionPolicy::Delete);
    let updated = fixture
        .control_plane
        .apply(request)
        .await
        .expect("an update that keeps the mounts as declared");
    assert_eq!(updated.metadata.generation, 2);
    assert_eq!(observe().await, created);

    let record = stored(&fixture, "worker").await;
    let sandbox = fixture
        .backend
        .find(&sandbox_name(&record))
        .await
        .expect("materialized sandbox");
    fixture.backend.delete(&sandbox.id).await.expect("sandbox lost");
    assert_eq!(observe().await, created, "a replacement sandbox gets the same mounts");
}

#[tokio::test(flavor = "local")]
async fn an_optional_mount_is_checked_for_dot_env_files_when_its_source_exists() {
    let fixture = fixture();
    let checkout = tempfile::tempdir().expect("checkout");
    std::fs::write(checkout.path().join(".env"), "PRIVATE=value\n").expect("environment file");
    let source = tempfile::tempdir().expect("manifest directory");
    let mut request = apply_request_in("worker", source.path().to_path_buf());
    request.agent.spec.sandbox.mounts.push(MountSpec::Bind {
        source: Some(checkout.path().to_path_buf()),
        target: SandboxPath::new("/home/agent/code/checkout"),
        read_only: true,
        optional: true,
    });

    let error = fixture
        .control_plane
        .apply(request)
        .await
        .expect_err("an optional mount exposes .env as a required one does");
    assert_eq!(exposed(&error), [(PathBuf::from(".env"), false)]);
}

/// An optional source that moves after the agent is created, here by retargeting a symbolic link, leaves its sandbox
/// with the directory it was created with, so that is the directory checked for secrets.
#[cfg(unix)]
#[tokio::test(flavor = "local")]
async fn an_optional_mount_is_checked_for_secrets_where_the_sandbox_has_it() {
    let fixture = fixture();
    let root = tempfile::tempdir().expect("temporary directory");
    let (mounted, moved) = (root.path().join("mounted"), root.path().join("moved"));
    std::fs::create_dir(&mounted).expect("mounted directory");
    std::fs::create_dir(&moved).expect("moved directory");
    let link = root.path().join("reference");
    std::os::unix::fs::symlink(&mounted, &link).expect("reference link");
    let mut request = apply_request_in("worker", root.path().join("manifest"));
    request.agent.spec.sandbox.mounts.push(MountSpec::Bind {
        source: Some(link.clone()),
        target: SandboxPath::new("/home/agent/code/reference"),
        read_only: true,
        optional: true,
    });
    fixture.control_plane.apply(request.clone()).await.expect("apply");
    std::fs::remove_file(&link).expect("remove reference link");
    std::os::unix::fs::symlink(&moved, &link).expect("retarget reference link");
    request.agent.spec.sandbox.retention_policy = Some(RetentionPolicy::Delete);

    std::fs::write(mounted.join(".env"), "PRIVATE=value\n").expect("environment file");
    fixture
        .control_plane
        .apply(request.clone())
        .await
        .expect_err("a .env in the directory the sandbox has");
    std::fs::remove_file(mounted.join(".env")).expect("remove environment file");

    // A stored secret reads no file, so the one the agent names is only a file in the directory.
    let mut stored_only = request.clone();
    stored_only.agent.spec.secrets.push(SecretSpec {
        environment: "AIVAR_API_KEY".into(),
        optional: false,
        placeholder: None,
        allowed_hosts: vec!["api.aivar.no".into()],
        source: None,
        name: Some("aivar".into()),
    });
    stored_only.env_file = Some(mounted.join("worker.env"));
    fixture
        .control_plane
        .apply(stored_only)
        .await
        .expect("a stored secret reads no file in the directory the sandbox has");

    request.agent.spec.secrets.push(SecretSpec {
        environment: "GITHUB_TOKEN".into(),
        optional: false,
        placeholder: None,
        allowed_hosts: vec!["github.com".into()],
        source: None,
        name: None,
    });
    request.env_file = Some(mounted.join("worker.env"));
    fixture
        .control_plane
        .apply(request)
        .await
        .expect_err("a secret file in the directory the sandbox has");
}

#[tokio::test(flavor = "local")]
async fn directory_resolution_rejects_shared_sources_instead_of_guessing() {
    let fixture = fixture();
    fixture
        .control_plane
        .apply(apply_request("first"))
        .await
        .expect("first agent");
    fixture
        .control_plane
        .apply(apply_request("second"))
        .await
        .expect("second agent");

    let error = fixture
        .control_plane
        .resolve_directory(&std::env::temp_dir().join("agent-platform-source/worktree"))
        .await
        .expect_err("shared source must be ambiguous");
    assert!(matches!(error, Error::Invalid(message) if message.contains("more than one agent is found here")));
}

#[tokio::test(flavor = "local")]
async fn reconcile_resolves_an_omitted_architecture_without_changing_desired_state() {
    let fixture = fixture();
    let mut request = apply_request("worker");
    request.agent.spec.sandbox.platform.architecture = None;
    fixture.control_plane.apply(request).await.expect("apply");

    reconcile(&fixture, "worker").await;

    let desired = fixture.control_plane.get("worker").await.expect("get");
    assert_eq!(desired.spec.sandbox.platform.architecture, None);
    let sandbox = fixture
        .backend
        .find(&sandbox_name(&stored(&fixture, "worker").await))
        .await
        .expect("sandbox");
    assert_eq!(sandbox.image.platform, Platform::native("linux"));
}

#[tokio::test(flavor = "local")]
async fn reconcile_resolves_sources_and_reports_sandbox_ready() {
    let fixture = fixture();
    fixture
        .control_plane
        .apply(apply_request("worker"))
        .await
        .expect("apply");
    reconcile(&fixture, "worker").await;

    let observed = fixture.control_plane.get("worker").await.expect("get");
    let materialized_name = sandbox_name(&stored(&fixture, "worker").await);
    let sandbox_id = observed
        .status
        .sandbox
        .as_ref()
        .and_then(agent::sandbox::Assignment::id)
        .expect("sandbox id");
    assert_eq!(observed.status.observed_generation, 1);
    assert_eq!(
        observed
            .status
            .conditions
            .iter()
            .map(|condition| (condition.kind.as_str(), condition.status))
            .collect::<Vec<_>>(),
        [
            (agent::Condition::SANDBOX_READY, ConditionStatus::True),
            // The memory backend reports no guest heartbeat.
            (agent::Condition::SANDBOX_RESPONSIVE, ConditionStatus::Unknown),
            (agent::Condition::READY, ConditionStatus::True),
        ]
    );
    let sandbox = fixture.backend.find(&materialized_name).await.expect("sandbox");
    assert_eq!(&sandbox.id, sandbox_id);
    assert_eq!(
        sandbox.image.source,
        sandbox::image::ImageSource::Build {
            context: std::env::temp_dir().join("agent-platform-source").join("image"),
            dockerfile: PathBuf::from("Dockerfile"),
            target: None,
        }
    );
}

#[tokio::test(flavor = "local")]
async fn reconciliation_resolves_provider_capabilities_and_persists_the_assignment() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let backend = Rc::new(sandbox_memory::Provider::new());
    let providers: [Rc<dyn Provider>; 2] = [
        Rc::new(UnsupportedProvider::new()),
        Rc::new(MemoryProvider::new(backend.clone())),
    ];
    let sandboxes =
        Rc::new(Service::new(providers, [Rc::new(NoopPlatform) as Rc<dyn PlatformAdapter>]).expect("Sandbox service"));
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    let reconciler = Reconciler::new(store.clone(), sandboxes, ProvisioningState::default());
    control_plane.apply(apply_request("worker")).await.expect("apply");

    reconciler
        .reconcile(store.get_by_name("worker").await.expect("record").id)
        .await
        .expect("reconcile");

    let assignment = store
        .get_by_name("worker")
        .await
        .expect("record")
        .agent
        .status
        .sandbox
        .expect("assignment");
    assert_eq!(assignment.provider().as_str(), "memory");
    assert!(assignment.id().is_some());
    assert_eq!(backend.count(), 1);
}

#[tokio::test(flavor = "local")]
async fn repeated_reconciliation_reuses_the_same_sandbox() {
    let fixture = fixture();
    fixture
        .control_plane
        .apply(apply_request("worker"))
        .await
        .expect("apply");

    reconcile(&fixture, "worker").await;
    let first = fixture.control_plane.get("worker").await.expect("first status");
    reconcile(&fixture, "worker").await;
    let second = fixture.control_plane.get("worker").await.expect("second status");

    assert_eq!(fixture.backend.count(), 1);
    assert_eq!(first.status.sandbox, second.status.sandbox);
}

#[tokio::test(flavor = "local")]
async fn sandbox_runtime_restart_notifies_sessions_without_an_identity_change() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider = MemoryProvider::new(backend);
    let restart = provider.report_runtime_restart.clone();
    let provider: Rc<dyn Provider> = Rc::new(provider);
    let notifications = Rc::new(SessionNotificationCounter::default());
    let reconciler = reconciler(store.clone(), provider).with_session_notifier(notifications.clone());
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("Agent").id;

    reconciler.reconcile(id).await.expect("materialize");
    let before = notifications.0.get();
    restart.set(true);
    reconciler.reconcile(id).await.expect("restart-backed reconcile");

    assert!(
        notifications.0.get() > before,
        "Sessions must learn that the runtime restarted, so they relaunch"
    );
}

#[tokio::test(flavor = "local")]
async fn nested_sandboxes_are_reported_in_a_condition_and_an_unmet_requirement_fails_the_agent() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let provider = MemoryProvider::new(Rc::new(sandbox_memory::Provider::new()));
    let offered = provider.nested_sandboxes_offered.clone();
    let reconciler = reconciler(store.clone(), Rc::new(provider));
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    let apply = async |nested_sandboxes| {
        let mut request = apply_request("worker");
        request.agent.spec.sandbox.resources.nested_sandboxes = nested_sandboxes;
        control_plane.apply(request).await.expect("apply");
        let id = store.get_by_name("worker").await.expect("Agent").id;
        // A pass that records an invalid agent also returns why.
        if let Err(error) = reconciler.reconcile(id).await {
            assert!(matches!(error, Error::Invalid(_)), "{error}");
        }
        store.get_by_name("worker").await.expect("Agent").agent.status
    };
    let nested = |status: &Status| {
        status
            .conditions
            .iter()
            .find(|condition| condition.kind == Condition::NESTED_SANDBOXES)
            .map(|condition| (condition.status, condition.reason.clone(), condition.message.clone()))
    };

    *offered.borrow_mut() = Ok(());
    let status = apply(Some(NestedSandboxes::Preferred)).await;
    assert_eq!(
        nested(&status),
        Some((ConditionStatus::True, "Available".into(), String::new()))
    );

    *offered.borrow_mut() = Err("no nesting here".into());
    let status = apply(Some(NestedSandboxes::Preferred)).await;
    assert!(
        status.is_ready(),
        "a preference the host cannot meet still runs the agent"
    );
    assert_eq!(
        nested(&status),
        Some((
            ConditionStatus::False,
            "HostUnsupported".into(),
            "no nesting here".into()
        ))
    );

    let status = apply(Some(NestedSandboxes::Required)).await;
    assert_eq!(status.failure, Some(FailureKind::Invalid));
    assert!(
        status
            .invalid()
            .is_some_and(|detail| detail.contains("no nesting here")),
        "{:?}",
        status.invalid()
    );

    let status = apply(None).await;
    assert!(status.is_ready());
    assert_eq!(nested(&status), None, "an agent that asks for none reports none");
}

/// Reports `set_up` as what platform setup did, and counts its passes.
#[derive(Default)]
struct ReportingPlatform {
    set_up: RefCell<PlatformSetup>,
    passes: Cell<usize>,
}

impl PlatformAdapter for ReportingPlatform {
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
        Box::pin(async {
            self.passes.set(self.passes.get() + 1);
            Ok(self.set_up.borrow().clone())
        })
    }
}

#[tokio::test(flavor = "local")]
async fn missing_optional_sources_are_reported_in_a_condition_of_a_ready_agent() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let provider: Rc<dyn Provider> = Rc::new(MemoryProvider::new(Rc::new(sandbox_memory::Provider::new())));
    let platform = Rc::new(ReportingPlatform::default());
    let service = Service::new([provider], [platform.clone() as Rc<dyn PlatformAdapter>]).expect("Sandbox service");
    let reconciler = Reconciler::new(store.clone(), Rc::new(service), ProvisioningState::default());
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    let optional_sources = async |name: &str| {
        let id = store.get_by_name(name).await.expect("Agent").id;
        reconciler.reconcile(id).await.expect("reconcile");
        let status = store.get_by_name(name).await.expect("Agent").agent.status;
        assert!(
            status.is_ready(),
            "a missing optional source does not keep the agent from running"
        );
        status
            .conditions
            .iter()
            .find(|condition| condition.kind == Condition::OPTIONAL_SOURCES)
            .map(|condition| (condition.status, condition.reason.clone(), condition.message.clone()))
    };

    control_plane.apply(apply_request("worker")).await.expect("apply");
    assert_eq!(
        optional_sources("worker").await,
        None,
        "an agent that declares no optional source reports none"
    );

    let mut request = apply_request("reviewer");
    request.agent.spec.skills.push(agent::SkillSpec {
        source: PathBuf::from("~/skills/review"),
        name: None,
        optional: true,
    });
    control_plane.apply(request).await.expect("apply");
    platform.set_up.borrow_mut().missing_sources = vec!["spec.skills[0].source ~/skills/review".into()];
    assert_eq!(
        optional_sources("reviewer").await,
        Some((
            ConditionStatus::False,
            "Missing".into(),
            "left out spec.skills[0].source ~/skills/review".into()
        ))
    );

    platform.set_up.borrow_mut().missing_sources.clear();
    assert_eq!(
        optional_sources("reviewer").await,
        Some((ConditionStatus::True, "Found".into(), String::new()))
    );
}

#[tokio::test(flavor = "local")]
async fn a_ready_agent_reports_a_missing_login_and_a_failed_workspace_clone_in_conditions() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let provider = MemoryProvider::new(Rc::new(sandbox_memory::Provider::new()));
    let missing_logins = provider.missing_logins.clone();
    let provider: Rc<dyn Provider> = Rc::new(provider);
    let platform = Rc::new(ReportingPlatform::default());
    let service = Service::new([provider], [platform.clone() as Rc<dyn PlatformAdapter>]).expect("Sandbox service");
    let reconciler = Reconciler::new(store.clone(), Rc::new(service), ProvisioningState::default());
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    let observe = async |name: &str| {
        let id = store.get_by_name(name).await.expect("Agent").id;
        reconciler.reconcile(id).await.expect("reconcile");
        let status = store.get_by_name(name).await.expect("Agent").agent.status;
        assert!(status.is_ready(), "the agent runs without its account and checkout");
        [Condition::ACCOUNTS, Condition::WORKSPACE].map(|kind| {
            status
                .conditions
                .iter()
                .find(|condition| condition.kind == kind)
                .map(|condition| (condition.status, condition.reason.clone()))
        })
    };

    control_plane.apply(apply_request("plain")).await.expect("apply");
    assert_eq!(
        observe("plain").await,
        [None, None],
        "an agent that asks for no account in an image that clones nothing reports neither"
    );

    let mut request = apply_request("worker");
    request.agent.spec.accounts.push(agent::AccountSpec::Github {
        login: "default".into(),
    });
    control_plane.apply(request).await.expect("apply");
    *missing_logins.borrow_mut() = vec!["run `agentctl github login default`".into()];
    platform.set_up.borrow_mut().workspace = Some(agent::sandbox::WorkspaceClone::Failed);
    assert_eq!(
        observe("worker").await,
        [
            Some((ConditionStatus::False, "NotLoggedIn".into())),
            Some((ConditionStatus::False, "CloneFailed".into())),
        ]
    );
    let status = store.get_by_name("worker").await.expect("Agent").agent.status;
    assert_eq!(
        Condition::shortfalls(&status.conditions).count(),
        2,
        "clients show both beside readiness"
    );

    missing_logins.borrow_mut().clear();
    platform.set_up.borrow_mut().workspace = Some(agent::sandbox::WorkspaceClone::Cloned);
    assert_eq!(
        observe("worker").await,
        [
            Some((ConditionStatus::True, "LoggedIn".into())),
            Some((ConditionStatus::True, "Cloned".into())),
        ]
    );
}

/// The image clones its repositories after boot, so the pass that finds the agent ready often finds the clone still
/// running, and nothing wakes the agent when it ends. Its outcome shows before the next periodic pass, in what
/// `describe` and the TUI read.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_running_workspace_clone_is_looked_at_again_before_the_next_periodic_pass() {
    use agent::sandbox::WorkspaceClone;

    let changes = Changes::new();
    let store = Rc::new(memory::InMemoryAgentStore::with_changes(changes.clone()));
    let provider: Rc<dyn Provider> = Rc::new(MemoryProvider::new(Rc::new(sandbox_memory::Provider::new())));
    let platform = Rc::new(ReportingPlatform::default());
    let service = Service::new([provider], [platform.clone() as Rc<dyn PlatformAdapter>]).expect("Sandbox service");
    let reconciler = Rc::new(Reconciler::new(
        store.clone(),
        Rc::new(service),
        ProvisioningState::new(changes.clone()),
    ));
    let (controller, wakeup) = Controller::new(store.clone(), reconciler, NO_BACKGROUND_PASSES, Rc::new(|_, _| {}));
    let task = tokio::task::spawn_local(controller.run());
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let workspace = async || {
        let status = store.get_by_name("worker").await.expect("Agent").agent.status;
        status
            .conditions
            .iter()
            .find(|condition| condition.kind == Condition::WORKSPACE)
            .map(|condition| (condition.status, condition.reason.clone()))
    };

    // Held to the end, since the controller stops once no one can wake it.
    let convergence = Convergence::new(wakeup, store.clone(), changes);
    platform.set_up.borrow_mut().workspace = Some(WorkspaceClone::Cloning);
    convergence
        .converge("worker", WaitPolicy::UntilConverged)
        .await
        .expect("the agent is ready while it clones");
    assert_eq!(workspace().await, Some((ConditionStatus::Unknown, "Cloning".into())));

    platform.set_up.borrow_mut().workspace = Some(WorkspaceClone::Failed);
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(
        workspace().await,
        Some((ConditionStatus::False, "CloneFailed".into())),
        "the failed clone shows before the periodic pass, {NO_BACKGROUND_PASSES:?} after the last"
    );

    let passes = platform.passes.get();
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(
        platform.passes.get(),
        passes,
        "an agent whose clone has ended waits for the periodic pass again"
    );
    assert!(!task.is_finished(), "the controller still runs");
    task.abort();
}

/// A pass that starts before a recheck is due, such as the one `agentctl github login` wakes, replaces it, so an
/// agent whose clone that pass saw end is not set up once more for nothing.
#[tokio::test(flavor = "local", start_paused = true)]
async fn a_pass_that_starts_before_a_workspace_recheck_replaces_it() {
    use agent::sandbox::WorkspaceClone;

    let changes = Changes::new();
    let store = Rc::new(memory::InMemoryAgentStore::with_changes(changes.clone()));
    let provider: Rc<dyn Provider> = Rc::new(MemoryProvider::new(Rc::new(sandbox_memory::Provider::new())));
    let platform = Rc::new(ReportingPlatform::default());
    let service = Service::new([provider], [platform.clone() as Rc<dyn PlatformAdapter>]).expect("Sandbox service");
    let reconciler = Rc::new(Reconciler::new(
        store.clone(),
        Rc::new(service),
        ProvisioningState::new(changes.clone()),
    ));
    let (controller, wakeup) = Controller::new(store.clone(), reconciler, NO_BACKGROUND_PASSES, Rc::new(|_, _| {}));
    let task = tokio::task::spawn_local(controller.run());
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let convergence = Convergence::new(wakeup, store.clone(), changes);
    platform.set_up.borrow_mut().workspace = Some(WorkspaceClone::Cloning);
    convergence
        .converge("worker", WaitPolicy::UntilConverged)
        .await
        .expect("the agent is ready while it clones");

    platform.set_up.borrow_mut().workspace = Some(WorkspaceClone::Cloned);
    convergence
        .converge("worker", WaitPolicy::FirstPass)
        .await
        .expect("a pass before the recheck is due");
    let passes = platform.passes.get();
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(
        platform.passes.get(),
        passes,
        "the recheck the earlier pass asked for was replaced"
    );
    task.abort();
}

/// The skills setup placed are recorded with the sandbox they are in, for the next pass to remove those the agent no
/// longer declares.
#[tokio::test(flavor = "local")]
async fn the_skills_setup_placed_are_recorded_in_the_agents_status() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let provider: Rc<dyn Provider> = Rc::new(MemoryProvider::new(Rc::new(sandbox_memory::Provider::new())));
    let platform = Rc::new(ReportingPlatform::default());
    let service = Service::new([provider], [platform.clone() as Rc<dyn PlatformAdapter>]).expect("Sandbox service");
    let reconciler = Reconciler::new(store.clone(), Rc::new(service), ProvisioningState::default());
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    platform.set_up.borrow_mut().skills = [(
        "/home/agent/.claude/skills".to_owned(),
        vec!["review".into(), "agentctl".into()],
    )]
    .into();

    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("Agent").id;
    reconciler.reconcile(id).await.expect("reconcile");

    let status = store.get_by_name("worker").await.expect("Agent").agent.status;
    let assignment = status.sandbox.expect("a sandbox");
    let sandbox = assignment.id().expect("a materialized sandbox").clone();
    assert_eq!(
        assignment.placed_skills(&sandbox),
        Some(&platform.set_up.borrow().skills)
    );
}

#[tokio::test(flavor = "local")]
async fn releasing_a_deleted_agent_notifies_its_sessions() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider: Rc<dyn Provider> = Rc::new(MemoryProvider::new(backend));
    let notifications = Rc::new(SessionNotificationCounter::default());
    let reconciler = reconciler(store.clone(), provider).with_session_notifier(notifications.clone());
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("Agent").id;

    reconciler.reconcile(id).await.expect("materialize");
    let before = notifications.0.get();
    control_plane.delete("worker").await.expect("delete");
    reconciler.reconcile(id).await.expect("release");

    assert!(
        notifications.0.get() > before,
        "Sessions must learn that their agent is gone, so they stop"
    );
}

#[tokio::test(flavor = "local")]
async fn repeated_apply_is_idempotent_and_immutable_fields_are_rejected() {
    let fixture = fixture();
    let request = apply_request("worker");
    let first = fixture.control_plane.apply(request.clone()).await.expect("first apply");
    let second = fixture
        .control_plane
        .apply(request.clone())
        .await
        .expect("second apply");
    assert_eq!(first.metadata.generation, second.metadata.generation);

    let mut mutable_change = request.clone();
    mutable_change.agent.spec.sandbox.retention_policy = Some(RetentionPolicy::Delete);
    mutable_change.agent.spec.harnesses[0].version = Some("2.1.240".into());
    mutable_change.agent.spec.harnesses[0].default = true;
    mutable_change.agent.spec.instructions.push(agent::InstructionsSpec {
        source: PathBuf::from("environment.md"),
        optional: false,
    });
    mutable_change.agent.spec.skills.push(agent::SkillSpec {
        source: PathBuf::from("skills/review"),
        name: None,
        optional: false,
    });
    let updated_request = mutable_change.clone();
    let updated = fixture
        .control_plane
        .apply(mutable_change)
        .await
        .expect("mutable update");
    assert_eq!(updated.metadata.generation, 2);
    assert_eq!(updated.spec.harnesses[0].version.as_deref(), Some("2.1.240"));
    assert!(updated.spec.harnesses[0].default);
    assert_eq!(updated.spec.instructions, updated_request.agent.spec.instructions);
    assert_eq!(updated.spec.skills, updated_request.agent.spec.skills);

    let mut kind_set_change = updated_request.clone();
    kind_set_change.agent.spec.harnesses[0].default = true;
    kind_set_change.agent.spec.harnesses.push(agent::HarnessSpec {
        kind: agent::Harness::Codex,
        version: Some("0.149.1".into()),
        login: agent::harness::LoginSet::default(),
        auth: agent::HarnessAuthMode::Mediated,
        optional: false,
        default: false,
        defaults: agent::ModelSelection::default(),
    });
    let error = fixture
        .control_plane
        .apply(kind_set_change)
        .await
        .expect_err("harness kind set should be immutable");
    assert!(matches!(error, Error::Immutable("spec.harnesses.type")));

    let mut immutable_change = updated_request.clone();
    immutable_change.agent.spec.sandbox.platform.architecture = Some(
        if Platform::native("linux").architecture == "amd64" {
            "arm64"
        } else {
            "amd64"
        }
        .into(),
    );
    let error = fixture
        .control_plane
        .apply(immutable_change)
        .await
        .expect_err("Sandbox platform should be immutable");
    assert!(matches!(error, Error::Immutable("spec.sandbox.platform")));
    assert_eq!(
        error.to_string(),
        "spec.sandbox.platform cannot change on an existing agent. Delete the agent and apply again, which starts its disk over"
    );

    let mut init_system_change = updated_request.clone();
    init_system_change.agent.spec.sandbox.init_system = InitSystem::Image;
    let error = fixture
        .control_plane
        .apply(init_system_change)
        .await
        .expect_err("Sandbox init system should be immutable");
    assert!(matches!(error, Error::Immutable("spec.sandbox.initSystem")));

    let mut allow_change = updated_request.clone();
    allow_change.agent.spec.network.allow = agent::NetworkAllow::Hosts(vec!["github.com".into()]);
    let error = fixture
        .control_plane
        .apply(allow_change)
        .await
        .expect_err("an agent that allowed all hosts may hold DNS answers a list must not trust");
    assert!(matches!(error, Error::Immutable("spec.network.allow")));

    let mut root_mode_change = updated_request;
    let resources = &mut root_mode_change.agent.spec.sandbox.resources;
    resources.root_filesystem = RootFilesystem::direct(resources.root_filesystem.capacity());
    let error = fixture
        .control_plane
        .apply(root_mode_change)
        .await
        .expect_err("Sandbox root filesystem mode should be immutable");
    assert!(matches!(
        error,
        Error::Immutable("spec.sandbox.resources.rootFilesystem.mode")
    ));
}

#[tokio::test(flavor = "local")]
async fn secret_binding_definitions_are_mutable_desired_state() {
    let fixture = fixture();
    let request = apply_request("worker");
    fixture
        .control_plane
        .apply(request.clone())
        .await
        .expect("initial apply");

    let mut changed = request;
    changed.agent.spec.secrets.push(SecretSpec {
        environment: "GITHUB_TOKEN".into(),
        optional: false,
        placeholder: None,
        allowed_hosts: vec!["github.com".into()],
        source: Some("GH_PAT".into()),
        name: None,
    });
    let applied = fixture
        .control_plane
        .apply(changed)
        .await
        .expect("secret binding update");

    assert_eq!(applied.metadata.generation, 2);
    assert_eq!(applied.spec.secrets.len(), 1);
}

#[cfg(unix)]
#[tokio::test(flavor = "local")]
async fn directory_resolution_survives_a_symlinked_parent_of_a_missing_source() {
    // macOS and Windows temp directories canonicalize to a different spelling; a source
    // directory that does not exist on disk must still resolve by its literal path.
    let fixture = fixture();
    let real = tempfile::tempdir().expect("real directory");
    let link = tempfile::tempdir().expect("link holder");
    let alias = link.path().join("alias");
    std::os::unix::fs::symlink(real.path(), &alias).expect("symlink");
    let source_directory = alias.join("missing-source");
    let request = apply_request_in("worker", source_directory.clone());
    let applied = fixture.control_plane.apply(request).await.expect("apply");

    let resolved = fixture
        .control_plane
        .resolve_directory(&source_directory.join("nested"))
        .await
        .expect("a subdirectory of the literal source path resolves");

    assert_eq!(resolved.metadata.name, applied.metadata.name);
}

#[tokio::test(flavor = "local")]
async fn selected_secret_file_inside_a_bind_mount_is_rejected() {
    let fixture = fixture();
    let root = tempfile::tempdir().expect("temporary checkout");
    let source_directory = root.path().join("examples/worktree");
    std::fs::create_dir_all(&source_directory).expect("source directory");
    let mut request = apply_request_in("worker", source_directory.clone());
    request.agent.spec.secrets.push(SecretSpec {
        environment: "GITHUB_TOKEN".into(),
        optional: false,
        placeholder: None,
        allowed_hosts: vec!["github.com".into()],
        source: None,
        name: None,
    });
    request.agent.spec.sandbox.mounts.push(agent::MountSpec::Bind {
        source: Some(root.path().to_path_buf()),
        target: sandbox::SandboxPath::new("/home/agent/code/checkout"),
        read_only: false,
        optional: false,
    });

    let initial = fixture
        .control_plane
        .apply(request.clone())
        .await
        .expect("an absent default .env does not make the mount unsafe");

    let outside = tempfile::tempdir().expect("secret directory outside the checkout");
    request.env_file = Some(outside.path().join("worker.env"));
    let applied = fixture
        .control_plane
        .apply(request.clone())
        .await
        .expect("a secret file outside every mount is accepted");
    assert_eq!(
        applied.status.provenance.expect("provenance").env_file,
        request.env_file
    );
    assert_eq!(
        stored(&fixture, "worker").await.env_file_path(),
        outside.path().join("worker.env")
    );
    assert!(applied.metadata.generation > initial.metadata.generation);

    std::fs::write(root.path().join(".env"), "GITHUB_TOKEN=checkout-token\n").expect("environment file");
    let error = fixture
        .control_plane
        .apply(request.clone())
        .await
        .expect_err("a .env anywhere in the mount is rejected despite the external override");
    assert_eq!(exposed(&error), [(PathBuf::from(".env"), false)]);
    std::fs::remove_file(root.path().join(".env")).expect("remove environment file");

    let mut unchanged = request.clone();
    unchanged.env_file = None;
    let reapplied = fixture
        .control_plane
        .apply(unchanged)
        .await
        .expect("omitting envFile keeps the recorded path");
    assert_eq!(reapplied.metadata.generation, applied.metadata.generation);

    let mut inside = request;
    inside.env_file = Some(root.path().join("secrets.env"));
    let error = fixture
        .control_plane
        .apply(inside)
        .await
        .expect_err("an explicit secret file inside the mount is still rejected");
    assert_eq!(exposed(&error), [(PathBuf::from("secrets.env"), true)]);
}

/// `agentctl update` stores the values of another agent's environment file and deletes it, after
/// which the agent builder may be given the folder it was in.
#[tokio::test(flavor = "local")]
async fn another_agents_environment_file_counts_only_while_it_exists() {
    let fixture = fixture();
    let checkout = tempfile::tempdir().expect("checkout");
    let file = checkout.path().join("credentials.env");
    std::fs::write(&file, "GITHUB_TOKEN=value\n").expect("environment file");
    let source = tempfile::tempdir().expect("manifest directory");
    let mut request = apply_request_in("worker", source.path().to_path_buf());
    request.env_file = Some(file.clone());
    request.agent.spec.secrets.push(SecretSpec {
        environment: "GITHUB_TOKEN".into(),
        optional: false,
        placeholder: None,
        allowed_hosts: vec!["github.com".into()],
        source: None,
        name: None,
    });
    fixture.control_plane.apply(request).await.expect("applied");
    let given = [agent::control_plane::BindSource {
        source: checkout.path().to_path_buf(),
        target: None,
    }];

    let found = fixture.control_plane.exposed_files(&given).await.expect("found");
    assert_eq!(
        found
            .iter()
            .map(|file| file.environment_file.is_some())
            .collect::<Vec<_>>(),
        [true]
    );

    std::fs::remove_file(&file).expect("deleted");
    let found = fixture.control_plane.exposed_files(&given).await.expect("found");
    assert!(found.is_empty(), "{found:?}");
}

#[tokio::test(flavor = "local")]
async fn git_ignored_nested_dot_env_is_rejected_case_insensitively_without_declared_secrets() {
    let fixture = fixture();
    let checkout = tempfile::tempdir().expect("checkout");
    let relative_env = PathBuf::from("ignored").join("nested").join(".EnV");
    let ignored = checkout
        .path()
        .join(relative_env.parent().expect("environment file parent"));
    std::fs::create_dir_all(&ignored).expect("ignored directory");
    std::fs::write(checkout.path().join(".gitignore"), "ignored/\n").expect("ignore file");
    std::fs::write(checkout.path().join(&relative_env), "PRIVATE=value\n").expect("nested environment file");
    let source = tempfile::tempdir().expect("manifest directory");
    let mut request = apply_request_in("worker", source.path().to_path_buf());
    request.agent.spec.sandbox.mounts.push(agent::MountSpec::Bind {
        source: Some(checkout.path().to_path_buf()),
        target: sandbox::SandboxPath::new("/home/agent/code/checkout"),
        read_only: false,
        optional: false,
    });

    let error = fixture
        .control_plane
        .apply(request)
        .await
        .expect_err("ignored directories are still inspected case-insensitively for .env files");
    assert_eq!(exposed(&error), [(relative_env, false)]);
}

/// The person agrees to the files a mount holds, and only to those: another one asks again.
#[tokio::test(flavor = "local")]
async fn a_mount_holding_dot_env_files_takes_consent_to_exactly_those_files() {
    let fixture = fixture();
    let checkout = tempfile::tempdir().expect("checkout");
    std::fs::create_dir_all(checkout.path().join("src/web")).expect("web");
    std::fs::write(checkout.path().join("src/web/.env"), "KEY=value\n").expect("web .env");
    let source = tempfile::tempdir().expect("manifest directory");
    let mut request = apply_request_in("worker", source.path().to_path_buf());
    request.agent.spec.sandbox.mounts.push(MountSpec::Bind {
        source: Some(checkout.path().to_path_buf()),
        target: SandboxPath::new("/home/agent/code/checkout"),
        read_only: false,
        optional: false,
    });

    let refused = fixture
        .control_plane
        .apply(request.clone())
        .await
        .expect_err("not agreed to");
    let Error::ExposedFiles(files) = &refused else {
        panic!("{refused}");
    };
    assert_eq!(files[0].target, Some(SandboxPath::new("/home/agent/code/checkout")));
    let mut agreed_to = request.clone();
    agreed_to.allow_exposed_files = agreed(&refused);
    fixture.control_plane.apply(agreed_to).await.expect("agreed to");
    assert_eq!(stored(&fixture, "worker").await.exposed_files, agreed(&refused));
    reconcile(&fixture, "worker").await;
    let condition = stored(&fixture, "worker")
        .await
        .agent
        .status
        .conditions
        .into_iter()
        .find(|condition| condition.kind == Condition::EXPOSED_FILES)
        .expect("the agreed files are recorded");
    for file in agreed(&refused) {
        assert!(
            condition.message.contains(&file.display().to_string()),
            "{}",
            condition.message
        );
    }

    fixture
        .control_plane
        .apply(request.clone())
        .await
        .expect("applying again agrees to the same files");

    std::fs::write(checkout.path().join(".env"), "KEY=value\n").expect("another .env");
    let again = fixture
        .control_plane
        .apply(request.clone())
        .await
        .expect_err("another file asks again");
    assert_eq!(
        exposed(&again),
        [(PathBuf::from(".env"), false), (PathBuf::from("src/web/.env"), false)]
    );
    request.allow_exposed_files = agreed(&again);
    fixture.control_plane.apply(request).await.expect("agreed to both");
    assert_eq!(stored(&fixture, "worker").await.exposed_files, agreed(&again));
}

/// An agent's environment file holds its own secrets, which move to stored secrets instead, so
/// naming it agrees to nothing.
#[tokio::test(flavor = "local")]
async fn an_environment_file_beside_a_manifest_is_never_mounted() {
    let fixture = fixture();
    let checkout = tempfile::tempdir().expect("checkout");
    let reviewer = checkout.path().join("agents/reviewer");
    std::fs::create_dir_all(&reviewer).expect("agent folder");
    std::fs::write(reviewer.join("agent.yaml"), "").expect("manifest");
    std::fs::write(reviewer.join(".env"), "GITHUB_TOKEN=value\n").expect("environment file");
    let source = tempfile::tempdir().expect("manifest directory");
    let mut request = apply_request_in("builder", source.path().to_path_buf());
    request.agent.spec.sandbox.mounts.push(MountSpec::Bind {
        source: Some(checkout.path().to_path_buf()),
        target: SandboxPath::new("/home/agent/code/checkout"),
        read_only: true,
        optional: false,
    });

    let refused = fixture
        .control_plane
        .apply(request.clone())
        .await
        .expect_err("an environment file");
    assert_eq!(exposed(&refused), [(PathBuf::from("agents/reviewer/.env"), true)]);
    request.allow_exposed_files = agreed(&refused);
    fixture
        .control_plane
        .apply(request)
        .await
        .expect_err("naming an environment file agrees to nothing");
}

/// The file `--env-file` names holds every value an agent reads from it, also plain ones, and may hold
/// more, so it counts as the agent's environment file whatever its name.
#[tokio::test(flavor = "local")]
async fn an_environment_file_for_plain_values_is_never_mounted() {
    let fixture = fixture();
    let checkout = tempfile::tempdir().expect("checkout");
    std::fs::write(
        checkout.path().join("credentials.env"),
        "EDITOR=vim\nGITHUB_TOKEN=value\n",
    )
    .expect("environment file");
    let source = tempfile::tempdir().expect("manifest directory");
    let mut request = apply_request_in("worker", source.path().to_path_buf());
    request.env_file = Some(checkout.path().join("credentials.env"));
    request.agent.spec.environment.push(EnvironmentSpec {
        name: "EDITOR".into(),
        source: None,
        value: None,
    });
    request.agent.spec.sandbox.mounts.push(MountSpec::Bind {
        source: Some(checkout.path().to_path_buf()),
        target: SandboxPath::new("/home/agent/code/checkout"),
        read_only: true,
        optional: false,
    });

    let refused = fixture
        .control_plane
        .apply(request)
        .await
        .expect_err("an environment file");
    assert_eq!(exposed(&refused), [(PathBuf::from("credentials.env"), true)]);
    let refused = refused.to_string();
    assert!(
        refused.contains("credentials.env") && refused.contains("read by agent/worker"),
        "names what still reads it: {refused}"
    );
}

#[tokio::test(flavor = "local")]
async fn a_directory_named_dot_env_is_allowed() {
    let fixture = fixture();
    let checkout = tempfile::tempdir().expect("checkout");
    std::fs::create_dir(checkout.path().join(".ENV")).expect("directory named .ENV");
    let source = tempfile::tempdir().expect("manifest directory");
    let mut request = apply_request_in("worker", source.path().to_path_buf());
    request.agent.spec.sandbox.mounts.push(agent::MountSpec::Bind {
        source: Some(checkout.path().to_path_buf()),
        target: sandbox::SandboxPath::new("/home/agent/code/checkout"),
        read_only: false,
        optional: false,
    });

    fixture
        .control_plane
        .apply(request)
        .await
        .expect("a directory named .env is not an environment file");
}

#[cfg(unix)]
#[tokio::test(flavor = "local")]
async fn a_dot_env_symlink_is_rejected() {
    let fixture = fixture();
    let checkout = tempfile::tempdir().expect("checkout");
    std::fs::write(checkout.path().join("credentials"), "PRIVATE=value\n").expect("target file");
    std::os::unix::fs::symlink("credentials", checkout.path().join(".ENV")).expect("environment symlink");
    let source = tempfile::tempdir().expect("manifest directory");
    let mut request = apply_request_in("worker", source.path().to_path_buf());
    request.agent.spec.sandbox.mounts.push(agent::MountSpec::Bind {
        source: Some(checkout.path().to_path_buf()),
        target: sandbox::SandboxPath::new("/home/agent/code/checkout"),
        read_only: false,
        optional: false,
    });

    fixture
        .control_plane
        .apply(request)
        .await
        .expect_err("a case-variant .env symlink still exposes a file");
}

#[tokio::test(flavor = "local")]
async fn existing_default_env_outside_bind_mount_is_allowed() {
    let fixture = fixture();
    let source = tempfile::tempdir().expect("manifest directory");
    let checkout = tempfile::tempdir().expect("mounted checkout");
    let external = tempfile::tempdir().expect("external environment directory");
    std::fs::write(source.path().join(".env"), "GITHUB_TOKEN=unmounted-token\n")
        .expect("unmounted default environment file");
    let mut request = apply_request_in("worker", source.path().to_path_buf());
    request.env_file = Some(external.path().join("worker.env"));
    request.agent.spec.secrets.push(SecretSpec {
        environment: "GITHUB_TOKEN".into(),
        optional: false,
        placeholder: None,
        allowed_hosts: vec!["github.com".into()],
        source: None,
        name: None,
    });
    request.agent.spec.sandbox.mounts.push(agent::MountSpec::Bind {
        source: Some(checkout.path().to_path_buf()),
        target: sandbox::SandboxPath::new("/home/agent/code/checkout"),
        read_only: false,
        optional: false,
    });

    fixture
        .control_plane
        .apply(request)
        .await
        .expect("an unmounted default .env is not exposed");
}

#[cfg(unix)]
#[tokio::test(flavor = "local")]
async fn secret_file_reached_through_a_symlinked_ancestor_is_still_rejected() {
    let fixture = fixture();
    let checkout = tempfile::tempdir().expect("checkout");
    let link_holder = tempfile::tempdir().expect("link holder");
    let alias = link_holder.path().join("alias");
    std::os::unix::fs::symlink(checkout.path(), &alias).expect("symlink");
    let source_directory = checkout.path().join("examples/worktree");
    std::fs::create_dir_all(&source_directory).expect("source directory");
    let mut request = apply_request_in("worker", source_directory);
    request.agent.spec.secrets.push(SecretSpec {
        environment: "GITHUB_TOKEN".into(),
        optional: false,
        placeholder: None,
        allowed_hosts: vec!["github.com".into()],
        source: None,
        name: None,
    });
    request.agent.spec.sandbox.mounts.push(agent::MountSpec::Bind {
        source: Some(checkout.path().to_path_buf()),
        target: sandbox::SandboxPath::new("/home/agent/code/checkout"),
        read_only: false,
        optional: false,
    });
    // Neither the file nor its two parent directories exist yet, and the path enters the
    // mounted checkout through a symlink.
    request.env_file = Some(alias.join("secrets/not-yet/worker.env"));

    let error = fixture
        .control_plane
        .apply(request)
        .await
        .expect_err("the secret file would land inside the mounted checkout");
    assert_eq!(exposed(&error), [(PathBuf::from("secrets/not-yet/worker.env"), true)]);
}

#[tokio::test(flavor = "local")]
async fn bind_mount_exposing_another_agents_secret_file_is_rejected() {
    let fixture = fixture();
    let root = tempfile::tempdir().expect("temporary checkout");
    let with_secrets = root.path().join("agents/full");
    std::fs::create_dir_all(&with_secrets).expect("secret agent source directory");
    let mut secret_agent = apply_request_in("full", with_secrets);
    let selected_secret_file = root.path().join("credentials.txt");
    std::fs::write(&selected_secret_file, "GITHUB_TOKEN=private\n").expect("selected environment file");
    secret_agent.env_file = Some(selected_secret_file);
    secret_agent.agent.spec.secrets.push(SecretSpec {
        environment: "GITHUB_TOKEN".into(),
        optional: false,
        placeholder: None,
        allowed_hosts: vec!["github.com".into()],
        source: None,
        name: None,
    });
    fixture.control_plane.apply(secret_agent).await.expect("secret agent");

    let mounted = root.path().join("agents/worktree");
    std::fs::create_dir_all(&mounted).expect("mounted agent source directory");
    let mut worktree = apply_request_in("worktree", mounted);
    worktree.agent.spec.sandbox.mounts.push(agent::MountSpec::Bind {
        source: Some(root.path().to_path_buf()),
        target: sandbox::SandboxPath::new("/home/agent/code/checkout"),
        read_only: false,
        optional: false,
    });

    let error = fixture
        .control_plane
        .apply(worktree)
        .await
        .expect_err("the mount would expose the other agent's selected environment file");
    assert_eq!(exposed(&error), [(PathBuf::from("credentials.txt"), true)]);
}

#[tokio::test(flavor = "local")]
async fn unchanged_apply_still_requests_immediate_reconciliation() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let notifications = Rc::new(NotificationCounter::default());
    let control_plane = ControlPlane::new(store, notifications.clone());
    let request = apply_request("worker");

    control_plane.apply(request.clone()).await.expect("first apply");
    let before = notifications.0.get();
    control_plane.apply(request).await.expect("unchanged apply");

    assert!(notifications.0.get() > before);
}

#[tokio::test(flavor = "local")]
async fn selected_environment_converges_from_the_env_file_without_exporting_other_values() {
    let fixture = fixture();
    let source = tempfile::tempdir().expect("Agent source");
    let mut request = apply_request_in("worker", source.path().to_path_buf());
    request.agent.spec.environment = vec![
        EnvironmentSpec {
            name: "GIT_USER_NAME".into(),
            source: Some("HOST_GIT_NAME".into()),
            value: None,
        },
        EnvironmentSpec {
            name: "GIT_USER_EMAIL".into(),
            source: None,
            value: None,
        },
    ];
    std::fs::write(
        source.path().join(".env"),
        "HOST_GIT_NAME=First User\nGIT_USER_EMAIL=first@example.com\nUNSELECTED=private\n",
    )
    .expect("first environment file");
    fixture.control_plane.apply(request.clone()).await.expect("apply");
    reconcile(&fixture, "worker").await;
    let record = stored(&fixture, "worker").await;
    let first = fixture
        .backend
        .find(&sandbox_name(&record))
        .await
        .expect("Sandbox after first apply");
    assert_eq!(
        first.environment.get("GIT_USER_NAME").map(String::as_str),
        Some("First User")
    );
    assert_eq!(
        first.environment.get("GIT_USER_EMAIL").map(String::as_str),
        Some("first@example.com")
    );
    assert!(!first.environment.contains_key("UNSELECTED"));

    std::fs::write(
        source.path().join(".env"),
        "HOST_GIT_NAME=Second User\nGIT_USER_EMAIL=second@example.com\nUNSELECTED=still-private\n",
    )
    .expect("updated environment file");
    let reapplied = fixture.control_plane.apply(request).await.expect("unchanged reapply");
    assert_eq!(reapplied.metadata.generation, 1);
    reconcile(&fixture, "worker").await;
    let second = fixture
        .backend
        .find(&sandbox_name(&record))
        .await
        .expect("Sandbox after environment update");
    assert_eq!(
        second.environment.get("GIT_USER_NAME").map(String::as_str),
        Some("Second User")
    );
    assert_eq!(
        second.environment.get("GIT_USER_EMAIL").map(String::as_str),
        Some("second@example.com")
    );
    assert!(!second.environment.contains_key("UNSELECTED"));
}

/// A value the manifest gives needs no environment file, and one read from the file is flagged,
/// with the variables to move, as a later release stops reading it.
#[tokio::test(flavor = "local")]
async fn manifest_values_need_no_environment_file_and_values_from_one_are_flagged() {
    let fixture = fixture();
    let source = tempfile::tempdir().expect("Agent source");
    let mut request = apply_request_in("worker", source.path().to_path_buf());
    request.agent.spec.environment = vec![EnvironmentSpec {
        name: "EDITOR".into(),
        source: None,
        value: Some("vim".into()),
    }];
    fixture.control_plane.apply(request.clone()).await.expect("apply");
    reconcile(&fixture, "worker").await;
    let record = stored(&fixture, "worker").await;
    let sandbox = fixture
        .backend
        .find(&sandbox_name(&record))
        .await
        .expect("Sandbox without an environment file");
    assert_eq!(sandbox.environment.get("EDITOR").map(String::as_str), Some("vim"));
    let flagged = |record: &agent::control_plane::AgentRecord| {
        record
            .agent
            .status
            .conditions
            .iter()
            .find(|condition| condition.kind == Condition::ENVIRONMENT_FILE)
            .map(|condition| condition.message.clone())
    };
    assert_eq!(flagged(&record), None);

    request.agent.spec.environment.push(EnvironmentSpec {
        name: "PAGER".into(),
        source: None,
        value: None,
    });
    std::fs::write(source.path().join(".env"), "PAGER=less\n").expect("environment file");
    fixture
        .control_plane
        .apply(request)
        .await
        .expect("apply with a value from the file");
    reconcile(&fixture, "worker").await;
    let message = flagged(&stored(&fixture, "worker").await).expect("flagged");
    assert!(message.starts_with("reads PAGER from "), "{message}");
    assert!(message.contains("moving-off-the-environment-file"), "{message}");
}

#[tokio::test(flavor = "local")]
async fn selected_environment_requires_present_non_empty_values() {
    let fixture = fixture();
    let source = tempfile::tempdir().expect("Agent source");
    let mut request = apply_request_in("worker", source.path().to_path_buf());
    request.agent.spec.environment = vec![
        EnvironmentSpec {
            name: "GIT_USER_NAME".into(),
            source: None,
            value: None,
        },
        EnvironmentSpec {
            name: "GIT_USER_EMAIL".into(),
            source: None,
            value: None,
        },
    ];
    std::fs::write(source.path().join(".env"), "GIT_USER_NAME=\n").expect("incomplete environment file");
    fixture.control_plane.apply(request).await.expect("apply");
    let id = stored(&fixture, "worker").await.id;

    let error = fixture
        .reconciler
        .reconcile(id)
        .await
        .expect_err("empty selected value must fail");
    assert!(matches!(error, Error::Invalid(message) if message.contains("GIT_USER_NAME") && message.contains("empty")));

    std::fs::write(source.path().join(".env"), "GIT_USER_NAME=Ready\n").expect("missing environment value");
    let error = fixture
        .reconciler
        .reconcile(id)
        .await
        .expect_err("missing selected value must fail");
    assert!(
        matches!(error, Error::Invalid(message) if message.contains("GIT_USER_EMAIL") && message.contains("does not define"))
    );
}

#[tokio::test(flavor = "local")]
async fn apply_requires_an_absolute_source_directory() {
    let fixture = fixture();
    let mut request = apply_request("worker");
    request.source_directory = PathBuf::from("relative");

    let error = fixture
        .control_plane
        .apply(request)
        .await
        .expect_err("relative source should fail");
    assert!(matches!(error, Error::Invalid(_)));
}

#[tokio::test(flavor = "local")]
async fn retained_sandbox_is_not_inherited_by_a_reused_agent_name() {
    let fixture = fixture();
    let request = apply_request("worker");
    fixture.control_plane.apply(request.clone()).await.expect("apply");
    let first_record = stored(&fixture, "worker").await;
    reconcile(&fixture, "worker").await;
    let first_sandbox_name = sandbox_name(&first_record);
    let original_id = fixture.backend.find(&first_sandbox_name).await.expect("sandbox").id;

    fixture.control_plane.delete("worker").await.expect("delete request");
    fixture.reconciler.reconcile(first_record.id).await.expect("release");
    assert!(matches!(
        fixture.control_plane.get("worker").await,
        Err(Error::NotFound)
    ));

    fixture.control_plane.apply(request.clone()).await.expect("re-apply");
    let second_record = stored(&fixture, "worker").await;
    assert_ne!(first_record.id, second_record.id);
    reconcile(&fixture, "worker").await;
    let second_id = fixture
        .backend
        .find(&sandbox_name(&second_record))
        .await
        .expect("new sandbox")
        .id;
    assert_ne!(second_id, original_id);
    assert_eq!(fixture.backend.count(), 2);

    let mut delete_request = request;
    delete_request.agent.spec.sandbox.retention_policy = Some(RetentionPolicy::Delete);
    fixture
        .control_plane
        .apply(delete_request)
        .await
        .expect("update retention");
    fixture.control_plane.delete("worker").await.expect("delete request");
    reconcile(&fixture, "worker").await;
    assert_eq!(fixture.backend.count(), 1);
    assert_eq!(
        fixture
            .backend
            .find(&first_sandbox_name)
            .await
            .expect("retained sandbox")
            .id,
        original_id
    );
}

#[tokio::test(flavor = "local")]
async fn omitted_retention_deletes_the_sandbox() {
    let fixture = fixture();
    let mut request = apply_request("worker");
    request.agent.spec.sandbox.retention_policy = None;
    let applied = fixture.control_plane.apply(request).await.expect("apply");
    assert_eq!(applied.spec.sandbox.retention_policy, None);
    reconcile(&fixture, "worker").await;
    let id = stored(&fixture, "worker").await.id;
    fixture.control_plane.delete("worker").await.expect("delete request");
    fixture.reconciler.reconcile(id).await.expect("delete sandbox");
    assert_eq!(fixture.backend.count(), 0);
}

/// An agent `worker` whose sandbox ensures fail as planned, reconciled by a
/// running controller, with a waiter over the same change history.
struct Waiting {
    store: Rc<memory::InMemoryAgentStore>,
    backend: Rc<sandbox_memory::Provider>,
    provisioning: ProvisioningState,
    execution: Rc<ExecutionService>,
    wakeup: agent::control_plane::Wakeup,
    task: tokio::task::JoinHandle<()>,
}

/// A controller interval short enough for a test to wait through background retries.
const BACKGROUND_RETRIES: Duration = Duration::from_millis(20);
/// A controller interval long enough that only a test's own wakeups reconcile.
const NO_BACKGROUND_PASSES: Duration = Duration::from_mins(1);

async fn waiting(failures: impl IntoIterator<Item = PlannedFailure>, interval: Duration) -> Waiting {
    let changes = Changes::new();
    let store = Rc::new(memory::InMemoryAgentStore::with_changes(changes.clone()));
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider: Rc<dyn Provider> = Rc::new(PlannedProvider::new(backend.clone(), failures));
    let provisioning = ProvisioningState::new(changes.clone());
    let sandboxes = sandbox_service(provider);
    let reconciler = Rc::new(Reconciler::new(store.clone(), sandboxes.clone(), provisioning.clone()));
    let (controller, wakeup) = Controller::new(store.clone(), reconciler, interval, Rc::new(|_, _| {}));
    let execution = Rc::new(ExecutionService::new(
        store.clone(),
        Convergence::new(wakeup.clone(), store.clone(), changes),
        sandboxes,
    ));
    let task = tokio::task::spawn_local(controller.run());
    tokio::task::yield_now().await;
    control_plane.apply(apply_request("worker")).await.expect("apply");
    Waiting {
        store,
        backend,
        provisioning,
        execution,
        wakeup,
        task,
    }
}

impl Waiting {
    async fn id(&self) -> AgentId {
        self.store.get_by_name("worker").await.expect("stored agent").id
    }
}

#[tokio::test(flavor = "local")]
async fn execution_target_waits_for_agent_convergence() {
    let fixture = waiting([], NO_BACKGROUND_PASSES).await;
    let target = tokio::time::timeout(
        Duration::from_secs(1),
        fixture.execution.ensure("worker", WaitPolicy::FirstPass),
    )
    .await
    .expect("execution target should not wait for the periodic scan")
    .expect("ready execution target");

    assert_eq!(target.operating_system, "linux");
    assert_eq!(target.sandbox.provider().as_str(), "memory");
    assert!(target.sandbox.id().is_some());
    assert_eq!(fixture.backend.count(), 1);
    fixture.task.abort();
}

#[tokio::test(flavor = "local")]
async fn a_connection_asked_for_in_one_sandbox_never_reaches_another() {
    let fixture = waiting([], NO_BACKGROUND_PASSES).await;
    fixture
        .execution
        .ensure("worker", WaitPolicy::FirstPass)
        .await
        .expect("ready execution target");
    let another: ::sandbox::SandboxId = "00000000-0000-4000-8000-000000000001".parse().expect("a sandbox ID");

    let Err(refused) = fixture.execution.dial("worker", 8080, Some(&another)).await else {
        panic!("a connection reached another sandbox");
    };

    assert!(refused.to_string().contains("another sandbox"), "{refused}");
    fixture.task.abort();
}

#[tokio::test(flavor = "local")]
async fn a_connection_reaches_the_sandbox_of_an_agent_that_is_no_longer_ready() {
    let fixture = waiting([], NO_BACKGROUND_PASSES).await;
    let target = fixture
        .execution
        .ensure("worker", WaitPolicy::FirstPass)
        .await
        .expect("ready execution target");
    let record = fixture.store.get_by_name("worker").await.expect("stored agent");
    let mut status = record.agent.status.clone();
    status.conditions = vec![Condition {
        kind: Condition::READY.into(),
        status: ConditionStatus::False,
        reason: "SetupFailed".into(),
        message: "a later pass failed".into(),
        last_transition_time: None,
    }];
    fixture
        .store
        .update_status(record.id, record.agent.metadata.generation, status)
        .await
        .expect("status");

    let Err(error) = fixture.execution.dial("worker", 8080, target.sandbox.id()).await else {
        panic!("the memory sandbox takes no connections");
    };

    // Only the sandbox refuses it, as the memory sandbox connects to no ports.
    assert!(error.to_string().contains("cannot connect to ports"), "{error}");
    fixture.task.abort();
}

/// The `Ready` and `SandboxReady` conditions after one pass whose sandbox fails with a guest I/O
/// error while the host filesystem holding it has `disk`.
async fn conditions_after_an_io_error(disk: DiskSpace) -> Vec<(String, String, String)> {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    let provider = PlannedProvider::new(
        Rc::new(sandbox_memory::Provider::new()),
        [PlannedFailure::Transient(
            "sandbox fs error: open: I/O error (os error 5)".into(),
        )],
    )
    .with_host_disk(disk);
    let reconciler = reconciler(store.clone(), Rc::new(provider));
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("stored agent").id;
    reconciler.reconcile(id).await.expect_err("the sandbox fails");
    store
        .get(id)
        .await
        .expect("stored agent")
        .agent
        .status
        .conditions
        .into_iter()
        .filter(|condition| [Condition::READY, Condition::SANDBOX_READY].contains(&condition.kind.as_str()))
        .map(|condition| (condition.kind, condition.reason, condition.message))
        .collect()
}

#[tokio::test(flavor = "local")]
async fn a_failure_while_the_host_disk_is_full_names_the_full_disk() {
    const GIB: u64 = 1 << 30;
    let error = "sandbox fs error: open: I/O error (os error 5)";

    let full = conditions_after_an_io_error(DiskSpace {
        available: 512 << 20,
        total: 934 * GIB,
    })
    .await;
    assert_eq!(full.len(), 2, "{full:?}");
    for (kind, reason, message) in &full {
        assert_eq!(reason, Condition::REASON_HOST_DISK_FULL, "{kind}");
        assert!(message.contains("512.0 MiB of 934.0 GiB free"), "{kind}: {message}");
        assert!(message.ends_with(error), "{kind} keeps the original error: {message}");
    }

    let ample = conditions_after_an_io_error(DiskSpace {
        available: 200 * GIB,
        total: 934 * GIB,
    })
    .await;
    let reasons = ample
        .iter()
        .map(|(kind, reason, _)| (kind.as_str(), reason.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        reasons,
        [("Ready", "SandboxReconcileFailed"), ("SandboxReady", "ReconcileFailed")],
        "an I/O error alone does not mean the disk is full"
    );
    for (kind, _, message) in &ample {
        assert!(!message.contains("full"), "{kind}: {message}");
        assert!(message.ends_with(error), "{kind}: {message}");
    }
}

#[tokio::test(flavor = "local")]
async fn an_invalid_failure_fails_the_wait_immediately() {
    let fixture = waiting(
        [PlannedFailure::Invalid(
            ".env does not define required variable \"GITHUB_TOKEN\"".into(),
        )],
        NO_BACKGROUND_PASSES,
    )
    .await;
    let error = fixture
        .execution
        .ensure("worker", WaitPolicy::UntilConverged)
        .await
        .expect_err("invalid preparation must fail fast");

    assert!(matches!(error, Error::Invalid(message) if message.contains("GITHUB_TOKEN")));
    let stored = fixture.store.get(fixture.id().await).await.expect("stored agent");
    assert_eq!(stored.agent.status.failure, Some(FailureKind::Invalid));
    let provisioning = fixture.provisioning.get(stored.id).expect("failed pass");
    assert!(matches!(
        provisioning.progress.status(),
        sandbox::progress::OperationStatus::Failed { .. }
    ));
    fixture.task.abort();
}

#[tokio::test(flavor = "local")]
async fn a_provider_rejection_is_permanent_and_fails_the_wait_immediately() {
    let fixture = waiting([PlannedFailure::Rejected], NO_BACKGROUND_PASSES).await;
    let error = tokio::time::timeout(
        Duration::from_secs(1),
        fixture.execution.ensure("worker", WaitPolicy::UntilConverged),
    )
    .await
    .expect("a permanent rejection must not be waited through")
    .expect_err("rejected request fails");

    assert!(matches!(error, Error::Invalid(message) if message.contains("fractional CPUs")));
    fixture.task.abort();
}

#[tokio::test(flavor = "local")]
async fn a_flood_of_progress_does_not_stall_the_wait() {
    let fixture = waiting(
        [PlannedFailure::InvalidAfterFlood(
            ".env does not define required variable \"GITHUB_TOKEN\"".into(),
        )],
        NO_BACKGROUND_PASSES,
    )
    .await;
    let error = tokio::time::timeout(
        Duration::from_secs(1),
        fixture.execution.ensure("worker", WaitPolicy::UntilConverged),
    )
    .await
    .expect("progress volume must not stall the request")
    .expect_err("invalid preparation must fail");

    assert!(matches!(error, Error::Invalid(message) if message.contains("GITHUB_TOKEN")));
    fixture.task.abort();
}

#[tokio::test(flavor = "local")]
async fn waiting_follows_background_retries_after_transient_failures() {
    let fixture = waiting(
        [
            PlannedFailure::Transient("temporary runtime failure".into()),
            PlannedFailure::Transient("temporary runtime failure".into()),
        ],
        BACKGROUND_RETRIES,
    )
    .await;
    let target = tokio::time::timeout(
        Duration::from_secs(1),
        fixture.execution.ensure("worker", WaitPolicy::UntilConverged),
    )
    .await
    .expect("background retry should complete")
    .expect("eventual execution target");

    assert!(target.sandbox.id().is_some());
    let provisioning = fixture.provisioning.get(fixture.id().await).expect("latest pass");
    assert_eq!(
        provisioning.progress.status(),
        &sandbox::progress::OperationStatus::Succeeded,
        "the latest pass is the retry that succeeded"
    );
    fixture.task.abort();
}

#[tokio::test(flavor = "local")]
async fn provisioning_is_projected_but_not_stored_and_omitted_after_success() {
    let changes = Changes::new();
    let store = Rc::new(memory::InMemoryAgentStore::with_changes(changes.clone()));
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider: Rc<dyn Provider> = Rc::new(PlannedProvider::new(
        backend,
        [PlannedFailure::Transient("temporary runtime failure".into())],
    ));
    let provisioning = ProvisioningState::new(changes.clone());
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()))
        .with_provisioning(provisioning.clone());
    let reconciler = Reconciler::new(store.clone(), sandbox_service(provider), provisioning.clone());
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("stored agent").id;

    reconciler.reconcile(id).await.expect_err("planned transient failure");
    let failed = control_plane.get("worker").await.expect("failed agent");
    assert_eq!(failed.status.failure, Some(FailureKind::Transient));
    let summary = failed.status.progress.expect("failed provisioning");
    assert!(matches!(
        summary.progress.status(),
        sandbox::progress::OperationStatus::Failed { detail } if detail.contains("temporary runtime failure")
    ));
    assert_eq!(
        store.get(id).await.expect("stored agent").agent.status.progress,
        None,
        "provisioning is projected, never stored"
    );

    reconciler.reconcile(id).await.expect("retry succeeds");
    let ready = control_plane.get("worker").await.expect("ready agent");
    assert!(ready.status.is_ready());
    assert_eq!(ready.status.failure, None);
    assert_eq!(ready.status.progress, None, "a succeeded pass is not listed");
    let finished = provisioning.get(id).expect("finished pass");
    assert_ne!(finished.pass, summary.pass, "each retry is a new pass");
    assert_eq!(
        finished.progress.status(),
        &sandbox::progress::OperationStatus::Succeeded
    );
    assert!(
        finished
            .progress
            .finished()
            .iter()
            .any(|phase| phase.phase == agent::progress::SETUP && phase.outcome == sandbox::Outcome::Completed),
        "Agent setup is reported as a phase of the pass"
    );

    let revision = changes.revision();
    reconciler.reconcile(id).await.expect("resync of a Ready agent");
    assert_eq!(
        provisioning.get(id),
        Some(finished),
        "a resync that succeeds leaves the pass that provisioned the agent"
    );
    let resynced = control_plane.get("worker").await.expect("resynced agent");
    assert_eq!(resynced.status.progress, None);
    assert!(resynced.status.is_ready());
    assert_eq!(
        changes.revision(),
        revision,
        "a resync that changes nothing wakes no watcher"
    );
}

#[tokio::test(flavor = "local")]
async fn an_apply_during_a_pass_answers_with_the_phase_a_get_does() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let provisioning = ProvisioningState::default();
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()))
        .with_provisioning(provisioning.clone());
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("stored agent").id;
    let pass = SandboxObserver::new(id, provisioning);
    let _phase = pass.reporter().start_phase(agent::progress::SETUP).await;

    let mut changed = apply_request("worker");
    changed.agent.spec.sandbox.resources.cpu = "3".parse().expect("CPU");
    let applied = control_plane.apply(changed).await.expect("apply a change");

    assert_eq!(applied.metadata.generation, 2);
    assert_eq!(applied.status.phase, Some(agent::AgentPhase::Provisioning));
    assert_eq!(
        control_plane.get("worker").await.expect("get").status.phase,
        applied.status.phase
    );
}

#[tokio::test(flavor = "local")]
async fn progress_trims_only_the_output_of_the_pass_the_follower_has_seen() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let provisioning = ProvisioningState::default();
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()))
        .with_provisioning(provisioning.clone());
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("stored agent").id;
    let texts = |provisioning: &agent::progress::Provisioning| {
        provisioning
            .progress
            .output()
            .lines()
            .map(|line| line.text.clone())
            .collect::<Vec<_>>()
    };

    let first = SandboxObserver::new(id, provisioning.clone());
    let phase = first.reporter().start_phase(agent::progress::SETUP).await;
    let step = first.reporter().steps().start_step("Sync home").await;
    step.output(sandbox::OutputStream::Stdout, "one\ntwo\n").await;
    let (_, full) = control_plane.progress("worker", None).await.expect("progress");
    let full = full.expect("first pass");
    assert_eq!(texts(&full), ["one", "two"]);

    let seen = OutputPosition {
        pass: full.pass,
        sequence: 1,
    };
    let (_, trimmed) = control_plane.progress("worker", Some(seen)).await.expect("progress");
    assert_eq!(
        texts(&trimmed.expect("first pass")),
        ["two"],
        "output already seen is left out"
    );
    drop((step, phase, first));

    let second = SandboxObserver::new(id, provisioning.clone());
    let _phase = second.reporter().start_phase(agent::progress::SETUP).await;
    let step = second.reporter().steps().start_step("Sync home").await;
    step.output(sandbox::OutputStream::Stdout, "three\n").await;
    let (_, next) = control_plane.progress("worker", Some(seen)).await.expect("progress");
    let next = next.expect("second pass");
    assert_ne!(next.pass, full.pass);
    assert_eq!(texts(&next), ["three"], "a position in another pass trims nothing");
}

#[tokio::test(flavor = "local")]
async fn a_first_pass_wait_returns_its_failure_and_until_ready_waits_through_retries() {
    let fixture = waiting(
        [
            PlannedFailure::Transient("temporary runtime failure".into()),
            PlannedFailure::Transient("temporary runtime failure".into()),
        ],
        BACKGROUND_RETRIES,
    )
    .await;
    let error = fixture
        .execution
        .ensure("worker", WaitPolicy::FirstPass)
        .await
        .expect_err("first pass fails");
    assert!(matches!(error, Error::Daemon(message) if message.contains("temporary runtime failure")));

    let target = tokio::time::timeout(
        Duration::from_secs(1),
        fixture.execution.ensure("worker", WaitPolicy::UntilConverged),
    )
    .await
    .expect("background retry should complete")
    .expect("eventual execution target");
    assert!(target.sandbox.id().is_some());
    fixture.task.abort();
}

#[tokio::test(flavor = "local")]
async fn dropping_a_wait_does_not_stop_background_reconciliation() {
    // Every pass fails until the wait is dropped, so the failure stays visible
    // and only a pass that starts after the drop can succeed.
    let ended = Rc::new(Cell::new(false));
    let fixture = waiting(
        [PlannedFailure::Outage {
            message: "temporary runtime failure".into(),
            ended: ended.clone(),
        }],
        BACKGROUND_RETRIES,
    )
    .await;
    let id = fixture.id().await;
    let waiting = fixture.execution.clone();
    let wait = tokio::task::spawn_local(async move { waiting.ensure("worker", WaitPolicy::UntilConverged).await });
    tokio::time::timeout(Duration::from_secs(1), async {
        while !fixture.provisioning.get(id).is_some_and(|pass| {
            matches!(
                pass.progress.status(),
                sandbox::progress::OperationStatus::Failed { .. }
            )
        }) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("transient failure recorded");
    wait.abort();
    ended.set(true);

    tokio::time::timeout(Duration::from_secs(1), async {
        while fixture.backend.count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("background controller should keep reconciling");
    let _ = fixture.wakeup;
    fixture.task.abort();
}

#[tokio::test(flavor = "local")]
async fn controller_runs_agents_concurrently_and_serializes_reruns_per_id() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    control_plane.apply(apply_request("slow")).await.expect("slow agent");
    control_plane.apply(apply_request("fast")).await.expect("fast agent");
    let slow = store.get_by_name("slow").await.expect("slow record").id;

    let backend = Rc::new(sandbox_memory::Provider::new());
    let started = Rc::new(Notify::new());
    let release = Rc::new(Notify::new());
    let slow_calls = Rc::new(Cell::new(0));
    let provider: Rc<dyn Provider> = Rc::new(MemoryProvider::new(backend.clone()).with_blocking(Blocking {
        agent: slow,
        calls: slow_calls.clone(),
        started: started.clone(),
        release: release.clone(),
    }));
    let reconciler = Rc::new(reconciler(store.clone(), provider));
    let (controller, wakeup) = Controller::new(store.clone(), reconciler, Duration::from_mins(1), Rc::new(|_, _| {}));
    let task = tokio::task::spawn_local(controller.run());

    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .expect("slow reconciliation should start");
    let selected = store.get(slow).await.expect("selected slow agent");
    assert!(matches!(
        selected.agent.status.sandbox,
        Some(agent::sandbox::Assignment::Selected { .. })
    ));
    wakeup.notify(slow);
    wakeup.notify(slow);
    wakeup.notify(slow);
    tokio::time::timeout(Duration::from_secs(1), async {
        while backend.count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fast agent should finish while the slow agent is blocked");

    release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), async {
        while backend.count() != 2 || slow_calls.get() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("queued notifications should coalesce into one serialized rerun");
    task.abort();
}

/// The guest probe for an SSH server, whatever its exact form.
fn is_ssh_server_check(spec: &sandbox::execution::ExecutionSpec) -> bool {
    matches!(
        spec.program(),
        sandbox::execution::Program::Command { args, .. }
            if args.iter().any(|argument| argument == "/usr/sbin/sshd") && !args.iter().any(|argument| argument == "-T")
    )
}

/// The guest evaluation of the effective server policy, whatever its exact form.
fn is_ssh_policy_check(spec: &sandbox::execution::ExecutionSpec) -> bool {
    matches!(
        spec.program(),
        sandbox::execution::Program::Command { args, .. } if args.iter().any(|argument| argument == "-T")
    )
}

fn exited(code: i32) -> Vec<sandbox::execution::ExecutionEvent> {
    vec![
        sandbox::execution::ExecutionEvent::Started { process_id: None },
        sandbox::execution::ExecutionEvent::Exited(sandbox::execution::ExitStatus { code }),
    ]
}

#[tokio::test(flavor = "local")]
async fn ssh_access_is_reported_underneath_ready_and_cleaned_up_on_deletion() {
    let temporary = TempDirectory::new("ssh-access");
    let home = agent::local::home::ControlPlaneHome::resolve(Some(&temporary.path().join("home"))).expect("home");
    home.prepare().expect("prepare home");
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider: Rc<dyn Provider> = Rc::new(MemoryProvider::new(backend.clone()));
    let keys = Rc::new(agent::ssh::memory::InMemoryHostKeyStore::new());
    let ssh = Rc::new(
        agent::ssh::Access::new(
            &home,
            PathBuf::from("/usr/local/bin/agentctl"),
            keys.clone(),
            store.clone(),
        )
        .with_user_home(None),
    );
    let reconciler =
        Reconciler::new(store.clone(), sandbox_service(provider), ProvisioningState::default()).with_ssh_access(ssh);
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    let mut request = apply_request("worker");
    request.agent.spec.access = vec![agent::AccessSpec::Ssh {}];
    control_plane.apply(request).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("stored").id;

    // The image lacks a server: the agent is not Ready and the failure is permanent.
    backend.queue_execution_events_matching(is_ssh_server_check, exited(1));
    let error = reconciler
        .reconcile(id)
        .await
        .expect_err("missing server fails the pass");
    assert_eq!(agent::ReconcileFailure::classify(&error).kind, FailureKind::Invalid);
    let status = store.get(id).await.expect("record").agent.status;
    let ready = status.ready_condition().expect("Ready condition");
    assert_eq!(ready.status, ConditionStatus::False);
    assert_eq!(ready.reason, "SshAccessFailed");
    assert!(ready.message.contains("cannot provide SSH access"));
    let ssh_ready = status
        .conditions
        .iter()
        .find(|condition| condition.kind == agent::Condition::SSH_READY)
        .expect("SshReady condition");
    assert_eq!(ssh_ready.status, ConditionStatus::False);
    assert!(
        status
            .sandbox
            .as_ref()
            .and_then(agent::sandbox::Assignment::id)
            .is_some()
    );
    assert!(!keys.contains(id));

    // A server is present: the agent is Ready and SshReady is reported alongside SandboxReady.
    backend.queue_execution_events_matching(is_ssh_server_check, exited(0));
    backend.queue_execution_events_matching(
        is_ssh_policy_check,
        vec![
            sandbox::execution::ExecutionEvent::Started { process_id: None },
            sandbox::execution::ExecutionEvent::Stdout(b"permituserenvironment yes\nusepam no\n".as_slice().into()),
            sandbox::execution::ExecutionEvent::Exited(sandbox::execution::ExitStatus { code: 0 }),
        ],
    );
    reconciler.reconcile(id).await.expect("reconcile with a server");
    let status = store.get(id).await.expect("record").agent.status;
    assert!(status.is_ready());
    assert_eq!(
        status
            .conditions
            .iter()
            .map(|condition| (condition.kind.as_str(), condition.status))
            .collect::<Vec<_>>(),
        [
            (agent::Condition::SANDBOX_READY, ConditionStatus::True),
            (agent::Condition::SANDBOX_RESPONSIVE, ConditionStatus::Unknown),
            (agent::Condition::SSH_READY, ConditionStatus::True),
            (agent::Condition::READY, ConditionStatus::True),
        ]
    );
    assert!(keys.contains(id));

    // What access leaves on the host is covered in ssh_access.rs; deletion reaches it.
    control_plane.delete("worker").await.expect("delete request");
    reconciler.reconcile(id).await.expect("delete");
    assert!(!keys.contains(id));
}

/// A Linux platform whose setup can be made to wait forever, as setup does
/// when its guest stops answering Executions.
#[derive(Default)]
struct StallingPlatform {
    stall: Cell<bool>,
    /// Setup fails at once, as a command timing out inside the guest does.
    fail: Cell<bool>,
    setups: Cell<usize>,
    started: Notify,
}

impl PlatformAdapter for StallingPlatform {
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
        Box::pin(async move {
            self.setups.set(self.setups.get() + 1);
            if self.fail.get() {
                return Err(Error::SandboxSetup("`codex --version` did not finish within 5s".into()));
            }
            if self.stall.get() {
                self.started.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(PlatformSetup::default())
        })
    }
}

/// An agent `worker` whose guest heartbeat and setup the test controls.
struct Stalling {
    store: Rc<memory::InMemoryAgentStore>,
    backend: Rc<sandbox_memory::Provider>,
    platform: Rc<StallingPlatform>,
    sandboxes: Rc<Service>,
    reconciler: Rc<Reconciler>,
    id: AgentId,
}

async fn stalling(changes: Changes) -> Stalling {
    let store = Rc::new(memory::InMemoryAgentStore::with_changes(changes));
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider: Rc<dyn Provider> = Rc::new(MemoryProvider::new(backend.clone()));
    let platform = Rc::new(StallingPlatform::default());
    let sandboxes =
        Rc::new(Service::new([provider], [platform.clone() as Rc<dyn PlatformAdapter>]).expect("Sandbox service"));
    let reconciler = Rc::new(Reconciler::new(
        store.clone(),
        sandboxes.clone(),
        ProvisioningState::default(),
    ));
    ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()))
        .apply(apply_request("worker"))
        .await
        .expect("apply");
    let id = store.get_by_name("worker").await.expect("stored agent").id;
    Stalling {
        store,
        backend,
        platform,
        sandboxes,
        reconciler,
        id,
    }
}

impl Stalling {
    async fn record(&self) -> AgentRecord {
        self.store.get(self.id).await.expect("stored agent")
    }

    /// Reports `sequence` as the guest's heartbeat.
    async fn beat(&self, sequence: u64) {
        let record = self.record().await;
        let sandbox = record
            .agent
            .status
            .sandbox
            .as_ref()
            .and_then(agent::sandbox::Assignment::id)
            .expect("materialized sandbox");
        self.backend
            .set_guest_heartbeat(sandbox, Some(GuestHeartbeat::new(sequence)))
            .expect("heartbeat should be set");
    }
}

fn condition<'a>(status: &'a Status, kind: &str) -> &'a agent::Condition {
    status
        .conditions
        .iter()
        .find(|condition| condition.kind == kind)
        .expect("the condition should be recorded")
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_stalled_guest_ends_setup_and_its_agent_reports_it_unresponsive() {
    let fixture = stalling(Changes::new()).await;
    fixture.reconciler.reconcile(fixture.id).await.expect("first pass");
    let status = fixture.record().await.agent.status;
    assert!(status.is_ready());
    assert_eq!(
        condition(&status, agent::Condition::SANDBOX_RESPONSIVE).reason,
        "HeartbeatNotObserved"
    );
    fixture.beat(1).await;
    tokio::time::advance(Duration::from_secs(1)).await;
    fixture.beat(2).await;

    fixture.platform.stall.set(true);
    let pass = tokio::task::spawn_local({
        let reconciler = fixture.reconciler.clone();
        let id = fixture.id;
        async move { reconciler.reconcile(id).await }
    });
    fixture.platform.started.notified().await;

    // The heartbeat stays at 2, so the pass's own inspections find the stall.
    let result = pass.await.expect("the pass should not panic");
    assert!(
        matches!(result, Err(Error::SandboxUnresponsive(_))),
        "the stalled pass should end as unresponsive, got {result:?}"
    );
    let status = fixture.record().await.agent.status;
    let ready = condition(&status, agent::Condition::READY);
    assert_eq!(
        (ready.status, ready.reason.as_str()),
        (ConditionStatus::False, "SandboxUnresponsive")
    );
    let responsive = condition(&status, agent::Condition::SANDBOX_RESPONSIVE);
    assert_eq!(
        (responsive.status, responsive.reason.as_str()),
        (ConditionStatus::False, "HeartbeatStale")
    );
    assert_eq!(
        condition(&status, agent::Condition::SANDBOX_READY).status,
        ConditionStatus::True,
        "the sandbox lifecycle is unchanged"
    );
    assert_eq!(status.failure, Some(FailureKind::Transient));

    // While the guest stays stalled, a pass does not reach into it.
    let setups = fixture.platform.setups.get();
    let result = fixture.reconciler.reconcile(fixture.id).await;
    assert!(matches!(result, Err(Error::SandboxUnresponsive(_))), "{result:?}");
    assert_eq!(fixture.platform.setups.get(), setups);

    // A heartbeat that advances again makes the agent Ready.
    fixture.platform.stall.set(false);
    fixture.beat(3).await;
    fixture.reconciler.reconcile(fixture.id).await.expect("recovered pass");
    let status = fixture.record().await.agent.status;
    assert!(status.is_ready());
    let responsive = condition(&status, agent::Condition::SANDBOX_RESPONSIVE);
    assert_eq!(
        (responsive.status, responsive.reason.as_str()),
        (ConditionStatus::True, "HeartbeatAdvancing")
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn work_on_an_opened_sandbox_runs_long_after_the_last_pass_while_the_guest_beats() {
    let fixture = stalling(Changes::new()).await;
    fixture.reconciler.reconcile(fixture.id).await.expect("first pass");
    fixture.beat(1).await;
    fixture
        .reconciler
        .reconcile(fixture.id)
        .await
        .expect("pass that sees the heartbeat");
    tokio::time::advance(UNRESPONSIVE_AFTER * 4).await;
    fixture.beat(2).await;

    let record = fixture.record().await;
    let sandbox = fixture.sandboxes.open(&record).await.expect("open");
    let result = fixture
        .sandboxes
        .guard_guest(&record, &sandbox.snapshot().id, async { Ok(()) })
        .await;

    assert!(
        result.is_ok(),
        "the heartbeat open saw has advanced, so the guest is not stalled: {result:?}"
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_failure_from_a_guest_that_stopped_beating_is_reported_as_the_stall() {
    let fixture = stalling(Changes::new()).await;
    fixture.reconciler.reconcile(fixture.id).await.expect("first pass");
    fixture.beat(1).await;
    fixture.platform.fail.set(true);

    let result = fixture.reconciler.reconcile(fixture.id).await;

    assert!(matches!(result, Err(Error::SandboxUnresponsive(_))), "{result:?}");
    let status = fixture.record().await.agent.status;
    assert_eq!(
        condition(&status, agent::Condition::READY).reason,
        "SandboxUnresponsive"
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_failure_from_a_guest_that_still_beats_stands() {
    let fixture = stalling(Changes::new()).await;
    fixture.reconciler.reconcile(fixture.id).await.expect("first pass");
    fixture.beat(1).await;
    fixture.platform.fail.set(true);
    let beating = tokio::task::spawn_local({
        let fixture = Rc::new(fixture);
        let pass = fixture.clone();
        let beats = async move {
            let mut sequence = 1;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                sequence += 1;
                fixture.beat(sequence).await;
            }
        };
        async move {
            tokio::select! {
                () = beats => unreachable!(),
                result = pass.reconciler.reconcile(pass.id) => result,
            }
        }
    });

    let result = beating.await.expect("the pass should not panic");

    assert!(
        matches!(&result, Err(Error::SandboxSetup(message)) if message.contains("codex --version")),
        "{result:?}"
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn an_agent_with_a_stalled_guest_can_still_be_deleted() {
    let fixture = stalling(Changes::new()).await;
    fixture.reconciler.reconcile(fixture.id).await.expect("first pass");
    fixture.beat(1).await;
    fixture.platform.stall.set(true);
    let result = fixture.reconciler.reconcile(fixture.id).await;
    assert!(matches!(result, Err(Error::SandboxUnresponsive(_))), "{result:?}");

    ControlPlane::new(fixture.store.clone(), Rc::new(NotificationCounter::default()))
        .delete("worker")
        .await
        .expect("delete request");
    let sandbox = sandbox_name(&fixture.record().await);
    fixture.reconciler.reconcile(fixture.id).await.expect("release");

    assert!(matches!(fixture.store.get(fixture.id).await, Err(Error::NotFound)));
    let retained = fixture.backend.find(&sandbox).await.expect("retained sandbox");
    assert_eq!(retained.state, sandbox::SandboxState::Stopped);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn waiting_until_ready_ends_once_the_guest_is_recorded_unresponsive() {
    let changes = Changes::new();
    let fixture = stalling(changes.clone()).await;
    let (controller, wakeup) = Controller::new(
        fixture.store.clone(),
        fixture.reconciler.clone(),
        NO_BACKGROUND_PASSES,
        Rc::new(|_, _| {}),
    );
    let task = tokio::task::spawn_local(controller.run());
    let convergence = Convergence::new(wakeup, fixture.store.clone(), changes);
    convergence
        .converge("worker", WaitPolicy::UntilConverged)
        .await
        .expect("the healthy agent should become Ready");
    fixture.beat(1).await;
    fixture.platform.stall.set(true);

    let started = tokio::time::Instant::now();
    let result = convergence.converge("worker", WaitPolicy::UntilConverged).await;

    assert!(matches!(result, Err(Error::SandboxUnresponsive(_))), "{result:?}");
    let waited = started.elapsed();
    assert!(
        waited >= UNRESPONSIVE_AFTER && waited < UNRESPONSIVE_AFTER + Duration::from_secs(3),
        "the wait ends with the pass that finds the stall, took {waited:?}"
    );
    task.abort();
}

async fn assert_stopped(store: &memory::InMemoryAgentStore, backend: &sandbox_memory::Provider, id: AgentId) {
    let record = store.get(id).await.expect("stored agent");
    let status = &record.agent.status;
    assert!(status.is_stopped(), "{status:?}");
    assert_eq!(status.observed_generation, record.agent.metadata.generation);
    assert_eq!(status.failure, None, "a stop is not a failure");
    let ready = condition(status, agent::Condition::READY);
    assert_eq!(ready.status, ConditionStatus::False);
    assert_eq!(
        condition(status, agent::Condition::SANDBOX_READY).reason,
        agent::Condition::REASON_STOPPED
    );
    assert!(
        status
            .conditions
            .iter()
            .all(|condition| condition.kind != agent::Condition::SANDBOX_RESPONSIVE),
        "a stopped sandbox has no guest to be responsive or not: {status:?}"
    );
    let sandbox = backend.find(&sandbox_name(&record)).await.expect("kept sandbox");
    assert_eq!(sandbox.state, sandbox::SandboxState::Stopped);
}

#[tokio::test(flavor = "local")]
async fn a_stopped_agent_keeps_its_sandbox_stopped_across_passes_and_reapplies() {
    let fixture = fixture();
    fixture
        .control_plane
        .apply(apply_request("worker"))
        .await
        .expect("apply");
    reconcile(&fixture, "worker").await;
    let ready = stored(&fixture, "worker").await;
    let sandbox = ready.agent.status.sandbox.clone().expect("materialized sandbox");

    let stopping = fixture
        .control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    assert_eq!(stopping.metadata.generation, ready.agent.metadata.generation + 1);
    assert_eq!(stopping.spec.run_state, Some(agent::RunState::Stopped));
    reconcile(&fixture, "worker").await;
    assert_stopped(&fixture.store, &fixture.backend, ready.id).await;
    let stopped = stored(&fixture, "worker").await;
    assert_eq!(
        stopped.agent.status.sandbox,
        Some(sandbox),
        "the sandbox keeps its identity"
    );

    // A periodic pass and a repeated stop change nothing.
    reconcile(&fixture, "worker").await;
    let again = fixture
        .control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("repeated stop");
    assert_eq!(again.metadata.generation, stopped.agent.metadata.generation);
    assert_stopped(&fixture.store, &fixture.backend, ready.id).await;

    // Applying a manifest that does not set a run state keeps the agent stopped.
    let reapplied = fixture
        .control_plane
        .apply(apply_request("worker"))
        .await
        .expect("re-apply");
    assert_eq!(reapplied.metadata.generation, stopped.agent.metadata.generation);
    assert!(reapplied.spec.is_stopped());
    let mut changed = apply_request("worker");
    changed.agent.spec.harnesses[0].version = Some("2.1.240".into());
    let changed = fixture.control_plane.apply(changed).await.expect("changed apply");
    assert!(changed.spec.is_stopped(), "a changed manifest keeps the run state too");
    reconcile(&fixture, "worker").await;
    assert_stopped(&fixture.store, &fixture.backend, ready.id).await;
    assert_eq!(fixture.backend.count(), 1);

    // A manifest that sets the run state changes it, like `agentctl start` does.
    let mut running = apply_request("worker");
    running.agent.spec.harnesses[0].version = Some("2.1.240".into());
    running.agent.spec.run_state = Some(agent::RunState::Running);
    let started = fixture.control_plane.apply(running).await.expect("apply Running");
    assert_eq!(started.spec.run_state, None, "Running is stored as omitted");
    reconcile(&fixture, "worker").await;
    assert!(stored(&fixture, "worker").await.agent.status.is_ready());
}

#[tokio::test(flavor = "local")]
async fn an_immediate_stop_kills_the_sandbox_once_and_later_stops_shut_down() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let backend = Rc::new(sandbox_memory::Provider::new());
    let memory = MemoryProvider::new(backend.clone());
    let kills = memory.kills.clone();
    let provider: Rc<dyn Provider> = Rc::new(memory);
    let immediate_stops = agent::control_plane::ImmediateStops::default();
    let reconciler = reconciler(store.clone(), provider).with_immediate_stops(immediate_stops.clone());
    let control_plane =
        ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default())).with_immediate_stops(immediate_stops);
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("Agent").id;
    reconciler.reconcile(id).await.expect("materialize");

    let stopping = control_plane.stop_now("worker").await.expect("stop now");
    assert!(
        stopping.spec.is_stopped(),
        "recorded like any stop, so it stays stopped"
    );
    reconciler.reconcile(id).await.expect("stop");
    assert_eq!(kills.get(), 1);
    assert_stopped(&store, &backend, id).await;

    control_plane
        .set_run_state("worker", agent::RunState::Running)
        .await
        .expect("start");
    reconciler.reconcile(id).await.expect("start");
    control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    reconciler.reconcile(id).await.expect("stop");
    assert_eq!(
        kills.get(),
        1,
        "the request was used up, so this stop shuts the guest down"
    );
    assert_stopped(&store, &backend, id).await;
}

/// A Control Plane and reconciler sharing immediate stops over one materialized agent `worker`,
/// with the test provider's kill counter and hanging switch.
async fn immediate_stop_fixture() -> (
    ControlPlane,
    Rc<Reconciler>,
    Rc<memory::InMemoryAgentStore>,
    Rc<sandbox_memory::Provider>,
    AgentId,
    Rc<Cell<usize>>,
    Rc<Cell<bool>>,
    Rc<Cell<usize>>,
) {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let backend = Rc::new(sandbox_memory::Provider::new());
    let memory = MemoryProvider::new(backend.clone());
    let (kills, hanging, failing) = (
        memory.kills.clone(),
        memory.hanging_stops.clone(),
        memory.failing_stops.clone(),
    );
    let provider: Rc<dyn Provider> = Rc::new(memory);
    let immediate_stops = agent::control_plane::ImmediateStops::default();
    let reconciler = Rc::new(reconciler(store.clone(), provider).with_immediate_stops(immediate_stops.clone()));
    let control_plane =
        ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default())).with_immediate_stops(immediate_stops);
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("Agent").id;
    reconciler.reconcile(id).await.expect("materialize");
    (control_plane, reconciler, store, backend, id, kills, hanging, failing)
}

#[tokio::test(flavor = "local")]
async fn an_immediate_stop_abandons_a_setup_under_way() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let immediate_stops = agent::control_plane::ImmediateStops::default();
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()))
        .with_immediate_stops(immediate_stops.clone());
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("Agent").id;
    let started = Rc::new(Notify::new());
    let memory = MemoryProvider::new(Rc::new(sandbox_memory::Provider::new())).with_blocking(Blocking {
        agent: id,
        calls: Rc::new(Cell::new(0)),
        started: started.clone(),
        release: Rc::new(Notify::new()),
    });
    let kills = memory.kills.clone();
    let provider: Rc<dyn Provider> = Rc::new(memory);
    let reconciler = Rc::new(reconciler(store.clone(), provider).with_immediate_stops(immediate_stops));
    let setup = tokio::task::spawn_local({
        let reconciler = reconciler.clone();
        async move { reconciler.reconcile(id).await }
    });
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .expect("setup starts and never finishes on its own");

    control_plane.stop_now("worker").await.expect("stop now");
    tokio::time::timeout(Duration::from_secs(5), setup)
        .await
        .expect("the kill abandons the setup under way")
        .expect("task")
        .expect("the abandoned pass");
    reconciler.reconcile(id).await.expect("the next pass stops the agent");
    assert_eq!(kills.get(), 1, "the next pass kills rather than stops");
    let status = store.get(id).await.expect("stored agent").agent.status;
    assert!(status.is_stopped(), "{status:?}");
}

#[tokio::test(flavor = "local")]
async fn a_delete_after_an_immediate_stop_kills_and_leaves_no_request() {
    let (control_plane, reconciler, store, _, id, kills, _, _) = immediate_stop_fixture().await;
    control_plane.stop_now("worker").await.expect("stop now");
    control_plane.delete("worker").await.expect("delete");
    reconciler.reconcile(id).await.expect("release");
    assert_eq!(kills.get(), 1, "the kill asked for first still kills");
    assert!(matches!(store.get(id).await, Err(Error::NotFound)), "the agent is gone");
}

#[tokio::test(flavor = "local")]
async fn an_immediate_stop_cuts_short_a_graceful_stop_under_way() {
    let (control_plane, reconciler, store, backend, id, kills, hanging, _) = immediate_stop_fixture().await;
    hanging.set(true);
    control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    let graceful = tokio::task::spawn_local({
        let reconciler = reconciler.clone();
        async move { reconciler.reconcile(id).await }
    });
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(!graceful.is_finished(), "the guest ignores the shutdown");
    assert_eq!(kills.get(), 0);

    control_plane.stop_now("worker").await.expect("stop now");
    tokio::time::timeout(std::time::Duration::from_secs(5), graceful)
        .await
        .expect("the kill ends the stop under way")
        .expect("task")
        .expect("stop");
    assert_eq!(kills.get(), 1);
    assert_stopped(&store, &backend, id).await;
}

#[tokio::test(flavor = "local")]
async fn a_failed_immediate_stop_is_retried_as_one() {
    let (control_plane, reconciler, store, backend, id, kills, _, failing) = immediate_stop_fixture().await;
    failing.set(1);
    control_plane.stop_now("worker").await.expect("stop now");
    reconciler
        .reconcile(id)
        .await
        .expect_err("the runtime cannot be reached");
    assert_eq!(kills.get(), 1);
    reconciler.reconcile(id).await.expect("retry");
    assert_eq!(kills.get(), 2, "the retry kills too");
    assert_stopped(&store, &backend, id).await;
}

#[tokio::test(flavor = "local")]
async fn a_start_before_an_immediate_stop_was_carried_out_leaves_later_stops_graceful() {
    let (control_plane, reconciler, store, backend, id, kills, _, _) = immediate_stop_fixture().await;
    control_plane.stop_now("worker").await.expect("stop now");
    control_plane
        .set_run_state("worker", agent::RunState::Running)
        .await
        .expect("start");
    reconciler.reconcile(id).await.expect("running");
    control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    reconciler.reconcile(id).await.expect("stop");
    assert_eq!(kills.get(), 0, "the overtaken request is forgotten");
    assert_stopped(&store, &backend, id).await;
}

/// Records, each time an agent's sessions are settled, whether the agent was recorded stopped with
/// its sandbox stopped.
struct StopSettlements {
    store: Rc<memory::InMemoryAgentStore>,
    backend: Rc<sandbox_memory::Provider>,
    settled: RefCell<Vec<bool>>,
}

impl agent::control_plane::SessionNotifier for StopSettlements {
    fn notify(&self, _id: AgentId) {}

    fn settle(&self, id: AgentId) -> LocalFuture<'_, ()> {
        Box::pin(async move {
            let record = self.store.get(id).await.expect("stored agent");
            let sandbox = self.backend.find(&sandbox_name(&record)).await.expect("kept sandbox");
            self.settled
                .borrow_mut()
                .push(record.agent.status.is_stopped() && sandbox.state == sandbox::SandboxState::Stopped);
        })
    }
}

#[tokio::test(flavor = "local")]
async fn a_restart_stops_the_sandbox_and_starts_it_on_the_same_disk_in_one_pass() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let backend = Rc::new(sandbox_memory::Provider::new());
    let memory = MemoryProvider::new(backend.clone());
    let stops = memory.stops.clone();
    let sessions = Rc::new(StopSettlements {
        store: store.clone(),
        backend: backend.clone(),
        settled: RefCell::new(Vec::new()),
    });
    let reconciler = reconciler(store.clone(), Rc::new(memory)).with_session_notifier(sessions.clone());
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    let mut request = apply_request("worker");
    request.agent.metadata.restart_timestamp = Some(time::OffsetDateTime::UNIX_EPOCH);
    let applied = control_plane.apply(request).await.expect("apply");
    assert_eq!(
        applied.metadata.restart_timestamp, None,
        "only agentd asks for a restart"
    );
    let id = store.get_by_name("worker").await.expect("Agent").id;
    reconciler.reconcile(id).await.expect("materialize");
    let ready = store.get(id).await.expect("stored agent");

    let restarting = control_plane.restart("worker", false).await.expect("restart");
    assert_eq!(restarting.metadata.generation, ready.agent.metadata.generation + 1);
    assert!(restarting.restart_pending());
    reconciler.reconcile(id).await.expect("restart");
    let restarted = store.get(id).await.expect("stored agent");
    let status = &restarted.agent.status;
    assert!(status.is_ready(), "{status:?}");
    assert_eq!(status.observed_generation, restarted.agent.metadata.generation);
    assert!(!restarted.agent.restart_pending());
    assert_eq!(
        status.sandbox, ready.agent.status.sandbox,
        "the sandbox keeps its identity"
    );
    assert_eq!(backend.count(), 1);
    assert_eq!(stops.get(), 1);
    assert_eq!(
        *sessions.settled.borrow(),
        [true],
        "Sessions see the agent stopped before its sandbox starts again"
    );

    // Neither a later pass nor an apply restarts it again.
    reconciler.reconcile(id).await.expect("resync");
    let mut changed = apply_request("worker");
    changed.agent.spec.harnesses[0].version = Some("2.1.240".into());
    let changed = control_plane.apply(changed).await.expect("changed apply");
    assert_eq!(
        changed.metadata.restart_timestamp, restarted.agent.metadata.restart_timestamp,
        "an apply keeps the restart"
    );
    reconciler.reconcile(id).await.expect("apply pass");
    assert_eq!(stops.get(), 1);
    assert!(store.get(id).await.expect("stored agent").agent.status.is_ready());
}

#[tokio::test(flavor = "local")]
async fn a_restart_starts_a_stopped_agent() {
    let fixture = fixture();
    fixture
        .control_plane
        .apply(apply_request("worker"))
        .await
        .expect("apply");
    reconcile(&fixture, "worker").await;
    fixture
        .control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    reconcile(&fixture, "worker").await;
    assert!(stored(&fixture, "worker").await.agent.status.is_stopped());

    let restarting = fixture.control_plane.restart("worker", false).await.expect("restart");
    assert!(!restarting.spec.is_stopped());
    reconcile(&fixture, "worker").await;
    assert!(stored(&fixture, "worker").await.agent.status.is_ready());
}

#[tokio::test(flavor = "local")]
async fn a_start_that_fails_after_a_restart_is_retried_without_stopping_again() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let memory = MemoryProvider::new(Rc::new(sandbox_memory::Provider::new()));
    let stops = memory.stops.clone();
    let platform = Rc::new(StallingPlatform::default());
    let sandboxes = Rc::new(
        Service::new(
            [Rc::new(memory) as Rc<dyn Provider>],
            [platform.clone() as Rc<dyn PlatformAdapter>],
        )
        .expect("Sandbox service"),
    );
    let reconciler = Reconciler::new(store.clone(), sandboxes, ProvisioningState::default());
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("Agent").id;
    reconciler.reconcile(id).await.expect("materialize");

    control_plane.restart("worker", false).await.expect("restart");
    platform.fail.set(true);
    reconciler
        .reconcile(id)
        .await
        .expect_err("setup fails after the restart stopped the sandbox");
    assert!(
        !store.get(id).await.expect("stored agent").agent.restart_pending(),
        "the stop carried the restart out"
    );
    platform.fail.set(false);
    reconciler.reconcile(id).await.expect("retry");
    assert_eq!(stops.get(), 1, "the retry only starts the agent");
    assert!(store.get(id).await.expect("stored agent").agent.status.is_ready());
}

#[tokio::test(flavor = "local")]
async fn a_stop_before_a_restart_was_carried_out_carries_it_out() {
    let (control_plane, reconciler, store, backend, id, _, _, _) = immediate_stop_fixture().await;
    control_plane.restart("worker", false).await.expect("restart");
    control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    reconciler.reconcile(id).await.expect("stop");
    assert_stopped(&store, &backend, id).await;
    assert!(!store.get(id).await.expect("stored agent").agent.restart_pending());
}

#[tokio::test(flavor = "local")]
async fn an_immediate_restart_kills_the_sandbox_and_a_later_one_shuts_it_down() {
    let (control_plane, reconciler, store, _, id, kills, _, _) = immediate_stop_fixture().await;
    control_plane.restart("worker", true).await.expect("restart now");
    reconciler.reconcile(id).await.expect("restart");
    assert_eq!(kills.get(), 1);
    assert!(store.get(id).await.expect("stored agent").agent.status.is_ready());

    control_plane.restart("worker", false).await.expect("restart");
    reconciler.reconcile(id).await.expect("restart");
    assert_eq!(kills.get(), 1, "the request was used up");
    assert!(store.get(id).await.expect("stored agent").agent.status.is_ready());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_restart_makes_an_unresponsive_agent_ready_again() {
    let changes = Changes::new();
    let fixture = stalling(changes.clone()).await;
    let (controller, wakeup) = Controller::new(
        fixture.store.clone(),
        fixture.reconciler.clone(),
        NO_BACKGROUND_PASSES,
        Rc::new(|_, _| {}),
    );
    let task = tokio::task::spawn_local(controller.run());
    let convergence = Convergence::new(wakeup, fixture.store.clone(), changes);
    convergence
        .converge("worker", WaitPolicy::UntilConverged)
        .await
        .expect("the healthy agent should become Ready");
    fixture.beat(1).await;
    fixture.platform.stall.set(true);
    let result = convergence.converge("worker", WaitPolicy::UntilConverged).await;
    assert!(matches!(result, Err(Error::SandboxUnresponsive(_))), "{result:?}");

    // The restart boots a guest that responds again.
    fixture.platform.stall.set(false);
    ControlPlane::new(fixture.store.clone(), Rc::new(NotificationCounter::default()))
        .restart("worker", false)
        .await
        .expect("restart");
    convergence
        .converge("worker", WaitPolicy::UntilConverged)
        .await
        .expect("the wait follows the restart until the agent is Ready");
    assert!(fixture.record().await.agent.status.is_ready());
    task.abort();
}

/// An agent store whose next `get` reads the record and then waits to return it, as a pass does
/// that read the agent just before a request changed it.
struct HeldStore {
    inner: Rc<memory::InMemoryAgentStore>,
    hold: Cell<bool>,
    read: Notify,
    release: Notify,
}

impl AgentStore for HeldStore {
    fn get(&self, id: AgentId) -> LocalFuture<'_, Result<AgentRecord, Error>> {
        Box::pin(async move {
            let record = self.inner.get(id).await;
            if self.hold.replace(false) {
                self.read.notify_one();
                self.release.notified().await;
            }
            record
        })
    }

    fn get_by_name<'a>(&'a self, name: &'a str) -> LocalFuture<'a, Result<AgentRecord, Error>> {
        self.inner.get_by_name(name)
    }

    fn list(&self) -> LocalFuture<'_, Result<Vec<AgentRecord>, Error>> {
        self.inner.list()
    }

    fn put(&self, record: AgentRecord, expected_generation: u64) -> LocalFuture<'_, Result<(), Error>> {
        self.inner.put(record, expected_generation)
    }

    fn update_status(&self, id: AgentId, generation: u64, status: Status) -> LocalFuture<'_, Result<Status, Error>> {
        self.inner.update_status(id, generation, status)
    }

    fn mark_deleting<'a>(&'a self, name: &'a str) -> LocalFuture<'a, Result<AgentRecord, Error>> {
        self.inner.mark_deleting(name)
    }

    fn finalize_deletion(&self, id: AgentId, generation: u64) -> LocalFuture<'_, Result<(), Error>> {
        self.inner.finalize_deletion(id, generation)
    }

    fn set_volume_revisions(
        &self,
        id: AgentId,
        revisions: agent::volumes::VolumePins,
    ) -> LocalFuture<'_, Result<(), Error>> {
        self.inner.set_volume_revisions(id, revisions)
    }
}

#[tokio::test(flavor = "local")]
async fn an_immediate_stop_outlives_a_pass_that_read_the_agent_running_before_it() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let held = Rc::new(HeldStore {
        inner: store.clone(),
        hold: Cell::new(false),
        read: Notify::new(),
        release: Notify::new(),
    });
    let backend = Rc::new(sandbox_memory::Provider::new());
    let memory = MemoryProvider::new(backend.clone());
    let kills = memory.kills.clone();
    let provider: Rc<dyn Provider> = Rc::new(memory);
    let immediate_stops = agent::control_plane::ImmediateStops::default();
    let reconciler = Rc::new(reconciler(held.clone(), provider).with_immediate_stops(immediate_stops.clone()));
    let control_plane =
        ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default())).with_immediate_stops(immediate_stops);
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("Agent").id;
    reconciler.reconcile(id).await.expect("materialize");

    held.hold.set(true);
    let stale = tokio::task::spawn_local({
        let reconciler = reconciler.clone();
        async move { reconciler.reconcile(id).await }
    });
    tokio::time::timeout(Duration::from_secs(1), held.read.notified())
        .await
        .expect("the pass reads the agent running");
    control_plane.stop_now("worker").await.expect("stop now");
    held.release.notify_one();
    // The pass works from a snapshot the stop replaced, so how it ends does not matter.
    let _ = stale.await.expect("task");

    reconciler.reconcile(id).await.expect("stop");
    assert_eq!(kills.get(), 1, "the older snapshot leaves the request to the stop");
    assert_stopped(&store, &backend, id).await;
}

/// A host key store whose loads never finish, as SSH access setup does that hangs on the guest.
struct HangingHostKeys {
    loading: Rc<Notify>,
}

impl agent::ssh::HostKeyStore for HangingHostKeys {
    fn load_host_key(&self, _id: AgentId) -> LocalFuture<'_, Result<Option<zeroize::Zeroizing<Vec<u8>>>, Error>> {
        Box::pin(async move {
            self.loading.notify_one();
            std::future::pending().await
        })
    }

    fn store_host_key(&self, _id: AgentId, _key: zeroize::Zeroizing<Vec<u8>>) -> LocalFuture<'_, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }

    fn delete_host_key(&self, _id: AgentId) -> LocalFuture<'_, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test(flavor = "local")]
async fn an_immediate_stop_abandons_access_setup_under_way() {
    let temporary = TempDirectory::new("immediate-stop-access");
    let home = agent::local::home::ControlPlaneHome::resolve(Some(&temporary.path().join("home"))).expect("home");
    home.prepare().expect("prepare home");
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let memory = MemoryProvider::new(Rc::new(sandbox_memory::Provider::new()));
    let kills = memory.kills.clone();
    let provider: Rc<dyn Provider> = Rc::new(memory);
    let loading = Rc::new(Notify::new());
    let ssh = Rc::new(
        agent::ssh::Access::new(
            &home,
            PathBuf::from("/usr/local/bin/agentctl"),
            Rc::new(HangingHostKeys {
                loading: loading.clone(),
            }),
            store.clone(),
        )
        .with_user_home(None),
    );
    let immediate_stops = agent::control_plane::ImmediateStops::default();
    let reconciler = Rc::new(
        Reconciler::new(store.clone(), sandbox_service(provider), ProvisioningState::default())
            .with_ssh_access(ssh)
            .with_immediate_stops(immediate_stops.clone()),
    );
    let control_plane =
        ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default())).with_immediate_stops(immediate_stops);
    let mut request = apply_request("worker");
    request.agent.spec.access = vec![agent::AccessSpec::Ssh {}];
    control_plane.apply(request).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("Agent").id;
    let setup = tokio::task::spawn_local({
        let reconciler = reconciler.clone();
        async move { reconciler.reconcile(id).await }
    });
    tokio::time::timeout(Duration::from_secs(1), loading.notified())
        .await
        .expect("SSH access setup starts and never finishes on its own");

    control_plane.stop_now("worker").await.expect("stop now");
    tokio::time::timeout(Duration::from_secs(5), setup)
        .await
        .expect("the kill abandons the access setup under way")
        .expect("task")
        .expect("the abandoned pass");
    reconciler.reconcile(id).await.expect("the next pass stops the agent");
    assert_eq!(kills.get(), 1, "the next pass kills rather than stops");
    let status = store.get(id).await.expect("stored agent").agent.status;
    assert!(status.is_stopped(), "{status:?}");
}

#[tokio::test(flavor = "local")]
async fn a_start_boots_the_same_sandbox_and_wakes_sessions() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider: Rc<dyn Provider> = Rc::new(MemoryProvider::new(backend.clone()));
    let notifications = Rc::new(SessionNotificationCounter::default());
    let reconciler = reconciler(store.clone(), provider).with_session_notifier(notifications.clone());
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("Agent").id;
    reconciler.reconcile(id).await.expect("materialize");
    let sandbox = store.get(id).await.expect("Agent").agent.status.sandbox;

    control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    reconciler.reconcile(id).await.expect("stop pass");
    assert_stopped(&store, &backend, id).await;
    let after_stop = notifications.0.get();
    assert!(after_stop > 1, "Sessions are told their agent is no longer Ready");

    control_plane
        .set_run_state("worker", agent::RunState::Running)
        .await
        .expect("start");
    reconciler.reconcile(id).await.expect("start pass");
    let record = store.get(id).await.expect("Agent");
    assert!(record.agent.status.is_ready());
    assert_eq!(record.agent.status.sandbox, sandbox, "the same sandbox starts again");
    let running = backend.find(&sandbox_name(&record)).await.expect("Sandbox");
    assert_eq!(running.state, sandbox::SandboxState::Running);
    assert!(notifications.0.get() > after_stop, "Sessions wake");
    assert_eq!(backend.count(), 1);
}

#[tokio::test(flavor = "local")]
async fn a_new_agent_applied_stopped_materializes_only_once_started() {
    let fixture = fixture();
    let mut request = apply_request("worker");
    request.agent.spec.run_state = Some(agent::RunState::Stopped);
    fixture.control_plane.apply(request).await.expect("apply");
    reconcile(&fixture, "worker").await;
    let record = stored(&fixture, "worker").await;
    assert!(record.agent.status.is_stopped());
    assert_eq!(record.agent.status.sandbox, None);
    assert_eq!(fixture.backend.count(), 0);

    fixture
        .control_plane
        .set_run_state("worker", agent::RunState::Running)
        .await
        .expect("start");
    reconcile(&fixture, "worker").await;
    assert!(stored(&fixture, "worker").await.agent.status.is_ready());
    assert_eq!(fixture.backend.count(), 1);
}

#[tokio::test(flavor = "local")]
async fn a_restarted_daemon_keeps_a_stopped_agent_stopped_and_starts_a_running_one() {
    let fixture = fixture();
    for name in ["stopped", "running"] {
        fixture.control_plane.apply(apply_request(name)).await.expect("apply");
        reconcile(&fixture, name).await;
    }
    fixture
        .control_plane
        .set_run_state("stopped", agent::RunState::Stopped)
        .await
        .expect("stop");
    reconcile(&fixture, "stopped").await;
    // The host went down: every VM is gone, and a new daemon reconciles the stored agents.
    let running = stored(&fixture, "running").await;
    fixture
        .backend
        .stop(
            running
                .agent
                .status
                .sandbox
                .as_ref()
                .and_then(agent::sandbox::Assignment::id)
                .expect("Sandbox"),
        )
        .await
        .expect("VM gone");
    let restarted = reconciler(
        fixture.store.clone(),
        Rc::new(MemoryProvider::new(fixture.backend.clone())),
    );
    for name in ["stopped", "running"] {
        restarted
            .reconcile(stored(&fixture, name).await.id)
            .await
            .expect("pass");
    }

    assert_stopped(&fixture.store, &fixture.backend, stored(&fixture, "stopped").await.id).await;
    let sandbox = fixture.backend.find(&sandbox_name(&running)).await.expect("Sandbox");
    assert_eq!(sandbox.state, sandbox::SandboxState::Running);
}

#[tokio::test(flavor = "local")]
async fn a_stopped_agent_can_be_deleted() {
    let fixture = fixture();
    fixture
        .control_plane
        .apply(apply_request("worker"))
        .await
        .expect("apply");
    reconcile(&fixture, "worker").await;
    fixture
        .control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    reconcile(&fixture, "worker").await;
    let record = stored(&fixture, "worker").await;

    fixture.control_plane.delete("worker").await.expect("delete");
    fixture.reconciler.reconcile(record.id).await.expect("release");

    assert!(matches!(fixture.store.get(record.id).await, Err(Error::NotFound)));
    // The test manifest retains its sandbox on release.
    let retained = fixture
        .backend
        .find(&sandbox_name(&record))
        .await
        .expect("retained sandbox");
    assert_eq!(retained.state, sandbox::SandboxState::Stopped);
    let error = fixture
        .control_plane
        .set_run_state("worker", agent::RunState::Running)
        .await
        .expect_err("a deleted agent cannot start");
    assert!(matches!(error, Error::NotFound));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn an_agent_with_a_stalled_guest_can_be_stopped_and_started() {
    let fixture = stalling(Changes::new()).await;
    fixture.reconciler.reconcile(fixture.id).await.expect("first pass");
    fixture.beat(1).await;
    fixture.platform.stall.set(true);
    let result = fixture.reconciler.reconcile(fixture.id).await;
    assert!(matches!(result, Err(Error::SandboxUnresponsive(_))), "{result:?}");

    let control_plane = ControlPlane::new(fixture.store.clone(), Rc::new(NotificationCounter::default()));
    control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    let setups = fixture.platform.setups.get();
    fixture
        .reconciler
        .reconcile(fixture.id)
        .await
        .expect("a stop needs no guest");
    assert_eq!(
        fixture.platform.setups.get(),
        setups,
        "the stop does not reach into the guest"
    );
    assert_stopped(&fixture.store, &fixture.backend, fixture.id).await;

    // The started guest beats from a new sequence, and the stall before the stop is forgotten.
    fixture.platform.stall.set(false);
    control_plane
        .set_run_state("worker", agent::RunState::Running)
        .await
        .expect("start");
    fixture.reconciler.reconcile(fixture.id).await.expect("start pass");
    let status = fixture.record().await.agent.status;
    assert!(status.is_ready(), "{status:?}");
    assert!(status.unresponsive().is_none());
}

#[tokio::test(flavor = "local")]
async fn commands_on_a_stopped_agent_fail_at_once_and_a_wait_ends_when_it_stops() {
    let ended = Rc::new(Cell::new(false));
    let fixture = waiting(
        [PlannedFailure::Outage {
            message: "runtime is down".into(),
            ended: ended.clone(),
        }],
        BACKGROUND_RETRIES,
    )
    .await;
    let control_plane = ControlPlane::new(fixture.store.clone(), Rc::new(fixture.wakeup.clone()));

    // A wait through an outage ends once the agent is stopped.
    let waited = tokio::task::spawn_local({
        let execution = fixture.execution.clone();
        async move { execution.ensure("worker", WaitPolicy::UntilConverged).await }
    });
    tokio::time::sleep(BACKGROUND_RETRIES * 3).await;
    control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    let error = tokio::time::timeout(Duration::from_secs(1), waited)
        .await
        .expect("the wait ends with the stop")
        .expect("the wait does not panic")
        .expect_err("a stopped agent never becomes Ready");
    assert!(matches!(&error, Error::Stopped(name) if name == "worker"), "{error:?}");
    assert_eq!(
        error.to_string(),
        "Agent \"worker\" is stopped; run `agentctl start agent/worker`"
    );

    // Later commands are refused before anything is woken or waited for.
    ended.set(true);
    for wait in [WaitPolicy::FirstPass, WaitPolicy::UntilConverged] {
        let error = tokio::time::timeout(Duration::from_millis(100), fixture.execution.ensure("worker", wait))
            .await
            .expect("refused without waiting")
            .expect_err("a stopped agent runs nothing");
        assert!(matches!(error, Error::Stopped(_)), "{error:?}");
    }
    fixture.task.abort();
}

#[tokio::test(flavor = "local")]
async fn a_stop_recorded_while_an_execution_waits_refuses_it() {
    let changes = Changes::new();
    let store = Rc::new(memory::InMemoryAgentStore::with_changes(changes.clone()));
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("Agent").id;
    let started = Rc::new(Notify::new());
    let release = Rc::new(Notify::new());
    let provider: Rc<dyn Provider> = Rc::new(
        MemoryProvider::new(Rc::new(sandbox_memory::Provider::new())).with_blocking(Blocking {
            agent: id,
            calls: Rc::new(Cell::new(0)),
            started: started.clone(),
            release: release.clone(),
        }),
    );
    let (controller, wakeup) = Controller::new(
        store.clone(),
        Rc::new(reconciler(store.clone(), provider.clone())),
        NO_BACKGROUND_PASSES,
        Rc::new(|_, _| {}),
    );
    let task = tokio::task::spawn_local(controller.run());
    started.notified().await;

    // The wait is admitted while the agent runs, and its pass is the one after the stop.
    let execution = Rc::new(ExecutionService::new(
        store.clone(),
        Convergence::new(wakeup, store.clone(), changes),
        sandbox_service(provider),
    ));
    let waited = tokio::task::spawn_local(async move { execution.ensure("worker", WaitPolicy::FirstPass).await });
    tokio::task::yield_now().await;
    control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    release.notify_one();

    let result = tokio::time::timeout(Duration::from_secs(1), waited)
        .await
        .expect("the wait ends with the stop pass")
        .expect("the wait does not panic");
    assert!(matches!(result, Err(Error::Stopped(_))), "{result:?}");
    task.abort();
}

#[tokio::test(flavor = "local")]
async fn converging_the_run_state_waits_for_a_stop_and_for_a_start() {
    let fixture = waiting([], NO_BACKGROUND_PASSES).await;
    let convergence = Convergence::new(fixture.wakeup.clone(), fixture.store.clone(), Changes::new());
    let control_plane = ControlPlane::new(fixture.store.clone(), Rc::new(fixture.wakeup.clone()));
    let converged = tokio::time::timeout(
        Duration::from_secs(1),
        convergence.converge("worker", WaitPolicy::UntilConverged),
    )
    .await
    .expect("a new agent converges")
    .expect("Ready");
    assert!(converged.agent.status.is_ready());

    control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    let converged = tokio::time::timeout(
        Duration::from_secs(1),
        convergence.converge("worker", WaitPolicy::UntilConverged),
    )
    .await
    .expect("a stop converges")
    .expect("stopped");
    assert!(converged.agent.spec.is_stopped() && converged.agent.status.is_stopped());
    assert_eq!(
        converged.agent.status.observed_generation,
        converged.agent.metadata.generation
    );

    control_plane
        .set_run_state("worker", agent::RunState::Running)
        .await
        .expect("start");
    let converged = tokio::time::timeout(
        Duration::from_secs(1),
        convergence.converge("worker", WaitPolicy::UntilConverged),
    )
    .await
    .expect("a start converges")
    .expect("Ready");
    assert!(converged.agent.status.is_ready() && !converged.agent.spec.is_stopped());

    let error = convergence
        .converge("missing", WaitPolicy::UntilConverged)
        .await
        .expect_err("missing agent");
    assert!(matches!(error, Error::NotFound), "{error:?}");
    fixture.task.abort();
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn converging_a_stopped_agent_is_not_ended_by_the_stall_it_was_stopped_for() {
    let changes = Changes::new();
    let fixture = stalling(changes.clone()).await;
    let (controller, wakeup) = Controller::new(
        fixture.store.clone(),
        fixture.reconciler.clone(),
        NO_BACKGROUND_PASSES,
        Rc::new(|_, _| {}),
    );
    let task = tokio::task::spawn_local(controller.run());
    let convergence = Convergence::new(wakeup, fixture.store.clone(), changes);
    convergence
        .converge("worker", WaitPolicy::UntilConverged)
        .await
        .expect("Ready");
    fixture.beat(1).await;
    fixture.platform.stall.set(true);
    let error = convergence
        .converge("worker", WaitPolicy::UntilConverged)
        .await
        .expect_err("a running agent with a stalled guest cannot converge");
    assert!(matches!(error, Error::SandboxUnresponsive(_)), "{error:?}");

    ControlPlane::new(fixture.store.clone(), Rc::new(NotificationCounter::default()))
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    let stopped = convergence
        .converge("worker", WaitPolicy::UntilConverged)
        .await
        .expect("the stop converges");
    assert!(stopped.agent.status.is_stopped());
    task.abort();
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn stopping_an_agent_with_a_stalled_guest_tells_its_sessions() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider: Rc<dyn Provider> = Rc::new(MemoryProvider::new(backend.clone()));
    let platform = Rc::new(StallingPlatform::default());
    let sandboxes =
        Rc::new(Service::new([provider], [platform.clone() as Rc<dyn PlatformAdapter>]).expect("Sandbox service"));
    let notifications = Rc::new(SessionNotificationCounter::default());
    let reconciler = Reconciler::new(store.clone(), sandboxes, ProvisioningState::default())
        .with_session_notifier(notifications.clone());
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("Agent").id;
    reconciler.reconcile(id).await.expect("first pass");
    let sandbox = store
        .get(id)
        .await
        .expect("Agent")
        .agent
        .status
        .sandbox
        .and_then(|assignment| assignment.id().cloned())
        .expect("materialized sandbox");
    backend
        .set_guest_heartbeat(&sandbox, Some(GuestHeartbeat::new(1)))
        .expect("heartbeat should be set");
    platform.stall.set(true);
    let result = reconciler.reconcile(id).await;
    assert!(matches!(result, Err(Error::SandboxUnresponsive(_))), "{result:?}");
    // Not Ready already, so only the stop itself can tell the held sessions.
    let before = notifications.0.get();

    control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    reconciler.reconcile(id).await.expect("stop pass");
    assert!(
        notifications.0.get() > before,
        "Sessions held by the stalled guest must learn the agent stopped, so they go Idle"
    );
}

#[tokio::test(flavor = "local")]
async fn a_failed_stop_reads_as_stopping_and_converges_once_a_retry_stops_it() {
    let changes = Changes::new();
    let store = Rc::new(memory::InMemoryAgentStore::with_changes(changes.clone()));
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider = MemoryProvider::new(backend.clone());
    let failing_stops = provider.failing_stops.clone();
    let reconciler = Rc::new(reconciler(store.clone(), Rc::new(provider)));
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let id = store.get_by_name("worker").await.expect("Agent").id;
    reconciler.reconcile(id).await.expect("Ready");

    failing_stops.set(1);
    control_plane
        .set_run_state("worker", agent::RunState::Stopped)
        .await
        .expect("stop");
    reconciler.reconcile(id).await.expect_err("the stop fails");
    let record = store.get(id).await.expect("Agent");
    let ready = condition(&record.agent.status, agent::Condition::READY);
    assert_eq!(ready.reason, agent::Condition::REASON_STOPPING);
    assert!(ready.message.contains("runtime unreachable"), "{ready:?}");
    assert_eq!(
        record.agent.status.failure,
        Some(FailureKind::Transient),
        "a failed stop is retried"
    );
    let sandbox = backend.find(&sandbox_name(&record)).await.expect("Sandbox");
    assert_eq!(sandbox.state, sandbox::SandboxState::Running, "nothing stopped yet");

    // The background controller retries, and a wait for the stop ends with it.
    let (controller, wakeup) = Controller::new(store.clone(), reconciler, BACKGROUND_RETRIES, Rc::new(|_, _| {}));
    let task = tokio::task::spawn_local(controller.run());
    failing_stops.set(1);
    let converged = tokio::time::timeout(
        Duration::from_secs(1),
        Convergence::new(wakeup, store.clone(), changes).converge("worker", WaitPolicy::UntilConverged),
    )
    .await
    .expect("a retried stop converges")
    .expect("stopped");
    assert!(converged.agent.status.is_stopped());
    assert_eq!(failing_stops.get(), 0, "the wait went through a failed retry");
    assert_stopped(&store, &backend, id).await;
    task.abort();
}

/// Deletes the agent `worker` while its sessions settle, as a delete during a restart's stop does.
struct DeleteAtSettlement {
    store: Rc<memory::InMemoryAgentStore>,
}

impl agent::control_plane::SessionNotifier for DeleteAtSettlement {
    fn notify(&self, _id: AgentId) {}
    fn settle(&self, _id: AgentId) -> LocalFuture<'_, ()> {
        Box::pin(async move {
            self.store.mark_deleting("worker").await.expect("delete during restart");
        })
    }
}

#[tokio::test(flavor = "local")]
async fn a_delete_while_a_restart_stops_the_agent_keeps_it_from_booting_again() {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider = Rc::new(MemoryProvider::new(backend.clone()));
    let reconciler =
        reconciler(store.clone(), provider).with_session_notifier(Rc::new(DeleteAtSettlement { store: store.clone() }));
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let record = store.get_by_name("worker").await.expect("Agent");
    reconciler.reconcile(record.id).await.expect("initial boot");
    control_plane.restart("worker", false).await.expect("restart");
    reconciler.reconcile(record.id).await.expect("the restart's pass");
    let sandbox = backend.find(&sandbox_name(&record)).await.expect("Sandbox");
    assert_eq!(
        sandbox.state,
        sandbox::SandboxState::Stopped,
        "the pass the delete woke releases it instead"
    );
}

/// An agent store that deletes the agent `worker`, once armed, just before the restart's Starting
/// status is written, as a delete can between a pass's reads and its writes.
struct DeleteBeforeStarting {
    inner: Rc<memory::InMemoryAgentStore>,
    armed: Cell<bool>,
}

impl AgentStore for DeleteBeforeStarting {
    fn get(&self, id: AgentId) -> LocalFuture<'_, Result<AgentRecord, Error>> {
        self.inner.get(id)
    }
    fn get_by_name<'a>(&'a self, name: &'a str) -> LocalFuture<'a, Result<AgentRecord, Error>> {
        self.inner.get_by_name(name)
    }
    fn list(&self) -> LocalFuture<'_, Result<Vec<AgentRecord>, Error>> {
        self.inner.list()
    }
    fn put(&self, record: AgentRecord, generation: u64) -> LocalFuture<'_, Result<(), Error>> {
        self.inner.put(record, generation)
    }
    fn update_status(&self, id: AgentId, generation: u64, status: Status) -> LocalFuture<'_, Result<Status, Error>> {
        Box::pin(async move {
            if status
                .conditions
                .iter()
                .any(|condition| condition.reason == Condition::REASON_STARTING)
                && self.armed.replace(false)
            {
                self.inner.mark_deleting("worker").await.expect("concurrent delete");
            }
            self.inner.update_status(id, generation, status).await
        })
    }
    fn mark_deleting<'a>(&'a self, name: &'a str) -> LocalFuture<'a, Result<AgentRecord, Error>> {
        self.inner.mark_deleting(name)
    }
    fn finalize_deletion(&self, id: AgentId, generation: u64) -> LocalFuture<'_, Result<(), Error>> {
        self.inner.finalize_deletion(id, generation)
    }

    fn set_volume_revisions(
        &self,
        id: AgentId,
        revisions: agent::volumes::VolumePins,
    ) -> LocalFuture<'_, Result<(), Error>> {
        self.inner.set_volume_revisions(id, revisions)
    }
}

#[tokio::test(flavor = "local")]
async fn a_delete_just_before_a_restart_starts_the_agent_keeps_it_from_booting_again() {
    let store = Rc::new(DeleteBeforeStarting {
        inner: Rc::new(memory::InMemoryAgentStore::new()),
        armed: Cell::new(false),
    });
    let backend = Rc::new(sandbox_memory::Provider::new());
    let provider = Rc::new(MemoryProvider::new(backend.clone()));
    let reconciler = reconciler(store.clone(), provider);
    let control_plane = ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default()));
    control_plane.apply(apply_request("worker")).await.expect("apply");
    let record = store.get_by_name("worker").await.expect("Agent");
    reconciler.reconcile(record.id).await.expect("initial boot");
    control_plane.restart("worker", false).await.expect("restart");
    store.armed.set(true);
    reconciler.reconcile(record.id).await.expect("restart pass");
    assert!(
        store
            .get(record.id)
            .await
            .expect("Agent")
            .agent
            .metadata
            .deletion_timestamp
            .is_some()
    );
    assert_eq!(
        backend.find(&sandbox_name(&record)).await.expect("Sandbox").state,
        sandbox::SandboxState::Stopped,
        "the Starting write fails, so the pass the delete woke releases it instead"
    );
}

fn with_direct_root(mut request: agent::control_plane::ApplyRequest) -> agent::control_plane::ApplyRequest {
    request.agent.spec.sandbox.resources.root_filesystem =
        RootFilesystem::direct("4Gi".parse().expect("test root filesystem"));
    request
}

fn is_trim(spec: &sandbox::execution::ExecutionSpec) -> bool {
    *spec
        == sandbox::execution::ExecutionSpec::command(
            SandboxPath::new("/bin/sh"),
            ["-c".to_owned(), agent::sandbox::TRIM_SCRIPT.to_owned()],
        )
}

fn trims(backend: &sandbox_memory::Provider) -> usize {
    backend.execution_specs().iter().filter(|spec| is_trim(spec)).count()
}

/// A store and sandboxes with a trimmer running over them.
fn trimming() -> (Fixture, tokio::task::JoinHandle<()>) {
    let store = Rc::new(memory::InMemoryAgentStore::new());
    let backend = Rc::new(sandbox_memory::Provider::new());
    let sandboxes = sandbox_service(Rc::new(MemoryProvider::new(backend.clone())));
    let fixture = Fixture {
        control_plane: ControlPlane::new(store.clone(), Rc::new(NotificationCounter::default())),
        reconciler: Reconciler::new(store.clone(), sandboxes.clone(), ProvisioningState::default()),
        store: store.clone(),
        backend,
    };
    let trimmer = tokio::task::spawn_local(agent::sandbox::Trimmer::new(store, sandboxes).run());
    (fixture, trimmer)
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_running_agent_with_a_direct_root_has_it_trimmed_periodically() {
    let (fixture, trimmer) = trimming();
    for name in ["running", "stopped"] {
        fixture
            .control_plane
            .apply(with_direct_root(apply_request(name)))
            .await
            .expect("apply");
        reconcile(&fixture, name).await;
    }
    fixture
        .control_plane
        .apply(apply_request("layered"))
        .await
        .expect("apply");
    reconcile(&fixture, "layered").await;
    fixture
        .control_plane
        .set_run_state("stopped", agent::RunState::Stopped)
        .await
        .expect("stop");
    reconcile(&fixture, "stopped").await;

    tokio::time::sleep(agent::sandbox::TRIM_INTERVAL.saturating_sub(Duration::from_secs(1))).await;
    assert_eq!(trims(&fixture.backend), 0, "nothing is trimmed before the interval");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        trims(&fixture.backend),
        1,
        "only the running agent with a direct root is trimmed"
    );
    tokio::time::sleep(agent::sandbox::TRIM_INTERVAL).await;
    assert_eq!(trims(&fixture.backend), 2, "and again after each interval");
    trimmer.abort();
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_guest_without_discard_is_not_trimmed_again() {
    let (fixture, trimmer) = trimming();
    fixture
        .control_plane
        .apply(with_direct_root(apply_request("worker")))
        .await
        .expect("apply");
    reconcile(&fixture, "worker").await;
    fixture.backend.queue_execution_events_matching(
        is_trim,
        vec![
            sandbox::execution::ExecutionEvent::Started { process_id: None },
            sandbox::execution::ExecutionEvent::Stderr("fstrim: /: the discard operation is not supported\n".into()),
            sandbox::execution::ExecutionEvent::Exited(sandbox::execution::ExitStatus { code: 1 }),
        ],
    );

    tokio::time::sleep(agent::sandbox::TRIM_INTERVAL * 3 + Duration::from_secs(1)).await;

    assert_eq!(trims(&fixture.backend), 1, "the guest is asked once");
    assert!(
        stored(&fixture, "worker").await.agent.status.is_ready(),
        "the agent works without trimming"
    );
    trimmer.abort();
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_guest_whose_user_cannot_become_root_is_not_trimmed_again() {
    let (fixture, trimmer) = trimming();
    fixture
        .control_plane
        .apply(with_direct_root(apply_request("worker")))
        .await
        .expect("apply");
    reconcile(&fixture, "worker").await;
    fixture.backend.queue_execution_events_matching(
        is_trim,
        vec![
            sandbox::execution::ExecutionEvent::Started { process_id: None },
            sandbox::execution::ExecutionEvent::Stderr(
                "the guest's user is not root and cannot use sudo without a password\n".into(),
            ),
            sandbox::execution::ExecutionEvent::Exited(sandbox::execution::ExitStatus { code: 126 }),
        ],
    );

    tokio::time::sleep(agent::sandbox::TRIM_INTERVAL * 3 + Duration::from_secs(1)).await;

    assert_eq!(trims(&fixture.backend), 1, "the guest is asked once");
    trimmer.abort();
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_trim_the_guest_may_not_run_for_another_reason_is_tried_again() {
    let (fixture, trimmer) = trimming();
    fixture
        .control_plane
        .apply(with_direct_root(apply_request("worker")))
        .await
        .expect("apply");
    reconcile(&fixture, "worker").await;
    // The shell's own exit status when it may not run a program, as on a `noexec` mount.
    fixture.backend.queue_execution_events_matching(
        is_trim,
        vec![
            sandbox::execution::ExecutionEvent::Started { process_id: None },
            sandbox::execution::ExecutionEvent::Stderr(
                "/bin/sh: 3: exec: /usr/sbin/fstrim: Permission denied\n".into(),
            ),
            sandbox::execution::ExecutionEvent::Exited(sandbox::execution::ExitStatus { code: 126 }),
        ],
    );

    tokio::time::sleep(agent::sandbox::TRIM_INTERVAL * 3 + Duration::from_secs(1)).await;

    assert_eq!(trims(&fixture.backend), 3, "the guest is asked at every interval");
    trimmer.abort();
}

/// Runs the trim script with `id`, `fstrim` and `sudo` replaced by stand-ins, as the user `uid`
/// whose `sudo -n true` exits with `sudo_status`. Returns the exit status, the error output and the
/// commands the stand-ins were run as.
#[cfg(unix)]
fn run_trim_script(uid: u32, sudo_status: i32) -> (Option<i32>, String, String) {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("temporary directory");
    let log = directory.path().join("log");
    for (name, body) in [
        ("id", "echo \"$STUB_UID\""),
        ("fstrim", "echo \"fstrim $*\" >> \"$STUB_LOG\""),
        (
            "sudo",
            "if [ \"$2\" = true ]; then exit \"$STUB_SUDO_STATUS\"; fi\necho \"sudo $1 ${2##*/} $3\" >> \"$STUB_LOG\"",
        ),
    ] {
        let path = directory.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("stand-in");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("executable stand-in");
    }
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", agent::sandbox::TRIM_SCRIPT])
        .env_clear()
        .env("PATH", directory.path())
        .env("STUB_UID", uid.to_string())
        .env("STUB_SUDO_STATUS", sudo_status.to_string())
        .env("STUB_LOG", &log)
        .output()
        .expect("shell");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        std::fs::read_to_string(&log).unwrap_or_default(),
    )
}

/// An execution runs as the image's user, and only root may trim.
#[cfg(unix)]
#[test]
fn a_trim_goes_through_sudo_unless_the_guest_user_is_root() {
    assert_eq!(run_trim_script(0, 1), (Some(0), String::new(), "fstrim /\n".to_owned()));
    assert_eq!(
        run_trim_script(1000, 0),
        (Some(0), String::new(), "sudo -n fstrim /\n".to_owned())
    );
    let (status, stderr, ran) = run_trim_script(1000, 1);
    assert_eq!(status, Some(126));
    assert!(stderr.contains("cannot use sudo without a password"), "{stderr}");
    assert_eq!(ran, "", "nothing is trimmed");
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_guest_that_beats_is_trimmed_long_after_its_last_reconcile() {
    let (fixture, trimmer) = trimming();
    fixture
        .control_plane
        .apply(with_direct_root(apply_request("worker")))
        .await
        .expect("apply");
    reconcile(&fixture, "worker").await;
    let sandbox = stored(&fixture, "worker")
        .await
        .agent
        .status
        .sandbox
        .and_then(|assignment| assignment.id().cloned())
        .expect("materialized sandbox");
    fixture
        .backend
        .set_guest_heartbeat(&sandbox, Some(GuestHeartbeat::new(1)))
        .expect("heartbeat should be set");
    // The last pass records the heartbeat, long before the trim.
    reconcile(&fixture, "worker").await;
    let beating = tokio::task::spawn_local({
        let backend = fixture.backend.clone();
        async move {
            let mut sequence = 1;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                sequence += 1;
                backend
                    .set_guest_heartbeat(&sandbox, Some(GuestHeartbeat::new(sequence)))
                    .expect("heartbeat should be set");
            }
        }
    });

    tokio::time::sleep(agent::sandbox::TRIM_INTERVAL + Duration::from_secs(1)).await;

    assert_eq!(
        trims(&fixture.backend),
        1,
        "a guest whose heartbeat advances is trimmed, however old the last pass is"
    );
    beating.abort();
    trimmer.abort();
}
