use std::{io::IsTerminal as _, path::PathBuf, process::ExitCode, rc::Rc, time::Duration};

use agent::{
    Error,
    control_api::Server,
    control_plane::{ControlPlane, Controller, Reconciler},
    local::{config::DaemonConfig, home::ControlPlaneHome},
    persistence,
    sandbox::{ExecutionService, Trimmer},
    sessions::Service as SessionService,
};
use clap::Parser;
use tokio::runtime::LocalRuntime;

/// Image materialization runs in this process and allocates heavily for a
/// short time. mimalloc returns unused pages to the operating system after a
/// short delay, so agentd's memory use falls again once an image is ready.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// How long agentd waits for its blocking work to stop as it exits.
const BLOCKING_WORK_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Parser)]
#[command(name = "agentd", about = "Run the per-user agent control plane", version = agent::build_version())]
struct Arguments {
    /// Agent control-plane home.
    #[arg(long)]
    home: Option<PathBuf>,
}

/// Stack of the thread the control plane runs on.
///
/// Every subsystem runs on that one thread, and creating a sandbox polls a long chain of nested
/// futures whose frames add up: about 1 MiB in an optimized build and 2.5 MiB in a debug build.
/// A Windows main thread has 1 MiB, where Linux and macOS give it 8 MiB, so the control plane
/// gets a thread with the same 8 MiB on every platform. The pages are committed only as they
/// are used.
const CONTROL_PLANE_STACK_SIZE: usize = 8 * 1024 * 1024;

#[allow(
    clippy::disallowed_methods,
    reason = "this thread is the process's one runtime thread, not blocking work to hand to `common::blocking`"
)]
fn main() -> ExitCode {
    #[cfg(unix)]
    agent::local::process::share_with_sandboxes();
    let result = std::thread::Builder::new()
        .name("control-plane".into())
        .stack_size(CONTROL_PLANE_STACK_SIZE)
        .spawn(run)
        .map_err(Error::from)
        .and_then(|thread| thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("agentd: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Error> {
    let arguments = Arguments::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(agent::local::process::daemon_log_filter())),
        )
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();
    let home = ControlPlaneHome::resolve(arguments.home.as_deref())?;
    home.check_socket_path()?;
    let config = DaemonConfig::load(&home.config_path())?;
    let _lock = acquire_home_lock(&home)?;
    let database = persistence::Database::open(&home.path().join("agent.db"))?;
    let runtime = LocalRuntime::new()?;
    let result = runtime.block_on(run_control_plane(home, config, database));
    // `agentctl update` waits for agentd to exit, which waits for its blocking threads. Stopping
    // their work lets a long copy end at its next step, and work that still runs after the timeout
    // ends with the process.
    common::blocking::stop_all();
    runtime.shutdown_timeout(BLOCKING_WORK_SHUTDOWN_TIMEOUT);
    result
}

fn acquire_home_lock(home: &ControlPlaneHome) -> Result<agent::local::home::Lock, Error> {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        match home.acquire_lock() {
            Ok(lock) => return Ok(lock),
            Err(Error::Io(error))
                if error.kind() == std::io::ErrorKind::WouldBlock && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error),
        }
    }
}

type ErrorHandler<Key> = Rc<dyn Fn(Option<Key>, &Error)>;

/// Wires SSH and VNC access. The generated SSH client configuration dials
/// agents through the `agentctl` installed beside this daemon, and SSH keeps
/// its host keys in the database. VNC holds no key material and generates no
/// client configuration.
fn access(
    home: &ControlPlaneHome,
    database: &persistence::Database,
    store: Rc<dyn agent::control_plane::AgentStore>,
) -> Result<(Rc<agent::ssh::Access>, Rc<agent::vnc::Access>), Error> {
    let agentd = std::env::current_exe()?;
    let sibling = agentd.with_file_name(format!("agentctl{}", std::env::consts::EXE_SUFFIX));
    let agentctl = agent::ssh::stable_agentctl_path(&sibling, std::env::var_os("PATH").as_deref());
    let host_keys: Rc<dyn agent::ssh::HostKeyStore> = Rc::new(database.clone());
    let ssh = agent::ssh::Access::new(home, agentctl, host_keys, store.clone());
    Ok((Rc::new(ssh), Rc::new(agent::vnc::Access::new(home, store))))
}

/// Logs recoverable reconciliation errors for one durable resource kind.
fn reconciliation_errors<Key: std::fmt::Display + 'static>(resource: &'static str) -> ErrorHandler<Key> {
    Rc::new(move |id, error| {
        if let Some(id) = id {
            tracing::warn!(resource, %id, %error, "reconciliation failed");
        } else {
            tracing::error!(resource, %error, "reconciliation scan failed");
        }
    })
}

#[allow(
    clippy::significant_drop_tightening,
    reason = "the Adapter moves into the Provider list, which Clippy does not follow"
)]
async fn open_sandboxes(
    home: &ControlPlaneHome,
    database: &persistence::Database,
    credentials: Rc<agent::harness::AuthenticationManager>,
    policy: Rc<agent::authorization::AgentPolicyEngine>,
    platform_api_port: u16,
) -> Result<(Rc<agent::sandbox::Service>, String), Error> {
    let microsandbox = Rc::new(
        agent::sandbox::microsandbox::Adapter::open(
            home.path(),
            database.clone(),
            credentials,
            policy,
            platform_api_port,
        )
        .await?,
    );
    let platform_api_url = microsandbox.platform_url();
    let provider: Rc<dyn agent::sandbox::Provider> = microsandbox;
    let platform: Rc<dyn agent::sandbox::PlatformAdapter> =
        Rc::new(agent::sandbox::platform::Linux::new(platform_api_url.clone()));
    Ok((
        Rc::new(agent::sandbox::Service::new([provider], [platform])?),
        platform_api_url,
    ))
}

#[allow(
    clippy::too_many_lines,
    reason = "wires every daemon subsystem explicitly, as the Control API server's dependencies are"
)]
async fn run_control_plane(
    home: ControlPlaneHome,
    config: DaemonConfig,
    database: persistence::Database,
) -> Result<(), Error> {
    let store = Rc::new(database.clone());
    let credentials = Rc::new(agent::harness::AuthenticationManager::new(database.clone()));
    let policy = Rc::new(agent::authorization::AgentPolicyEngine::new().with_stored_secrets(database.clone()));
    let platform_api_listener = agent::platform_api::bind().await?;
    // Earlier releases reused a port persisted here; nothing reads it any more.
    // TODO: Remove with `AGENT_SESSION_HOOK_URL` in the session launch environment.
    let _ = tokio::fs::remove_file(home.path().join("platform-api-port")).await;
    let platform_api_port = platform_api_listener.local_addr()?.port();
    let (sandboxes, platform_api_url) =
        open_sandboxes(&home, &database, credentials.clone(), policy, platform_api_port).await?;
    let session_reports: Rc<dyn agent::sessions::SessionReports> = store.clone();
    let session_store: Rc<dyn agent::sessions::SessionStore> = store.clone();
    let session_runtime: Rc<dyn agent::sessions::SessionRuntime> = Rc::new(agent::sessions::Tmux);
    let agent_sandboxes = Rc::new(agent::sessions::AgentSandboxes::new(store.clone(), sandboxes.clone()));
    let changes = database.changes();
    let provisioning = agent::progress::ProvisioningState::new(changes.clone());
    let host_disk = agent::control_plane::HostDisk::new(sandboxes.clone(), config.low_disk_threshold, changes.clone());

    let platform_api_server = Rc::new(agent::platform_api::Server::new(
        session_reports,
        Rc::new(|error| tracing::error!(%error, "Platform API connection failed")),
    ));
    let session_reconciler: Rc<dyn agent::sessions::Reconcile<agent::sessions::SessionId>> =
        Rc::new(agent::sessions::Reconciler::new(
            session_store.clone(),
            agent_sandboxes.clone(),
            session_runtime.clone(),
            platform_api_url,
        ));
    let (session_controller, session_wakeup) = agent::sessions::Controller::new(
        session_store.clone(),
        session_reconciler,
        Duration::from_secs(30),
        reconciliation_errors("Session"),
    );
    let session_notifier = Rc::new(agent::sessions::AgentNotifier::new(
        session_store.clone(),
        session_wakeup.clone(),
        Rc::new(|error| tracing::error!(%error, "Session notification scan failed")),
    ));
    let (ssh, vnc) = access(&home, &database, store.clone())?;
    let immediate_stops = agent::control_plane::ImmediateStops::default();
    let volume_store: Rc<dyn agent::volumes::VolumeStore> = store.clone();
    // Agents choosing revisions and volume cleanup share its lock.
    let volume_revisions = agent::volumes::VolumeRevisions::new(volume_store.clone());
    let definitions = agent::bundled::Definitions::bundled()?;
    let reconciler = Rc::new(
        Reconciler::new(store.clone(), sandboxes.clone(), provisioning.clone())
            .with_volumes(volume_revisions.clone())
            .with_immediate_stops(immediate_stops.clone())
            .with_session_notifier(session_notifier)
            .with_ssh_access(ssh.clone())
            .with_vnc_access(vnc.clone()),
    );
    let (controller, wakeup) = Controller::new(
        store.clone(),
        reconciler,
        Duration::from_secs(30),
        reconciliation_errors("Agent"),
    );
    let control_plane = Rc::new(
        ControlPlane::new(store.clone(), Rc::new(wakeup.clone()))
            .with_sandboxes(sandboxes.clone())
            .with_volumes(store.clone())
            .with_provisioning(provisioning)
            .with_host_disk(host_disk.clone())
            .with_immediate_stops(immediate_stops)
            .with_bundled(definitions, home.path().to_path_buf()),
    );
    // Before the server accepts a client, so none of their agents is taken for a leftover.
    control_plane.remove_leftovers().await?;
    let copy_progress = agent::volumes::CopyProgress::new(changes.clone());
    let (volume_controller, volume_wakeup) = agent::volumes::Controller::new(
        volume_store.clone(),
        Rc::new(
            agent::volumes::Reconciler::new(volume_revisions, store.clone(), sandboxes.clone())
                .with_agent_wakeup(wakeup.clone())
                .with_progress(copy_progress.clone()),
        ),
        Duration::from_secs(30),
        reconciliation_errors("Volume"),
    );
    let volumes = Rc::new(
        agent::volumes::VolumeService::new(volume_store, store.clone(), volume_wakeup)
            .with_progress(copy_progress)
            .with_home(home.path().to_path_buf()),
    );
    let convergence = agent::control_plane::Convergence::new(wakeup, store.clone(), changes.clone());
    let executions = Rc::new(ExecutionService::new(
        store.clone(),
        convergence.clone(),
        sandboxes.clone(),
    ));
    let sessions = Rc::new(SessionService::new(
        session_store,
        agent_sandboxes,
        session_runtime,
        convergence.clone(),
        session_wakeup,
    ));
    agent::upgrade::consume_pending_session_relaunch(&home, &sessions).await?;
    let streams = Rc::new(agent::control_api::Streams::new(sessions.clone(), executions.clone()));
    let server = Rc::new(
        Server::new(
            control_plane,
            credentials.clone(),
            Rc::new(convergence.clone()),
            executions,
            sessions,
            ssh,
            vnc,
            changes,
            Rc::new(|error| tracing::error!(%error, "Control API connection failed")),
        )
        .with_volumes(volumes)
        .with_accounts(Rc::new(agent::accounts::Accounts::new(database.clone())))
        .with_secrets(Rc::new(agent::secrets::Secrets::new(database.clone())))
        .with_streams(streams),
    );
    let mut controller_task = tokio::task::spawn_local(controller.run());
    let mut session_controller_task = tokio::task::spawn_local(session_controller.run());
    let mut volume_controller_task = tokio::task::spawn_local(volume_controller.run());
    let mut platform_api_task = tokio::task::spawn_local(platform_api_server.serve(platform_api_listener));
    let trimmer_task = tokio::task::spawn_local(Trimmer::new(store.clone(), sandboxes.clone()).run());
    let host_disk_task = tokio::task::spawn_local(host_disk.run(home.config_path()));
    let socket_path = home.socket_path();

    let result = tokio::select! {
        result = server.serve_path(&socket_path) => result,
        result = tokio::signal::ctrl_c() => result.map_err(Error::from),
        result = &mut controller_task => match result {
            Ok(()) => Err(Error::Daemon("reconciliation controller stopped".into())),
            Err(error) => Err(Error::Daemon(format!("reconciliation controller task failed: {error}"))),
        },
        result = &mut session_controller_task => match result {
            Ok(()) => Err(Error::Daemon("Session reconciliation controller stopped".into())),
            Err(error) => Err(Error::Daemon(format!("Session reconciliation controller task failed: {error}"))),
        },
        result = &mut volume_controller_task => match result {
            Ok(()) => Err(Error::Daemon("Volume reconciliation controller stopped".into())),
            Err(error) => Err(Error::Daemon(format!("Volume reconciliation controller task failed: {error}"))),
        },
        result = &mut platform_api_task => match result {
            Ok(Ok(())) => Err(Error::Daemon("Platform API stopped".into())),
            Ok(Err(error)) => Err(Error::Daemon(format!("Platform API failed: {error}"))),
            Err(error) => Err(Error::Daemon(format!("Platform API task failed: {error}"))),
        },
    };
    controller_task.abort();
    session_controller_task.abort();
    volume_controller_task.abort();
    platform_api_task.abort();
    trimmer_task.abort();
    host_disk_task.abort();
    let _ = controller_task.await;
    let _ = session_controller_task.await;
    let _ = volume_controller_task.await;
    let _ = platform_api_task.await;
    let _ = host_disk_task.await;
    result
}
