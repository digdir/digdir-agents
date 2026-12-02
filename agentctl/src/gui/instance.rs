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
/// The code in the GUI's answer, a 422 as `{"error": …, "code": …}`, when it refuses to stop, so that a refusal is told
/// from whatever else answers on the port.
pub const STOP_REFUSED: &str = "stopRefused";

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
            .await
            .map_err(Error::from)?
            .json::<Handoff>()
            .await
            .map_err(|_| busy())?
            .handoff;
        Ok(page_url(port, &handoff))
    }

    /// Sends the control token to `path` on the GUI this record names.
    async fn request(&self, path: &str) -> Result<reqwest::Response, Unanswered> {
        let (Some(port), Some(control)) = (self.port, self.control.as_deref()) else {
            return Err(Unanswered::NoGui);
        };
        let response = reqwest::Client::builder()
            .no_proxy()
            .timeout(CONTROL_TIMEOUT)
            .build()
            .map_err(|_| Unanswered::NoGui)?
            .post(format!("http://127.0.0.1:{port}{path}"))
            .header(CONTROL_HEADER, control)
            .send()
            .await
            .map_err(|_| Unanswered::NoGui)?;
        // The GUI refuses with a 422 that carries its reason and its code. Anything else that is not a success is not
        // the GUI that holds the home, such as a GUI with another token, or another program that has the port the
        // record still names while a new GUI starts.
        if response.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
            #[derive(Deserialize)]
            struct Refusal {
                error: String,
                code: Option<String>,
            }
            return Err(match response.json::<Refusal>().await {
                Ok(refusal) if refusal.code.as_deref() == Some(STOP_REFUSED) => Unanswered::Refused(refusal.error),
                _ => Unanswered::NoGui,
            });
        }
        response.error_for_status().map_err(|_| Unanswered::NoGui)
    }
}

/// Why the GUI a record names did not do what it was asked.
enum Unanswered {
    /// No GUI that has the record's token answered: it is starting, it has gone, or an update holds the home.
    NoGui,
    /// The GUI that holds the home refused, and why.
    Refused(String),
}

impl From<Unanswered> for Error {
    fn from(unanswered: Unanswered) -> Self {
        match unanswered {
            Unanswered::NoGui => busy(),
            Unanswered::Refused(reason) => Self::Daemon(reason),
        }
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

    /// Records that this process serves on `port`, which it has bound, and the token it accepts there. A GUI an update
    /// stopped to restart is running again then, so this forgets that.
    ///
    /// # Errors
    ///
    /// Returns an error when the record cannot be written.
    pub fn record(&self, port: u16) -> Result<(), Error> {
        // Before the token is out, so that nothing can have asked this GUI to stop yet, and the note removed is an
        // earlier GUI's. It goes back when the record cannot be written, since this GUI then does not serve the home. A
        // note left behind makes a later update start a GUI, which finds this one serving and exits.
        let restart = self.path.with_file_name(RESTART);
        let noted = std::fs::remove_file(&restart).is_ok();
        let recorded = write(
            &self.path,
            &Record {
                port: Some(port),
                control: Some(self.control.clone()),
            },
        );
        if recorded.is_err() && noted {
            let _ = std::fs::write(&restart, []);
        }
        recorded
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

/// The file that says an update stopped the home's GUI, which the GUI writes before it agrees to stop, and which stays
/// until a GUI serves the home again. It outlives an update that is interrupted, and a GUI that one update starts
/// again but that exits because another update holds the home, so whichever update ends last starts the GUI. Only the
/// GUI writes it, so an update whose request failed cannot remove what another update's request left.
const RESTART: &str = "gui.restart";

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
    // Until this GUI listens, the record keeps the last GUI's port, for the next GUI to try if this one never listens,
    // and no token, since whatever has that port now must not be sent this GUI's. `record` publishes both together.
    write(
        &instance.path,
        &Record {
            port: instance.previous_port,
            control: None,
        },
    )?;
    Ok(Claim::Claimed(instance))
}

/// Stops the GUI that serves `home`, if one does, and holds the home's GUI lock until the result is dropped. A GUI it
/// stops has noted that for [`restart_pending`].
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
    // The token of the last GUI that agreed to stop. Another GUI can take the lock between two looks, and is asked too.
    let mut acknowledged: Option<String> = None;
    loop {
        match lock.try_lock() {
            Ok(()) => {
                // A GUI started meanwhile finds the lock held and no token, and says to try again.
                let port = read(&path).and_then(|record| record.port);
                write(&path, &Record { port, control: None })?;
                return Ok(Held {
                    _lock: lock,
                    stopped: acknowledged.is_some(),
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
        // Only the GUI that holds the lock accepts the token in the record, which it writes once it listens. A GUI that
        // refuses says why, which ends the update before it changed anything.
        if let Some(record) = read(&path)
            && let Some(control) = record.control.clone()
            && acknowledged.as_ref() != Some(&control)
        {
            match record.request(CONTROL_STOP_PATH).await {
                Ok(_) => acknowledged = Some(control),
                Err(Unanswered::Refused(reason)) => {
                    return Err(Error::Daemon(format!("agent-gui would not stop: {reason}")));
                }
                Err(Unanswered::NoGui) => {}
            }
        }
        tokio::time::sleep(STOP_POLL).await;
    }
}

/// Notes, for the GUI that serves `home`, that it agreed to stop for an update, which starts it again. The GUI calls it
/// before it agrees, and refuses when it fails, so that it never stops without the note.
///
/// # Errors
///
/// Returns an error when the note cannot be written.
pub fn note_restart(home: &ControlPlaneHome) -> Result<(), Error> {
    std::fs::write(home.path().join(RESTART), [])?;
    Ok(())
}

/// Whether an update stopped the home's GUI and no GUI has served the home since. An update that resumes after an
/// interruption finds what the interrupted run stopped.
#[must_use]
pub fn restart_pending(home: &ControlPlaneHome) -> bool {
    home.path().join(RESTART).exists()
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

    /// Claims `home` once the lock its last holder dropped is free. A process another test starts holds a copy of every
    /// open file from when it is created until it runs its program, the lock among them, so the lock can stay held for
    /// a moment after it is dropped.
    fn claim_once_free(home: &ControlPlaneHome) -> Instance {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match claim(home).expect("claim") {
                Claim::Claimed(instance) => return instance,
                Claim::Running(_) if Instant::now() < deadline => std::thread::sleep(STOP_POLL),
                Claim::Running(record) => panic!("the lock stays held: {record:?}"),
            }
        }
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
                control: None
            },
            "no token before the GUI listens"
        );
        first.record(4321).expect("record");
        let Claim::Running(found) = claim(&home).expect("claim") else {
            panic!("the first GUI still holds the home");
        };
        assert_eq!(
            found,
            Record {
                port: Some(4321),
                control: Some(first.control().to_owned())
            },
            "the token comes with the port the GUI bound"
        );

        let control = first.control().to_owned();
        drop(first);
        let next = claim_once_free(&home);
        assert_eq!(next.previous_port(), Some(4321));
        assert_ne!(next.control(), control, "each GUI has a token of its own");
        let Claim::Running(starting) = claim(&home).expect("claim") else {
            panic!("the next GUI holds the home");
        };
        assert_eq!(
            starting,
            Record {
                port: Some(4321),
                control: None
            },
            "the last GUI's port, which another program may have now, gets no token"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_update_holds_the_home_even_when_no_gui_runs() {
        let (_directory, home) = home();
        let held = stop(&home).await.expect("stop");
        assert!(!held.stopped);
        assert!(!restart_pending(&home), "nothing to start again");
        let Claim::Running(record) = claim(&home).expect("claim") else {
            panic!("no GUI starts while the update holds the home");
        };
        assert!(
            record.page_url().await.is_err(),
            "a GUI started meanwhile has nothing to open"
        );
        drop(held);
        claim_once_free(&home);
    }

    /// A stand-in for a GUI, which is killed when the test ends, however it ends.
    #[cfg(unix)]
    struct StandIn(std::process::Child);

    #[cfg(unix)]
    impl Drop for StandIn {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(unix)]
    impl std::ops::Deref for StandIn {
        type Target = std::process::Child;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    #[cfg(unix)]
    impl std::ops::DerefMut for StandIn {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.0
        }
    }

    /// A process that holds the home as a GUI does. Asked to stop with `exits`, it does. Asked with `stays`, as the GUI
    /// that held the home before it would be, it agrees and keeps running. Either way it notes its restart first, as the
    /// GUI does, and refuses with the reason when it cannot, and then creates `asked`.
    #[cfg(unix)]
    fn gui(home: &ControlPlaneHome, exits: &str, stays: &str, asked: &Path) -> (StandIn, u16) {
        use std::io::BufRead as _;

        let mut child = StandIn(
            std::process::Command::new("python3")
                .args([
                    "-I",
                    "-c",
                    "import fcntl, http.server, json, os, sys\n\
                 lock = open(sys.argv[1], 'a')\n\
                 fcntl.flock(lock, fcntl.LOCK_EX)\n\
                 class Handler(http.server.BaseHTTPRequestHandler):\n\
                 \x20   def do_POST(self):\n\
                 \x20       given = self.headers.get(sys.argv[4]) if self.path == sys.argv[3] else None\n\
                 \x20       known = given is not None and given in (sys.argv[2], sys.argv[5])\n\
                 \x20       if known:\n\
                 \x20           try:\n\
                 \x20               open(sys.argv[7], 'w').close()\n\
                 \x20           except OSError as error:\n\
                 \x20               body = json.dumps({'error': str(error), 'code': 'stopRefused'}).encode()\n\
                 \x20               self.send_response(422)\n\
                 \x20               self.send_header('Content-Type', 'application/json')\n\
                 \x20               self.end_headers()\n\
                 \x20               self.wfile.write(body)\n\
                 \x20               return\n\
                 \x20           open(sys.argv[6], 'w').close()\n\
                 \x20       self.send_response(200 if known else 401)\n\
                 \x20       self.end_headers()\n\
                 \x20       self.wfile.flush()\n\
                 \x20       if known and given == sys.argv[2]:\n\
                 \x20           os._exit(0)\n\
                 \x20   def log_message(self, *arguments):\n\
                 \x20       pass\n\
                 server = http.server.HTTPServer(('127.0.0.1', 0), Handler)\n\
                 print(server.server_address[1], flush=True)\n\
                 server.serve_forever()",
                ])
                .arg(home.path().join("gui.lock"))
                .arg(exits)
                .arg(CONTROL_STOP_PATH)
                .arg(CONTROL_HEADER)
                .arg(stays)
                .arg(asked)
                .arg(home.path().join(RESTART))
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("a process standing in for the GUI"),
        );
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().expect("output"))
            .read_line(&mut line)
            .expect("its port");
        let port = line.trim().parse().expect("a port");
        (child, port)
    }

    /// A GUI that holds the home and exits when asked with `control`.
    #[cfg(unix)]
    fn running_gui(home: &ControlPlaneHome, control: &str) -> (StandIn, u16) {
        gui(home, control, control, &home.path().join("asked"))
    }

    /// Records that a GUI with `control` listens on `port`, as the GUI does.
    #[cfg(unix)]
    fn publish(home: &ControlPlaneHome, port: u16, control: &str) {
        let record = Record {
            port: Some(port),
            control: Some(control.into()),
        };
        write(&home.path().join("gui.json"), &record).expect("record");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn an_update_asks_again_when_another_gui_holds_the_home() {
        let (directory, home) = home();
        home.prepare().expect("home");
        let asked = directory.path().join("asked");
        // One stand-in plays both: the GUI the update asks first, which agrees and goes, and the GUI that takes the
        // home before the update looks again, with a token of its own.
        let (mut gui, port) = gui(&home, "second", "first", &asked);
        publish(&home, port, "first");

        let stopping = tokio::spawn({
            let home = home.clone();
            async move { stop_within(&home, Duration::from_secs(10)).await }
        });
        common::blocking::run("the second GUI taking the home", {
            let home = home.clone();
            move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !asked.exists() && Instant::now() < deadline {
                    std::thread::sleep(STOP_POLL);
                }
                assert!(asked.exists(), "the update asked the first GUI");
                publish(&home, port, "second");
            }
        })
        .await
        .expect("the second GUI took the home");

        let held = stopping.await.expect("stop ran");
        let exited = gui.try_wait().expect("the stand-in");
        assert!(held.expect("the update holds the home").stopped);
        assert!(
            exited.is_some_and(|status| status.success()),
            "the second GUI was asked to stop too"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn an_update_stops_the_gui_that_holds_the_lock() {
        let (_directory, home) = home();
        home.prepare().expect("home");
        let (mut gui, port) = running_gui(&home, "token");
        publish(&home, port, "token");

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
        // As an update that was interrupted once it had stopped the GUI, or another update, finds it.
        assert!(
            restart_pending(&home),
            "the stopped GUI is remembered beyond the update's lock"
        );
        let next = claim_once_free(&home);
        assert!(restart_pending(&home), "until a GUI serves the home");
        next.record(port).expect("record");
        assert!(!restart_pending(&home));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_gui_that_refuses_to_stop_says_why_at_once() {
        let (directory, home) = home();
        home.prepare().expect("home");
        let asked = directory.path().join("asked");
        let (mut gui, port) = gui(&home, "token", "token", &asked);
        publish(&home, port, "token");
        // A folder where the note goes, which the GUI cannot write over, as on a full disk.
        std::fs::create_dir(home.path().join(RESTART)).expect("in the way");

        let started = Instant::now();
        let error = stop_within(&home, Duration::from_secs(10)).await.expect_err("refused");

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "without waiting for the timeout"
        );
        assert!(error.to_string().contains("agent-gui would not stop: "), "{error}");
        assert!(!asked.exists(), "the GUI did not agree");
        assert!(gui.try_wait().expect("the stand-in").is_none(), "it still runs");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn another_program_answering_on_the_port_is_no_refusal() {
        use std::io::BufRead as _;

        let (_directory, home) = home();
        home.prepare().expect("home");
        // Holds the home as a starting GUI does, while the record still names a port that another program answers on,
        // with a 422 of its own.
        let mut other = StandIn(
            std::process::Command::new("python3")
                .args([
                    "-I",
                    "-c",
                    "import fcntl, http.server, sys\n\
                     lock = open(sys.argv[1], 'a')\n\
                     fcntl.flock(lock, fcntl.LOCK_EX)\n\
                     class Handler(http.server.BaseHTTPRequestHandler):\n\
                     \x20   def do_POST(self):\n\
                     \x20       self.send_response(422)\n\
                     \x20       self.send_header('Content-Type', 'application/json')\n\
                     \x20       self.end_headers()\n\
                     \x20       self.wfile.write(b'{\"error\": \"not here\"}')\n\
                     \x20   def log_message(self, *arguments):\n\
                     \x20       pass\n\
                     server = http.server.HTTPServer(('127.0.0.1', 0), Handler)\n\
                     print(server.server_address[1], flush=True)\n\
                     server.serve_forever()",
                ])
                .arg(home.path().join("gui.lock"))
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("another program"),
        );
        let mut line = String::new();
        std::io::BufReader::new(other.stdout.take().expect("output"))
            .read_line(&mut line)
            .expect("its port");
        publish(&home, line.trim().parse().expect("a port"), "a token");

        let error = stop_within(&home, Duration::from_secs(1))
            .await
            .expect_err("nothing stopped");

        assert!(error.to_string().contains("did not stop"), "it kept looking: {error}");
    }

    #[test]
    fn a_gui_that_cannot_record_itself_leaves_the_restart_noted() {
        let (_directory, home) = home();
        let Claim::Claimed(instance) = claim(&home).expect("claim") else {
            panic!("nothing else serves a new home");
        };
        note_restart(&home).expect("note");
        // A folder where the record goes, which it cannot be renamed over.
        std::fs::remove_file(home.path().join("gui.json")).expect("record");
        std::fs::create_dir(home.path().join("gui.json")).expect("in the way");

        assert!(instance.record(4321).is_err());
        assert!(
            restart_pending(&home),
            "the GUI that failed to start does not take the note with it"
        );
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
        // As another update's request left it, which a request that fails must not take away.
        note_restart(&home).expect("note");

        assert!(stop_within(&home, Duration::from_secs(1)).await.is_err());
        assert!(restart_pending(&home), "the note stays");

        assert!(gui.try_wait().expect("the stand-in").is_none(), "it still runs");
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
