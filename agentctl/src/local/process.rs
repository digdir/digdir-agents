//! Host-specific process launch behavior.

/// Default `RUST_LOG` filter for `agentd` and every runtime process it spawns.
///
/// Runtime helpers inherit the daemon's stderr and install their own tracing
/// subscriber, so the filter travels through the environment rather than code.
#[must_use]
pub fn daemon_log_filter() -> String {
    format!("info,{}", crate::sandbox::microsandbox::LOG_DIRECTIVES)
}

/// Gives a child daemon the default log filter unless the caller set `RUST_LOG`.
pub fn configure_logging(command: &mut std::process::Command) {
    if std::env::var_os("RUST_LOG").is_none() {
        command.env("RUST_LOG", daemon_log_filter());
    }
}

/// Finds the first of `names` in `path`, a `PATH`-style variable, trying every
/// absolute directory for one name before the next. On Unix, as a shell does, a file only counts
/// when it may be run.
#[must_use]
pub fn find_executable(
    path: Option<&std::ffi::OsStr>,
    names: &[impl AsRef<std::ffi::OsStr>],
) -> Option<std::path::PathBuf> {
    let directories = path
        .map(std::env::split_paths)
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    names.iter().find_map(|name| {
        directories
            .iter()
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join(name.as_ref()))
            .find(|candidate| runnable(candidate))
    })
}

/// Whether `candidate` is a file, and on Unix one that may be run, as a shell counts one.
#[cfg(unix)]
pub(crate) fn runnable(candidate: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(candidate).is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// Whether `candidate` is a file, and on Unix one that may be run, as a shell counts one.
#[cfg(not(unix))]
pub(crate) fn runnable(candidate: &std::path::Path) -> bool {
    candidate.is_file()
}

/// Keeps a daemon that this process, or a child of it, starts from holding this process's output open.
///
/// On Windows a child gets every handle of its parent that may be inherited, not only the ones it is given, and can
/// pass them on. This process's own standard handles may be, as when its output is read through a pipe, so a daemon
/// that outlives it would hold that pipe open and keep whoever reads it waiting, such as a script that runs the
/// installer. So this process stops letting its standard handles be inherited. A child that is meant to share one still
/// gets it, since the standard library hands each child a copy of its own.
///
/// A process calls it before it starts a child that may start a daemon. That child can only do the same for the copies
/// it knows of.
#[cfg(windows)]
pub fn keep_output_from_daemons() {
    windows::stop_inheriting_standard_handles();
}

/// Keeps a daemon that this process, or a child of it, starts from holding this process's output open. Only Windows
/// hands a child more than the output it is given.
#[cfg(unix)]
pub const fn keep_output_from_daemons() {}

/// Configures a child daemon to run independently of the invoking terminal, and of whoever reads its output.
#[cfg(windows)]
pub fn configure_detached(command: &mut std::process::Command) {
    use std::os::windows::process::CommandExt as _;

    keep_output_from_daemons();
    command.creation_flags(windows::CREATE_NEW_PROCESS_GROUP | windows::CREATE_NO_WINDOW);
}

#[cfg(unix)]
pub fn configure_detached(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt as _;

    command.process_group(0);
}

/// Keeps a console program from opening a console window on Windows, which it would when run by a program that has no
/// console, such as `agent-gui`.
#[cfg(windows)]
pub fn configure_hidden(command: &mut std::process::Command) {
    use std::os::windows::process::CommandExt as _;

    command.creation_flags(windows::CREATE_NO_WINDOW);
}

/// Keeps a console program from opening a console window on Windows, which it would when run by a program that has no
/// console, such as `agent-gui`.
#[cfg(unix)]
pub const fn configure_hidden(_command: &mut std::process::Command) {}

#[cfg(windows)]
mod windows {
    use windows_sys::Win32::{
        Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation},
        System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
    };

    pub(super) const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    pub(super) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    #[expect(
        unsafe_code,
        reason = "whether a handle is inherited is only reachable through the Windows API"
    )]
    pub(super) fn stop_inheriting_standard_handles() {
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: both calls only take a handle by value. A process without the handle gets null or an invalid
            // handle back, which SetHandleInformation refuses, and there is nothing to stop inheriting then.
            unsafe {
                SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::{
        process::{Command, Stdio},
        time::Duration,
    };

    use tokio::io::AsyncBufReadExt as _;

    /// Set when this test runs as another program: [`STARTER`] or [`UPDATER`].
    const ROLE: &str = "AGENT_TEST_DETACHED_ROLE";
    /// Starts the daemon.
    const STARTER: &str = "starter";
    /// Runs the starter with its own output, as `agentctl self update` runs the target release's agentctl.
    const UPDATER: &str = "updater";
    /// Runs only the test below.
    const THIS_TEST: [&str; 3] = [
        "--exact",
        "local::process::windows_tests::a_detached_program_does_not_keep_its_starters_output_open",
        "--nocapture",
    ];
    const STARTED: &str = "started ";
    const SHARED: &str = "shared-output";

    #[tokio::test]
    async fn a_detached_program_does_not_keep_its_starters_output_open() {
        let role = std::env::var(ROLE).ok();
        if role.as_deref() == Some(UPDATER) {
            super::keep_output_from_daemons();
            let starter = Command::new(std::env::current_exe().expect("this test"))
                .args(THIS_TEST)
                .env(ROLE, STARTER)
                .status();
            assert!(starter.expect("run the starter").success());
            return;
        }
        if role.is_some() {
            let mut daemon = Command::new("ping");
            daemon
                .args(["-n", "60", "127.0.0.1"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            super::configure_detached(&mut daemon);
            #[expect(clippy::zombie_processes, reason = "the daemon outlives the program that starts it")]
            let daemon = daemon.spawn().expect("start the daemon");
            println!("{STARTED}{}", daemon.id());
            let echo = Command::new("cmd").args(["/c", "echo", SHARED]).status();
            assert!(echo.expect("run echo").success());
            return;
        }
        for role in [STARTER, UPDATER] {
            output_ends_before_the_daemon(role).await;
        }
    }

    /// Reads the output of this test run as `role`, and checks that it ends while the daemon still runs.
    async fn output_ends_before_the_daemon(role: &str) {
        let mut starter = tokio::process::Command::new(std::env::current_exe().expect("this test"))
            .args(THIS_TEST)
            .env(ROLE, role)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the starter");
        let mut lines = tokio::io::BufReader::new(starter.stdout.take().expect("piped output")).lines();
        let mut read = Vec::new();
        // The daemon runs for a minute, so output that ends well before that was not held open by it.
        let ended = tokio::time::timeout(Duration::from_secs(20), async {
            while let Ok(Some(line)) = lines.next_line().await {
                read.push(line);
            }
        })
        .await
        .is_ok();
        let daemon = read
            .iter()
            .find_map(|line| line.strip_prefix(STARTED))
            .map(str::to_owned);
        if let Some(daemon) = &daemon {
            let _ = Command::new("taskkill").args(["/F", "/PID", daemon]).output();
        }
        let _ = starter.wait().await;
        assert!(daemon.is_some(), "the {role} started no daemon: {read:?}");
        assert!(
            read.iter().any(|line| line.trim() == SHARED),
            "a program that shares the {role}'s output wrote nothing: {read:?}"
        );
        assert!(ended, "the daemon kept the {role}'s output open");
    }
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn detached_child_owns_its_process_group() {
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "ps -o pgid= -p $$"])
            .stdout(std::process::Stdio::piped());
        super::configure_detached(&mut command);
        let child = command.spawn().expect("child");
        let pid = child.id();
        let output = child.wait_with_output().expect("child output");
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout)
                .expect("UTF-8")
                .trim()
                .parse::<u32>()
                .expect("process group"),
            pid
        );
    }
}
