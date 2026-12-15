//! `agent-gui`: agentctl's GUI. It serves a page on 127.0.0.1 for the browser and keeps a tray icon that opens it.

// On Windows a console program gets a console window whenever it starts outside one, as at login. `--version` still
// prints into a pipe, which is how the updater reads it.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod assets;
mod security;
mod server;
mod settings;
mod tray;
mod view;

use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

use agent::{
    gui::instance::{self, Claim},
    local::home::ControlPlaneHome,
};
use clap::Parser;
use tokio::sync::watch;

use crate::{security::Guard, settings::Settings, view::State};

/// Manage agents and their sessions from the browser.
#[derive(Debug, Parser)]
#[command(name = "agent-gui", version = agent::build_version())]
struct Arguments {
    /// The control-plane home. Defaults to `AGENT_HOME`, else `~/.agent`.
    #[arg(long)]
    home: Option<PathBuf>,
    /// Where `agentd` and `agentctl` are. Defaults to this program's folder, where a release puts them.
    #[arg(long)]
    bin_dir: Option<PathBuf>,
    /// The port to serve on. Defaults to the one the GUI used last, or else any free one.
    #[arg(long)]
    port: Option<u16>,
    /// The origin of a development server that proxies the API, such as `http://localhost:5173`.
    #[arg(long)]
    dev_origin: Option<String>,
    /// Do not open the browser, as when starting at login.
    #[arg(long)]
    background: bool,
    /// The release an update that stopped this GUI failed to install. The updater starts the GUI again with it, as
    /// the GUI that started the update is gone and with it what it knew.
    #[arg(long, hide = true, requires = "failed_update_reason")]
    failed_update: Option<String>,
    /// Why that update failed.
    #[arg(long, hide = true, requires = "failed_update")]
    failed_update_reason: Option<String>,
}

impl Arguments {
    /// The update the updater that started this GUI failed to install, and why.
    ///
    /// Reinstalling the version that runs stops the GUI too, and that version is no update to offer.
    fn failed_update(&self) -> Option<(String, String)> {
        self.failed_update
            .clone()
            .zip(self.failed_update_reason.clone())
            .filter(|(version, _)| version != agent::build_version())
    }
}

fn main() -> ExitCode {
    match run(&Arguments::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("agent-gui: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(arguments: &Arguments) -> Result<(), String> {
    let home = ControlPlaneHome::resolve(arguments.home.as_deref()).map_err(|error| error.to_string())?;
    let instance = match instance::claim(&home).map_err(|error| error.to_string())? {
        Claim::Claimed(instance) => instance,
        // One GUI serves a home. Starting another opens the first one's page, with a handoff it asks that GUI for.
        Claim::Running(record) => {
            if arguments.background {
                return Ok(());
            }
            let url = block_on(record.page_url()).and_then(|url| url.map_err(|error| error.to_string()))?;
            if let Some(origin) = &arguments.dev_origin {
                println!("{}", dev_url(origin, &url));
                return Ok(());
            }
            return open_browser(&url);
        }
    };
    let bin_dir = bin_dir(arguments.bin_dir.as_deref())?;
    let options = agent::gui::Options::in_directory(&bin_dir, home.clone());
    let agentctl = options.agentctl.clone();
    let core = agent::gui::start(options)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("server")
        .build()
        .map_err(|error| format!("cannot start the server's runtime: {error}"))?;
    let listener = runtime.block_on(listen(arguments.port, instance.previous_port()))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("no local address: {error}"))?
        .port();
    let guard = Arc::new(Guard::new(
        port,
        arguments.dev_origin.as_deref(),
        instance.control().to_owned(),
    ));
    instance.record(port).map_err(|error| error.to_string())?;
    println!("agentctl is at http://127.0.0.1:{port}/");
    if let Some(origin) = &arguments.dev_origin {
        let url = instance::page_url(port, &guard.handoff());
        println!(
            "With the development server, within a minute: {}\nRun agent-gui again for another address.",
            dev_url(origin, &url)
        );
    }
    let failed_update = arguments.failed_update();
    let settings = Arc::new(Settings::new(home, agentctl).with_failed_update(failed_update.clone()));
    let states = follow(&runtime, &core);
    let app = server::App {
        core: core.clone(),
        guard: Arc::clone(&guard),
        states: states.clone(),
        settings: Arc::clone(&settings),
    };
    runtime.spawn(server::serve(listener, app));
    // The tray opens the page as well, so a browser that does not open is no reason to stop.
    let mut page = instance::page_url(port, &guard.handoff());
    if failed_update.is_some() {
        // Where the page says why, and offers to try again.
        page.push_str("&screen=settings");
    }
    if !arguments.background
        && let Err(error) = open_browser(&page)
    {
        eprintln!("agent-gui: {error}. Open agentctl from its icon in the menu bar or the tray");
    }
    // The claim on the home lasts as long as the process, which the tray ends.
    let _claim = instance;
    let tray = tray::Tray {
        port,
        guard,
        core,
        settings,
        runtime,
    };
    tray::run(tray, states)
}

/// Where `agentd` and `agentctl` are: as given, or beside this program, as a release puts them.
fn bin_dir(given: Option<&Path>) -> Result<PathBuf, String> {
    match given {
        // A terminal window runs `agentctl` from another folder, so the path must not be relative.
        Some(directory) => {
            std::path::absolute(directory).map_err(|error| format!("cannot resolve {}: {error}", directory.display()))
        }
        None => std::env::current_exe()
            .map_err(|error| format!("cannot find this program: {error}"))?
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| "this program has no folder".to_owned()),
    }
}

/// Listens on `port` on 127.0.0.1, or else on the port the last GUI used so that a page it opened keeps working, or
/// else on any free one.
async fn listen(port: Option<u16>, previous: Option<u16>) -> Result<tokio::net::TcpListener, String> {
    if let Some(port) = port {
        return tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .await
            .map_err(|error| format!("cannot listen on 127.0.0.1:{port}: {error}"));
    }
    if let Some(previous) = previous
        && let Ok(listener) = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, previous)).await
    {
        return Ok(listener);
    }
    tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|error| format!("cannot listen on 127.0.0.1: {error}"))
}

/// Opens `url` in the default browser.
fn open_browser(url: &str) -> Result<(), String> {
    block_on(agent::launch::open_url(url))?
        .map(drop)
        .map_err(|error| format!("could not open the browser: {error}"))
}

/// Runs `future` on a runtime of its own, since the server's may not exist yet.
fn block_on<T>(future: impl std::future::Future<Output = T>) -> Result<T, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start a runtime: {error}"))?;
    Ok(runtime.block_on(future))
}

/// `url`, a page's address with its handoff, on the development server at `origin` instead.
fn dev_url(origin: &str, url: &str) -> String {
    let fragment = url.split_once('#').map_or("", |(_, fragment)| fragment);
    format!("{}/#{fragment}", origin.trim_end_matches('/'))
}

/// Turns the core's snapshots and forwards into the page's state, published only when it changes.
fn follow(runtime: &tokio::runtime::Runtime, core: &agent::gui::CoreHandle) -> watch::Receiver<State> {
    let local = view::Local::detect();
    let mut snapshots = core.resources();
    let mut forwards = core.forwards();
    let (publish, states) = watch::channel(State::of(&snapshots.borrow(), &forwards.borrow(), &local));
    runtime.spawn(async move {
        loop {
            tokio::select! {
                changed = snapshots.changed() => if changed.is_err() { return },
                changed = forwards.changed() => if changed.is_err() { return },
            }
            let state = State::of(&snapshots.borrow_and_update(), &forwards.borrow_and_update(), &local);
            publish.send_if_modified(|current| {
                let changed = *current != state;
                *current = state;
                changed
            });
        }
    });
    states
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::Arguments;

    fn failed(version: &str) -> Option<(String, String)> {
        Arguments::parse_from([
            "agent-gui",
            "--failed-update",
            version,
            "--failed-update-reason",
            "a session is working",
        ])
        .failed_update()
    }

    #[test]
    fn a_failed_update_is_offered_again_unless_it_is_the_version_that_runs() {
        assert_eq!(failed("v9.0.0"), Some(("v9.0.0".into(), "a session is working".into())));
        assert_eq!(failed(agent::build_version()), None);
    }
}
