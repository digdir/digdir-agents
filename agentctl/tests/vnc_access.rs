#![allow(clippy::expect_used)]

use crate::support;

use std::{path::PathBuf, rc::Rc};

use agent::{
    AccessSpec, AgentId, Error, FailureKind, ReconcileFailure,
    control_plane::{AgentRecord, AgentStore as _, memory::InMemoryAgentStore},
    vnc::Access,
};
use sandbox::{
    EnsureSandboxRequest, Platform, SandboxHandle, SandboxService,
    execution::{ExecutionEvent, ExecutionSpec, ExitStatus, Program},
    init::InitSystem,
    memory,
};

const HOME: &str = "/home/someone/.agent";
const DESCRIPTOR: &str = "/etc/agent-access.d/vnc.conf";
const UNITS: [&str; 2] = ["agent-vnc.socket", "agent-vnc-web.service"];

fn command(spec: &ExecutionSpec) -> Option<(&str, Vec<&str>)> {
    match spec.program() {
        Program::Command { executable, args } => Some((executable.as_str(), args.iter().map(String::as_str).collect())),
        Program::ImageEntrypoint => None,
    }
}

fn is_command(spec: &ExecutionSpec, executable: &str, expected: &[&str]) -> bool {
    command(spec).is_some_and(|(actual, args)| actual == executable && args == expected)
}

fn is_test(path: &'static str, test: &'static str) -> impl Fn(&ExecutionSpec) -> bool {
    move |spec| is_command(spec, "/usr/bin/test", &[test, path])
}

fn is_descriptor_read(spec: &ExecutionSpec) -> bool {
    is_command(spec, "/bin/cat", &[DESCRIPTOR])
}

fn is_listener_check(port: u16) -> impl Fn(&ExecutionSpec) -> bool {
    move |spec| {
        command(spec).is_some_and(|(executable, args)| {
            executable == "/usr/bin/ss" && args == ["-ltnH", "sport", "=", &format!(":{port}")]
        })
    }
}

fn is_active_check(spec: &ExecutionSpec) -> bool {
    is_command(
        spec,
        "/usr/bin/sudo",
        &["-n", "/usr/bin/systemctl", "is-active", UNITS[0], UNITS[1]],
    )
}

fn exited(code: i32) -> Vec<ExecutionEvent> {
    vec![
        ExecutionEvent::Started { process_id: None },
        ExecutionEvent::Exited(ExitStatus { code }),
    ]
}

fn output(contents: &'static [u8]) -> Vec<ExecutionEvent> {
    vec![
        ExecutionEvent::Started { process_id: None },
        ExecutionEvent::Stdout(contents.into()),
        ExecutionEvent::Exited(ExitStatus { code: 0 }),
    ]
}

const VALID_DESCRIPTOR: &[u8] = b"units=agent-vnc.socket agent-vnc-web.service\nport=5900\nweb-port=6080\n";

/// Answers the image-contract probes as an image with systemd and `ss` whose VNC descriptor is
/// `descriptor`, or which has none.
fn queue_image(backend: &memory::Provider, descriptor: Option<&'static [u8]>) {
    for path in ["/usr/bin/systemctl", "/usr/bin/ss"] {
        backend.queue_execution_events_matching(is_test(path, "-x"), exited(0));
    }
    backend.queue_execution_events_matching(is_test("/run/systemd/system", "-d"), exited(0));
    backend.queue_execution_events_matching(is_test(DESCRIPTOR, "-f"), exited(i32::from(descriptor.is_none())));
    if let Some(descriptor) = descriptor {
        backend.queue_execution_events_matching(is_descriptor_read, output(descriptor));
    }
}

fn queue_desktop_image(backend: &memory::Provider) {
    queue_image(backend, Some(VALID_DESCRIPTOR));
}

fn queue_listening(backend: &memory::Provider, listening: bool) {
    for port in [5900u16, 6080] {
        let events = if listening {
            output(b"LISTEN 0 0 127.0.0.1:port 0.0.0.0:*\n")
        } else {
            output(b"")
        };
        backend.queue_execution_events_matching(is_listener_check(port), events);
    }
}

fn record(name: &str, id: &str, vnc: bool) -> AgentRecord {
    let mut resource = support::agent(name);
    resource.metadata.generation = 1;
    if vnc {
        resource.spec.access = vec![AccessSpec::Vnc {}];
    }
    AgentRecord {
        id: id.parse::<AgentId>().expect("Agent ID"),
        source_directory: PathBuf::from("/source").join(name),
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

struct Fixture {
    store: Rc<InMemoryAgentStore>,
    access: Access,
    backend: Rc<memory::Provider>,
}

impl Fixture {
    fn new() -> Self {
        let store = Rc::new(InMemoryAgentStore::new());
        let home = agent::local::home::ControlPlaneHome::resolve(Some(std::path::Path::new(HOME))).expect("home");
        let access = Access::new(&home, store.clone());
        Self {
            store,
            access,
            backend: Rc::new(memory::Provider::new()),
        }
    }

    async fn store(&self, record: &AgentRecord, expected_generation: u64) {
        self.store
            .put(record.clone(), expected_generation)
            .await
            .expect("store record");
    }

    async fn sandbox(&self, record: &AgentRecord) -> SandboxHandle {
        let service = SandboxService::new(self.backend.clone());
        let spec = record
            .agent
            .spec
            .sandbox
            .resolve_from(&record.source_directory, &Platform::native("linux").architecture)
            .expect("Sandbox spec");
        service
            .ensure(&EnsureSandboxRequest::new(
                record.sandbox_name().expect("Sandbox name"),
                spec,
            ))
            .await
            .expect("Sandbox")
    }
}

#[tokio::test(flavor = "local")]
async fn granting_access_enables_the_units_the_image_declared() {
    let fixture = Fixture::new();
    let record = record("worker", "38f41de4-6ff7-4679-ae46-678bc61e4dcb", true);
    fixture.store(&record, 0).await;
    let sandbox = fixture.sandbox(&record).await;
    queue_desktop_image(&fixture.backend);
    queue_listening(&fixture.backend, true);

    assert!(fixture.access.reconcile(&record, &sandbox).await.expect("grant"));

    assert_eq!(
        fixture
            .access
            .describe("worker")
            .await
            .expect("described")
            .web_guest_port,
        Some(6080),
        "a granted agent reports the viewer port its image declared"
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_viewer_that_binds_its_port_after_being_enabled_is_waited_for() {
    let fixture = Fixture::new();
    let record = record("worker", "38f41de4-6ff7-4679-ae46-678bc61e4dcb", true);
    fixture.store(&record, 0).await;
    let sandbox = fixture.sandbox(&record).await;
    queue_desktop_image(&fixture.backend);
    fixture.backend.queue_execution_events_matching(
        is_listener_check(5900),
        output(b"LISTEN 0 0 127.0.0.1:5900 0.0.0.0:*\n"),
    );
    // systemd reports a simple service started once it has forked, before it has bound its port.
    fixture
        .backend
        .queue_execution_events_matching(is_listener_check(6080), output(b""));
    fixture.backend.queue_execution_events_matching(
        is_listener_check(6080),
        output(b"LISTEN 0 0 127.0.0.1:6080 0.0.0.0:*\n"),
    );

    assert!(
        fixture.access.reconcile(&record, &sandbox).await.expect("grant"),
        "the viewer port is checked again rather than failing the pass"
    );
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_grant_that_leaves_a_declared_port_silent_is_a_failure() {
    let fixture = Fixture::new();
    let record = record("worker", "38f41de4-6ff7-4679-ae46-678bc61e4dcb", true);
    fixture.store(&record, 0).await;
    let sandbox = fixture.sandbox(&record).await;
    queue_desktop_image(&fixture.backend);
    fixture
        .backend
        .queue_execution_events_matching(is_listener_check(5900), output(b""));

    let error = fixture
        .access
        .reconcile(&record, &sandbox)
        .await
        .expect_err("a silent port is an error");
    assert!(
        error
            .to_string()
            .contains("nothing is listening on guest port 5900 after 10s"),
        "{error}"
    );
}

/// Answers a withdrawal's probes: systemd running and a desktop image's descriptor.
fn queue_withdrawable_image(backend: &memory::Provider) {
    queue_desktop_image(backend);
    backend.queue_execution_events_matching(is_active_check, output(b"inactive\ninactive\n"));
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn a_guest_still_starting_systemd_gets_access_once_systemd_runs() {
    let fixture = Fixture::new();
    let mut record = record("worker", "38f41de4-6ff7-4679-ae46-678bc61e4dcb", true);
    record.agent.spec.sandbox.init_system = InitSystem::Image;
    fixture.store(&record, 0).await;
    let sandbox = fixture.sandbox(&record).await;
    // Setup can run after the image's init has become PID 1 but before systemd marks itself running.
    fixture
        .backend
        .queue_execution_events_matching(is_test("/run/systemd/system", "-d"), exited(1));
    queue_desktop_image(&fixture.backend);
    queue_listening(&fixture.backend, true);

    assert!(
        fixture
            .access
            .reconcile(&record, &sandbox)
            .await
            .expect("access once systemd runs")
    );
}

/// Asserts that the pass failed for want of systemd, as an image problem that retrying can't fix.
fn assert_no_systemd(error: &Error) {
    assert!(
        matches!(error, Error::Invalid(message) if message.contains("systemd is not the running init")),
        "{error:?}"
    );
    assert_eq!(ReconcileFailure::classify(error).kind, FailureKind::Invalid);
}

#[tokio::test(flavor = "local")]
async fn a_guest_the_backend_initializes_fails_at_once_without_systemd() {
    let fixture = Fixture::new();
    let record = record("worker", "38f41de4-6ff7-4679-ae46-678bc61e4dcb", true);
    fixture.store(&record, 0).await;
    let sandbox = fixture.sandbox(&record).await;
    // The backend's init never starts systemd, so a second probe would wrongly find it.
    fixture
        .backend
        .queue_execution_events_matching(is_test("/run/systemd/system", "-d"), exited(1));

    let error = fixture
        .access
        .reconcile(&record, &sandbox)
        .await
        .expect_err("no systemd");
    assert_no_systemd(&error);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn an_image_whose_init_never_becomes_systemd_fails_permanently() {
    let fixture = Fixture::new();
    let mut record = record("worker", "38f41de4-6ff7-4679-ae46-678bc61e4dcb", true);
    record.agent.spec.sandbox.init_system = InitSystem::Image;
    fixture.store(&record, 0).await;
    let sandbox = fixture.sandbox(&record).await;
    // More answers than any wait for systemd polls.
    for _ in 0..1000 {
        fixture
            .backend
            .queue_execution_events_matching(is_test("/run/systemd/system", "-d"), exited(1));
    }

    let error = fixture
        .access
        .reconcile(&record, &sandbox)
        .await
        .expect_err("an init that is not systemd");
    assert_no_systemd(&error);
}

/// The time an image's init has to start systemd counts from the guest's boot, so a pass in a
/// guest that has run for 12 seconds waits only the 18 that are left.
#[tokio::test(flavor = "local", start_paused = true)]
async fn an_image_init_gets_what_is_left_of_its_time_since_boot() {
    let fixture = Fixture::new();
    let mut record = record("worker", "38f41de4-6ff7-4679-ae46-678bc61e4dcb", true);
    record.agent.spec.sandbox.init_system = InitSystem::Image;
    fixture.store(&record, 0).await;
    let sandbox = fixture.sandbox(&record).await;
    // More answers than any wait for systemd polls.
    for _ in 0..1000 {
        fixture
            .backend
            .queue_execution_events_matching(is_test("/run/systemd/system", "-d"), exited(1));
    }
    fixture.backend.queue_execution_events_matching(
        |spec| is_command(spec, "/bin/cat", &["/proc/uptime"]),
        output(b"12.00 20.00\n"),
    );
    let started = tokio::time::Instant::now();

    let error = fixture
        .access
        .reconcile(&record, &sandbox)
        .await
        .expect_err("an init that is not systemd");
    assert_no_systemd(&error);
    assert_eq!(started.elapsed(), std::time::Duration::from_secs(18));
}

fn is_disable(spec: &ExecutionSpec) -> bool {
    is_command(
        spec,
        "/usr/bin/sudo",
        &["-n", "/usr/bin/systemctl", "disable", "--now", UNITS[0], UNITS[1]],
    )
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn withdrawal_from_a_guest_still_starting_systemd_disables_the_units() {
    let fixture = Fixture::new();
    let mut withdrawn = record("worker", "38f41de4-6ff7-4679-ae46-678bc61e4dcb", false);
    withdrawn.agent.spec.sandbox.init_system = InitSystem::Image;
    fixture.store(&withdrawn, 0).await;
    let sandbox = fixture.sandbox(&withdrawn).await;
    // Units an earlier pass enabled start once systemd runs, so a withdrawal that skips this
    // early moment leaves them listening.
    fixture
        .backend
        .queue_execution_events_matching(is_test("/run/systemd/system", "-d"), exited(1));
    fixture.backend.queue_execution_events_matching(
        |spec| is_command(spec, "/bin/cat", &["/proc/uptime"]),
        output(b"2.00 1.00\n"),
    );
    queue_withdrawable_image(&fixture.backend);

    assert!(
        !fixture
            .access
            .reconcile(&withdrawn, &sandbox)
            .await
            .expect("withdrawal")
    );
    assert!(
        fixture.backend.execution_specs().iter().any(is_disable),
        "the units are disabled once systemd runs"
    );
}

/// systemd can mark itself running after the first probe but within its time since boot, even
/// when that time is up by the moment the uptime is read.
#[tokio::test(flavor = "local", start_paused = true)]
async fn withdrawal_as_the_time_since_boot_runs_out_disables_the_units_of_a_systemd_that_just_started() {
    let fixture = Fixture::new();
    let mut withdrawn = record("worker", "38f41de4-6ff7-4679-ae46-678bc61e4dcb", false);
    withdrawn.agent.spec.sandbox.init_system = InitSystem::Image;
    fixture.store(&withdrawn, 0).await;
    let sandbox = fixture.sandbox(&withdrawn).await;
    fixture
        .backend
        .queue_execution_events_matching(is_test("/run/systemd/system", "-d"), exited(1));
    fixture.backend.queue_execution_events_matching(
        |spec| is_command(spec, "/bin/cat", &["/proc/uptime"]),
        output(b"30.00 1.00\n"),
    );
    queue_withdrawable_image(&fixture.backend);

    assert!(
        !fixture
            .access
            .reconcile(&withdrawn, &sandbox)
            .await
            .expect("withdrawal")
    );
    assert!(
        fixture.backend.execution_specs().iter().any(is_disable),
        "the units are disabled once systemd runs"
    );
}

#[tokio::test(flavor = "local")]
async fn a_unit_still_active_after_withdrawal_is_reported() {
    let fixture = Fixture::new();
    let withdrawn = record("worker", "38f41de4-6ff7-4679-ae46-678bc61e4dcb", false);
    fixture.store(&withdrawn, 0).await;
    let sandbox = fixture.sandbox(&withdrawn).await;
    fixture
        .backend
        .queue_execution_events_matching(is_active_check, output(b"inactive\nactive\n"));
    queue_withdrawable_image(&fixture.backend);

    let error = fixture
        .access
        .reconcile(&withdrawn, &sandbox)
        .await
        .expect_err("a surviving unit is an error");
    assert!(
        error.to_string().contains("agent-vnc-web.service is active"),
        "withdrawal is verified rather than assumed: {error}"
    );
}

#[tokio::test(flavor = "local")]
async fn an_image_that_declares_no_vnc_access_is_reported_as_an_image_problem() {
    let fixture = Fixture::new();
    let record = record("worker", "38f41de4-6ff7-4679-ae46-678bc61e4dcb", true);
    fixture.store(&record, 0).await;
    let sandbox = fixture.sandbox(&record).await;
    queue_image(&fixture.backend, None);

    let error = fixture
        .access
        .reconcile(&record, &sandbox)
        .await
        .expect_err("a missing descriptor is an error");
    assert!(matches!(error, Error::Invalid(_)), "{error:?}");
    let message = error.to_string();
    assert!(message.contains("/etc/agent-access.d/vnc.conf is missing"), "{message}");
    assert!(
        message.contains("remove `vnc` from spec.access"),
        "the message names the remedies: {message}"
    );
    assert_eq!(
        ReconcileFailure::classify(&error).kind,
        FailureKind::Invalid,
        "an immutable image cannot be fixed by retrying"
    );
}

#[tokio::test(flavor = "local")]
async fn an_image_without_the_descriptor_is_left_alone_when_no_access_is_declared() {
    let fixture = Fixture::new();
    let record = record("worker", "38f41de4-6ff7-4679-ae46-678bc61e4dcb", false);
    fixture.store(&record, 0).await;
    let sandbox = fixture.sandbox(&record).await;
    queue_image(&fixture.backend, None);

    // Withdrawing would fail: there is no descriptor to read the units from.
    assert!(
        !fixture.access.reconcile(&record, &sandbox).await.expect("pass"),
        "an image with no VNC access to withdraw is left alone"
    );
}

/// An image without VNC access has no units to withdraw, so the withdrawal does not wait for a
/// systemd that the image's init may never start.
#[tokio::test(flavor = "local", start_paused = true)]
async fn an_image_without_the_descriptor_is_left_alone_without_waiting_for_systemd() {
    let fixture = Fixture::new();
    let mut record = record("worker", "38f41de4-6ff7-4679-ae46-678bc61e4dcb", false);
    record.agent.spec.sandbox.init_system = InitSystem::Image;
    fixture.store(&record, 0).await;
    let sandbox = fixture.sandbox(&record).await;
    // More answers than any wait for systemd polls.
    for _ in 0..1000 {
        fixture
            .backend
            .queue_execution_events_matching(is_test("/run/systemd/system", "-d"), exited(1));
    }
    fixture
        .backend
        .queue_execution_events_matching(is_test(DESCRIPTOR, "-f"), exited(1));
    let started = tokio::time::Instant::now();

    assert!(!fixture.access.reconcile(&record, &sandbox).await.expect("pass"));
    assert_eq!(
        started.elapsed(),
        std::time::Duration::ZERO,
        "the withdrawal waited for systemd"
    );
}

#[tokio::test(flavor = "local")]
async fn describing_an_agent_without_declared_access_names_the_remedy() {
    let fixture = Fixture::new();
    let record = record("worker", "38f41de4-6ff7-4679-ae46-678bc61e4dcb", false);
    fixture.store(&record, 0).await;

    let error = fixture.access.describe("worker").await.expect_err("no declared access");
    assert!(error.to_string().contains("access: [{type: vnc}]"), "{error}");

    let declared = self::record("viewer", "9a5b0a5a-6a4f-4f22-9f2a-2d1a3c4b5e6f", true);
    fixture.store(&declared, 0).await;
    let info = fixture.access.describe("viewer").await.expect("declared access");
    assert_eq!(info.kind, "vnc");
    assert_eq!(info.guest_port, 5900);
    assert_eq!(
        info.web_guest_port, None,
        "which ports the image offers is observed, so it is unknown until a pass has looked"
    );
    // A home given without a drive is on the current one on Windows, so it is compared resolved,
    // and named as every command names a home.
    let home = agent::local::home::ControlPlaneHome::resolve(Some(std::path::Path::new(HOME))).expect("home");
    let home = agent::ssh::directory_word(home.path(), agent::ssh::CommandShell::terminal());
    assert_eq!(
        info.forward_command,
        format!("agentctl --home {home} port-forward agent/viewer :5900"),
        "a person runs it, with the `agentctl` on their `PATH`, in whichever shell they use"
    );
}
