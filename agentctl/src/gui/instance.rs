//! The one GUI that serves a control-plane home, how another program opens its page, and stopping it for an update.
//!
//! The GUI holds `gui.lock` in the home while it runs, and records in `gui.json` its process, its port and a handoff
//! that opens its page once. A second GUI started for the same home finds the lock held and opens the first one's page
//! with that handoff.
//!
//! A page opens with a handoff rather than with the secret the page then uses, because the browser gets the URL on its
//! command line, which other users of the machine may read. A handoff works once, and the page trades it for the
//! secret, so one read from a command line has already been used. Each GUI makes a secret of its own, so the secret a
//! page sends while it reconnects opens nothing for whoever listens on the port after the GUI is gone.

use std::{
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{Error, local::home::ControlPlaneHome};

/// Set for `agentctl self update` when the GUI starts it, so that the GUI the update starts again opens the browser.
pub const OPEN_AFTER_UPDATE: &str = "AGENT_GUI_OPEN_AFTER_UPDATE";

/// How long [`stop`] waits for a GUI to exit.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// How often [`stop`] looks whether the GUI has exited.
const STOP_POLL: Duration = Duration::from_millis(100);

/// What a running GUI records about itself.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    /// The GUI's process.
    pub process: u32,
    /// The port on 127.0.0.1, once the GUI listens.
    pub port: Option<u16>,
    /// A handoff that opens the page once, which the GUI replaces when it is used.
    pub handoff: Option<String>,
}

impl Record {
    /// The URL that opens the page, once the GUI listens.
    #[must_use]
    pub fn url(&self) -> Option<String> {
        Some(page_url(self.port?, self.handoff.as_deref()?))
    }
}

/// The URL that opens the page of the GUI on `port` with `handoff`, in the fragment, which a browser never sends to a
/// server.
#[must_use]
pub fn page_url(port: u16, handoff: &str) -> String {
    format!("http://127.0.0.1:{port}/#handoff={handoff}")
}

/// The GUI that holds the home: this process, or another one already running.
#[derive(Debug)]
pub enum Claim {
    /// This process serves the home.
    Claimed(Instance),
    /// Another GUI serves it, as its record says.
    Running(Record),
}

/// This process's claim on serving the home. Dropping it lets another GUI serve the home.
#[derive(Debug)]
pub struct Instance {
    _lock: File,
    path: PathBuf,
    previous_port: Option<u16>,
}

impl Instance {
    /// The port the last GUI served on, which this one tries first, so that an address someone kept still works.
    #[must_use]
    pub const fn previous_port(&self) -> Option<u16> {
        self.previous_port
    }

    /// Records that this process serves on `port`, and that `handoff` opens its page. Call it again with the next
    /// handoff once one is used.
    ///
    /// # Errors
    ///
    /// Returns an error when the record cannot be written.
    pub fn record(&self, port: u16, handoff: &str) -> Result<(), Error> {
        write(
            &self.path,
            &Record {
                process: std::process::id(),
                port: Some(port),
                handoff: Some(handoff.to_owned()),
            },
        )
    }
}

/// Writes `record` to `path`, readable by its owner only, in one step.
///
/// # Errors
///
/// Returns an error when the record cannot be written.
pub fn write(path: &Path, record: &Record) -> Result<(), Error> {
    let partial = path.with_extension("json.partial");
    std::fs::write(&partial, serde_json::to_vec(record)?)?;
    crate::local::home::secure_file(&partial)?;
    std::fs::rename(&partial, path)?;
    Ok(())
}

/// The lock of a GUI that [`stop`] stopped. Holding it keeps another GUI from serving the home, and from running the
/// release an update replaces, until it is dropped.
#[derive(Debug)]
pub struct Stopped {
    _lock: File,
}

/// Claims serving `home` for this process, or finds the GUI that does.
///
/// # Errors
///
/// Returns an error when the home cannot be prepared or locked, or another GUI holds it without a record.
pub fn claim(home: &ControlPlaneHome) -> Result<Claim, Error> {
    let lock = lock_file(home)?;
    let path = home.path().join("gui.json");
    let recorded = read(&path);
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return recorded.map(Claim::Running).ok_or_else(|| {
                Error::Invalid(format!(
                    "another agent-gui serves {}, but {} does not say which",
                    home.path().display(),
                    path.display()
                ))
            });
        }
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    // The record names this process from the moment it holds the lock, so that `stop` never reads the last GUI's
    // process, which may be another program's by now, as this one's.
    write(
        &path,
        &Record {
            process: std::process::id(),
            port: None,
            handoff: None,
        },
    )?;
    Ok(Claim::Claimed(Instance {
        _lock: lock,
        path,
        previous_port: recorded.and_then(|record| record.port),
    }))
}

/// Stops the GUI that serves `home`, if one does, and waits for it to exit. Returns its lock when one did.
///
/// A GUI names its process in its record from the moment it holds the lock, and a stopped GUI's record is removed
/// while the lock is held, so the process stopped is the one holding the lock.
///
/// # Errors
///
/// Returns an error when the lock cannot be tried, the GUI could not be told to stop, or it still runs after ten
/// seconds.
pub fn stop(home: &ControlPlaneHome) -> Result<Option<Stopped>, Error> {
    let lock = lock_file(home)?;
    let path = home.path().join("gui.json");
    match lock.try_lock() {
        Ok(()) => return Ok(None),
        Err(std::fs::TryLockError::WouldBlock) => {}
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    // Another `stop` holds the lock of a GUI it stopped, and removed the record.
    let Some(record) = read(&path) else {
        return Ok(None);
    };
    terminate(record.process)?;
    let deadline = Instant::now() + STOP_TIMEOUT;
    while Instant::now() < deadline {
        if lock.try_lock().is_ok() {
            let _ = std::fs::remove_file(&path);
            return Ok(Some(Stopped { _lock: lock }));
        }
        std::thread::sleep(STOP_POLL);
    }
    Err(Error::Daemon(format!(
        "agent-gui (process {}) did not stop within {} seconds",
        record.process,
        STOP_TIMEOUT.as_secs()
    )))
}

#[cfg(unix)]
fn terminate(process: u32) -> Result<(), Error> {
    let status = std::process::Command::new("kill")
        .arg("-TERM")
        .arg(process.to_string())
        .stdin(std::process::Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::Daemon(format!(
            "could not stop agent-gui (process {process}): kill exited with {status}"
        )))
    }
}

#[cfg(windows)]
fn terminate(process: u32) -> Result<(), Error> {
    // A tray app has no window to ask to close.
    let status = std::process::Command::new("taskkill")
        .args(["/F", "/PID"])
        .arg(process.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::Daemon(format!(
            "could not stop agent-gui (process {process}): taskkill exited with {status}"
        )))
    }
}

fn lock_file(home: &ControlPlaneHome) -> Result<File, Error> {
    home.prepare()?;
    let path = home.path().join("gui.lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)?;
    crate::local::home::secure_file(&path)?;
    Ok(file)
}

fn read(path: &Path) -> Option<Record> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    fn home() -> (tempfile::TempDir, ControlPlaneHome) {
        let directory = tempfile::TempDir::new().expect("home");
        let home = ControlPlaneHome::resolve(Some(directory.path())).expect("home");
        (directory, home)
    }

    #[test]
    fn a_second_gui_opens_the_first_and_the_next_tries_its_port() {
        let (_directory, home) = home();
        let Claim::Claimed(first) = claim(&home).expect("claim") else {
            panic!("nothing else serves a new home");
        };
        assert_eq!(first.previous_port(), None);
        let Claim::Running(starting) = claim(&home).expect("claim") else {
            panic!("the first GUI holds the home");
        };
        assert_eq!(
            (starting.process, starting.url()),
            (std::process::id(), None),
            "the record names the GUI that holds the lock before it listens"
        );
        first.record(4321, "handoff").expect("record");

        let Claim::Running(found) = claim(&home).expect("claim") else {
            panic!("the first GUI still holds the home");
        };
        assert_eq!(found.url().as_deref(), Some("http://127.0.0.1:4321/#handoff=handoff"));

        drop(first);
        let Claim::Claimed(next) = claim(&home).expect("claim") else {
            panic!("the first GUI let go");
        };
        assert_eq!(next.previous_port(), Some(4321));
    }

    #[test]
    fn stopping_with_no_gui_running_does_nothing() {
        let (_directory, home) = home();
        assert!(stop(&home).expect("stop").is_none());
    }

    /// A process that holds the home as a GUI does, until it is stopped.
    #[cfg(unix)]
    fn running_gui(home: &ControlPlaneHome) -> std::process::Child {
        let lock = home.path().join("gui.lock");
        let held = home.path().join("held");
        let child = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import fcntl, sys, time\n\
                 lock = open(sys.argv[1], 'a')\n\
                 fcntl.flock(lock, fcntl.LOCK_EX)\n\
                 open(sys.argv[2], 'w').close()\n\
                 time.sleep(60)",
            ])
            .arg(&lock)
            .arg(&held)
            .spawn()
            .expect("a process standing in for the GUI");
        let record = Record {
            process: child.id(),
            port: Some(4321),
            handoff: Some("handoff".into()),
        };
        write(&home.path().join("gui.json"), &record).expect("record");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !held.exists() && Instant::now() < deadline {
            std::thread::sleep(STOP_POLL);
        }
        assert!(held.exists(), "the stand-in took the lock");
        child
    }

    #[cfg(unix)]
    #[test]
    fn an_update_stops_the_gui_another_process_runs() {
        let (_directory, home) = home();
        home.prepare().expect("home");
        let mut gui = running_gui(&home);
        assert!(matches!(claim(&home).expect("claim"), Claim::Running(_)));

        let stopped = stop(&home).expect("stopped").expect("a GUI ran");

        let status = gui.wait().expect("the stand-in exited");
        assert!(!status.success(), "it was told to stop: {status}");
        assert!(
            claim(&home).is_err(),
            "no GUI serves the home while the update holds it"
        );
        assert!(
            stop(&home).expect("stop").is_none(),
            "the stopped GUI's record is gone, so nothing stops its process again, which may be another program's"
        );
        drop(stopped);
        assert!(matches!(claim(&home).expect("claim"), Claim::Claimed(_)));
    }

    #[cfg(unix)]
    #[test]
    fn the_record_is_for_its_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_directory, home) = home();
        let Claim::Claimed(instance) = claim(&home).expect("claim") else {
            panic!("nothing else serves a new home");
        };
        instance.record(4321, "handoff").expect("record");
        let mode = std::fs::metadata(home.path().join("gui.json"))
            .expect("record")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
