//! The one GUI that serves a control-plane home, how another program opens its page, and stopping it for an update.
//!
//! The GUI holds `gui.lock` in the home while it runs, and records in `gui.json` its port and a control token. Another
//! program of the same person, which can read the record, sends the token to the GUI to have it make a handoff that
//! opens its page, or to have it stop. A second GUI started for the same home finds the lock held and opens the first
//! one's page that way.
//!
//! Only the GUI that wrote the token accepts it, so a record a GUI left behind when it quit, which the next GUI replaces
//! a moment after it takes the lock, reaches nothing. Nothing is stopped by its process number, which the system may
//! have given another program by then.
//!
//! A page opens with a handoff rather than with the secret the page then uses, because the browser gets the URL on its
//! command line, which other users of the machine may read. A handoff works once, and for a minute, and the page
//! trades it for the secret. Each GUI makes a secret of its own, so the secret a page sends while it reconnects opens
//! nothing for whoever listens on the port after the GUI is gone.

use std::{
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use rand_core::{OsRng, RngCore as _};
use serde::{Deserialize, Serialize};

use crate::{Error, local::home::ControlPlaneHome};

/// Set for `agentctl self update` when the GUI starts it, so that the GUI the update starts again opens the browser.
pub const OPEN_AFTER_UPDATE: &str = "AGENT_GUI_OPEN_AFTER_UPDATE";
/// The header that carries the control token.
pub const CONTROL_HEADER: &str = "x-agent-gui-control";
/// Where the GUI makes a handoff for another program, which it answers as `{"handoff": …}`.
pub const CONTROL_HANDOFF_PATH: &str = "/api/v1/control/handoff";
/// Where the GUI is asked to stop.
pub const CONTROL_STOP_PATH: &str = "/api/v1/control/stop";

/// How long [`stop`] waits for a GUI to exit.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// How often [`stop`] looks whether the GUI has exited.
const STOP_POLL: Duration = Duration::from_millis(100);
/// How long a request to the GUI may take. It answers on this machine, at once.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);

/// What a running GUI records about itself.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    /// The port on 127.0.0.1, once the GUI listens, or the one the last GUI listened on.
    pub port: Option<u16>,
    /// The token the GUI accepts from another program, or none while no GUI can be reached, as while an update holds
    /// the home.
    pub control: Option<String>,
}

impl Record {
    /// Asks the GUI this record names for a handoff, and returns the URL that opens its page with it.
    ///
    /// # Errors
    ///
    /// Returns why the GUI could not be asked, such as while it starts or while an update holds the home.
    pub async fn page_url(&self) -> Result<String, Error> {
        #[derive(Deserialize)]
        struct Handoff {
            handoff: String,
        }
        let port = self.port.ok_or_else(busy)?;
        let handoff = self
            .request(CONTROL_HANDOFF_PATH)
            .await?
            .json::<Handoff>()
            .await
            .map_err(|_| busy())?
            .handoff;
        Ok(page_url(port, &handoff))
    }

    /// Sends the control token to `path` on the GUI this record names.
    async fn request(&self, path: &str) -> Result<reqwest::Response, Error> {
        let (Some(port), Some(control)) = (self.port, self.control.as_deref()) else {
            return Err(busy());
        };
        reqwest::Client::builder()
            .no_proxy()
            .timeout(CONTROL_TIMEOUT)
            .build()
            .map_err(|error| Error::Daemon(format!("cannot reach agent-gui: {error}")))?
            .post(format!("http://127.0.0.1:{port}{path}"))
            .header(CONTROL_HEADER, control)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| busy())
    }
}

/// Why a GUI that holds the home cannot be asked anything: it is starting, or an update holds the home.
fn busy() -> Error {
    Error::Daemon("agent-gui is starting, or agentctl is updating. Open agentctl again in a moment".into())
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
    /// Something else holds it, as its record says: another GUI, or an update.
    Running(Record),
}

/// This process's claim on serving the home. Dropping it lets another GUI serve the home.
#[derive(Debug)]
pub struct Instance {
    _lock: File,
    path: PathBuf,
    previous_port: Option<u16>,
    control: String,
}

impl Instance {
    /// The port the last GUI served on, which this one tries first, so that an address someone kept still works.
    #[must_use]
    pub const fn previous_port(&self) -> Option<u16> {
        self.previous_port
    }

    /// The token this GUI accepts from another program.
    #[must_use]
    pub fn control(&self) -> &str {
        &self.control
    }

    /// Records that this process serves on `port`.
    ///
    /// # Errors
    ///
    /// Returns an error when the record cannot be written.
    pub fn record(&self, port: u16) -> Result<(), Error> {
        write(
            &self.path,
            &Record {
                port: Some(port),
                control: Some(self.control.clone()),
            },
        )
    }
}

/// Writes `record` to `path`, readable by its owner only, in one step.
fn write(path: &Path, record: &Record) -> Result<(), Error> {
    let partial = path.with_extension("json.partial");
    std::fs::write(&partial, serde_json::to_vec(record)?)?;
    crate::local::home::secure_file(&partial)?;
    std::fs::rename(&partial, path)?;
    Ok(())
}

/// The home's GUI lock, which an update holds from before it switches releases until it ends, so that no GUI starts
/// meanwhile from the release it replaces.
#[derive(Debug)]
pub struct Held {
    _lock: File,
    /// Whether a GUI served the home and was stopped, so the update starts one again.
    pub stopped: bool,
}

/// Claims serving `home` for this process, or finds what holds it.
///
/// # Errors
///
/// Returns an error when the home cannot be prepared or locked.
pub fn claim(home: &ControlPlaneHome) -> Result<Claim, Error> {
    let lock = lock_file(home)?;
    let path = home.path().join("gui.json");
    let recorded = read(&path);
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Ok(Claim::Running(recorded.unwrap_or(Record {
                port: None,
                control: None,
            })));
        }
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    let instance = Instance {
        _lock: lock,
        path,
        previous_port: recorded.and_then(|record| record.port),
        control: fresh_token(),
    };
    // The record carries this GUI's token from the moment it holds the lock, with the last GUI's port, so the next GUI
    // still finds that port if this one never listens.
    write(
        &instance.path,
        &Record {
            port: instance.previous_port,
            control: Some(instance.control.clone()),
        },
    )?;
    Ok(Claim::Claimed(instance))
}

/// Stops the GUI that serves `home`, if one does, and holds the home's GUI lock until the result is dropped.
///
/// # Errors
///
/// Returns an error when the lock cannot be tried, or a GUI still holds it after ten seconds.
pub async fn stop(home: &ControlPlaneHome) -> Result<Held, Error> {
    stop_within(home, STOP_TIMEOUT).await
}

async fn stop_within(home: &ControlPlaneHome, timeout: Duration) -> Result<Held, Error> {
    let lock = lock_file(home)?;
    let path = home.path().join("gui.json");
    let deadline = Instant::now() + timeout;
    let mut asked = false;
    loop {
        match lock.try_lock() {
            Ok(()) => {
                // A GUI started meanwhile finds the lock held and no token, and says to try again.
                let port = read(&path).and_then(|record| record.port);
                write(&path, &Record { port, control: None })?;
                return Ok(Held {
                    _lock: lock,
                    stopped: asked,
                });
            }
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        if Instant::now() >= deadline {
            return Err(Error::Daemon(format!(
                "agent-gui did not stop within {} seconds",
                timeout.as_secs()
            )));
        }
        // Only the GUI that holds the lock accepts the token in the record, once it has written it and listens.
        if !asked && let Some(record) = read(&path) {
            asked = record.request(CONTROL_STOP_PATH).await.is_ok();
        }
        tokio::time::sleep(STOP_POLL).await;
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

/// 256 random bits, as hex.
fn fresh_token() -> String {
    let mut bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut bytes);
    common::hex::encode(&bytes)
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
    fn a_second_gui_finds_the_first_and_the_next_tries_its_port() {
        let (_directory, home) = home();
        let Claim::Claimed(first) = claim(&home).expect("claim") else {
            panic!("nothing else serves a new home");
        };
        assert_eq!(first.previous_port(), None);
        let Claim::Running(starting) = claim(&home).expect("claim") else {
            panic!("the first GUI holds the home");
        };
        assert_eq!(
            starting,
            Record {
                port: None,
                control: Some(first.control().to_owned())
            },
            "the record carries the token of the GUI that holds the lock before it listens"
        );
        first.record(4321).expect("record");
        let Claim::Running(found) = claim(&home).expect("claim") else {
            panic!("the first GUI still holds the home");
        };
        assert_eq!(found.port, Some(4321));

        let control = first.control().to_owned();
        drop(first);
        let Claim::Claimed(next) = claim(&home).expect("claim") else {
            panic!("the first GUI let go");
        };
        assert_eq!(next.previous_port(), Some(4321));
        assert_ne!(next.control(), control, "each GUI has a token of its own");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_update_holds_the_home_even_when_no_gui_runs() {
        let (_directory, home) = home();
        let held = stop(&home).await.expect("stop");
        assert!(!held.stopped);
        let Claim::Running(record) = claim(&home).expect("claim") else {
            panic!("no GUI starts while the update holds the home");
        };
        assert!(
            record.page_url().await.is_err(),
            "a GUI started meanwhile has nothing to open"
        );
        drop(held);
        assert!(matches!(claim(&home).expect("claim"), Claim::Claimed(_)));
    }

    /// A process that holds the home as a GUI does, and stops when asked with `control`, until the test ends.
    #[cfg(unix)]
    fn running_gui(home: &ControlPlaneHome, control: &str) -> (std::process::Child, u16) {
        use std::io::BufRead as _;

        let mut child = std::process::Command::new("python3")
            .args([
                "-I",
                "-c",
                "import fcntl, http.server, os, sys\n\
                 lock = open(sys.argv[1], 'a')\n\
                 fcntl.flock(lock, fcntl.LOCK_EX)\n\
                 class Handler(http.server.BaseHTTPRequestHandler):\n\
                 \x20   def do_POST(self):\n\
                 \x20       stop = self.path == sys.argv[3] and self.headers.get(sys.argv[4]) == sys.argv[2]\n\
                 \x20       self.send_response(200 if stop else 401)\n\
                 \x20       self.end_headers()\n\
                 \x20       self.wfile.flush()\n\
                 \x20       if stop:\n\
                 \x20           os._exit(0)\n\
                 \x20   def log_message(self, *arguments):\n\
                 \x20       pass\n\
                 server = http.server.HTTPServer(('127.0.0.1', 0), Handler)\n\
                 print(server.server_address[1], flush=True)\n\
                 server.serve_forever()",
            ])
            .arg(home.path().join("gui.lock"))
            .arg(control)
            .arg(CONTROL_STOP_PATH)
            .arg(CONTROL_HEADER)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("a process standing in for the GUI");
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().expect("output"))
            .read_line(&mut line)
            .expect("its port");
        let port = line.trim().parse().expect("a port");
        (child, port)
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn an_update_stops_the_gui_that_holds_the_lock() {
        let (_directory, home) = home();
        home.prepare().expect("home");
        let (mut gui, port) = running_gui(&home, "token");
        let record = Record {
            port: Some(port),
            control: Some("token".into()),
        };
        write(&home.path().join("gui.json"), &record).expect("record");

        let held = stop(&home).await.expect("stopped");

        assert!(held.stopped);
        assert!(
            gui.wait().expect("the stand-in exited").success(),
            "it stopped when asked"
        );
        let Claim::Running(record) = claim(&home).expect("claim") else {
            panic!("no GUI serves the home while the update holds it");
        };
        assert_eq!(
            record,
            Record {
                port: Some(port),
                control: None
            }
        );
        drop(held);
        assert!(matches!(claim(&home).expect("claim"), Claim::Claimed(_)));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_record_another_gui_left_behind_stops_nothing() {
        let (_directory, home) = home();
        home.prepare().expect("home");
        let (mut gui, port) = running_gui(&home, "the token of the GUI that holds the lock");
        // As the record of a GUI that quit reads while the next one has the lock but has not replaced it yet.
        let left = Record {
            port: Some(port),
            control: Some("the token of a GUI that quit".into()),
        };
        write(&home.path().join("gui.json"), &left).expect("record");

        assert!(stop_within(&home, Duration::from_secs(1)).await.is_err());

        assert!(gui.try_wait().expect("the stand-in").is_none(), "it still runs");
        gui.kill().expect("stop the stand-in");
        gui.wait().expect("the stand-in exited");
    }

    #[cfg(unix)]
    #[test]
    fn the_record_is_for_its_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_directory, home) = home();
        let Claim::Claimed(instance) = claim(&home).expect("claim") else {
            panic!("nothing else serves a new home");
        };
        instance.record(4321).expect("record");
        let mode = std::fs::metadata(home.path().join("gui.json"))
            .expect("record")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
