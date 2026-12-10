//! Per-user storage paths, permissions, and single-daemon ownership.

use std::{
    env,
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
};

use crate::Error;

const ENVIRONMENT_VARIABLE: &str = "AGENT_HOME";

/// The most bytes a socket path can have: the size of `sun_path` in a socket address, less the
/// byte that Rust and socket2 keep for its terminating NUL.
#[cfg(target_vendor = "apple")]
const SOCKET_PATH_LIMIT: usize = 103;
#[cfg(not(target_vendor = "apple"))]
const SOCKET_PATH_LIMIT: usize = 107;

/// Root of one local agent control plane.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControlPlaneHome(PathBuf);

impl ControlPlaneHome {
    /// Resolves an explicit home, the environment override, or the per-user default.
    ///
    /// # Errors
    ///
    /// Returns an error when an absolute path or the per-user configuration directory cannot be resolved.
    pub fn resolve(configured: Option<&Path>) -> Result<Self, Error> {
        if let Some(path) = configured.filter(|path| !path.as_os_str().is_empty()) {
            return absolute(path).map(Self);
        }
        if let Some(path) = env::var_os(ENVIRONMENT_VARIABLE).filter(|value| !value.is_empty()) {
            return absolute(Path::new(&path)).map(Self);
        }
        default_home().map(Self)
    }

    /// Returns the resolved home path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Returns the fixed local API socket path.
    ///
    /// The socket lives in its own directory because Windows can leave a stale
    /// `AF_UNIX` socket file that cannot be deleted or rebound until reboot;
    /// recovery renames the directory aside, which works even then.
    #[must_use]
    pub fn socket_path(&self) -> PathBuf {
        self.0.join("run").join("agentd.sock")
    }

    /// Checks that agentd can listen on [`Self::socket_path`], which a socket address limits in
    /// length. agentd would otherwise fail to start with an error that does not name the home.
    ///
    /// # Errors
    ///
    /// Returns an error that names the socket path and the limit when the path is too long.
    pub fn check_socket_path(&self) -> Result<(), Error> {
        let path = self.socket_path();
        let length = path.as_os_str().len();
        if length <= SOCKET_PATH_LIMIT {
            return Ok(());
        }
        Err(Error::Invalid(format!(
            "agentd's socket path {} is {length} bytes, too long for agentd to listen on, since this host allows at most {SOCKET_PATH_LIMIT}. Use a home with a shorter path, with --home or {ENVIRONMENT_VARIABLE}",
            path.display()
        )))
    }

    /// Returns the path of agentd's settings, which it reads with
    /// [`DaemonConfig::load`](super::config::DaemonConfig::load).
    #[must_use]
    pub fn config_path(&self) -> PathBuf {
        self.0.join("agentd.toml")
    }

    /// Returns the daemon diagnostic log path used by automatic startup.
    #[must_use]
    pub fn daemon_log_path(&self) -> PathBuf {
        self.0.join("agentd.log")
    }

    /// Returns the directory holding SSH client configuration and key material.
    #[must_use]
    pub fn ssh_directory(&self) -> PathBuf {
        self.0.join("ssh")
    }

    /// Returns the durable marker requesting one post-upgrade session relaunch pass.
    #[must_use]
    pub fn pending_session_relaunch_path(&self) -> PathBuf {
        self.0.join("pending-session-relaunch.json")
    }

    /// Opens the automatic-start diagnostic log with user-only access.
    ///
    /// # Errors
    ///
    /// Returns an error when the log cannot be opened or secured.
    pub fn open_daemon_log(&self) -> Result<File, Error> {
        let path = self.daemon_log_path();
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        secure_file(&path)?;
        Ok(file)
    }

    /// Creates the home and restricts it to the current user.
    ///
    /// # Errors
    ///
    /// Returns an error when the directory cannot be created or secured.
    pub fn prepare(&self) -> Result<(), Error> {
        fs::create_dir_all(&self.0)?;
        secure_directory(&self.0)?;
        Ok(())
    }

    /// Acquires exclusive ownership of this control-plane home.
    ///
    /// # Errors
    ///
    /// Returns an error when the home cannot be prepared or another daemon owns its lock.
    pub fn acquire_lock(&self) -> Result<Lock, Error> {
        let file = self.lock_file()?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "control-plane home is already locked",
                )));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(Error::Io(error)),
        }
        Ok(Lock { file })
    }

    /// Blocks until the daemon that owns this home lets it go, then takes it.
    ///
    /// # Errors
    ///
    /// Returns an error when the home cannot be prepared or its lock cannot be waited for.
    pub fn wait_for_lock(&self) -> Result<Lock, Error> {
        let file = self.lock_file()?;
        file.lock()?;
        Ok(Lock { file })
    }

    fn lock_file(&self) -> Result<File, Error> {
        self.prepare()?;
        let path = self.0.join("agentd.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        secure_file(&path)?;
        Ok(file)
    }
}

/// Returns the current user's home directory as the host reports it.
///
/// This is the directory OpenSSH expands `~` to and where `~/.ssh/config`
/// lives; it is unrelated to the control-plane home, which may be relocated.
#[must_use]
pub fn user_home_directory() -> Option<PathBuf> {
    env::var_os(HOME_VARIABLE)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// The environment variable the host uses for the user's home directory.
const HOME_VARIABLE: &str = if cfg!(windows) { "USERPROFILE" } else { "HOME" };

/// Held exclusive process lock for one local control-plane home.
#[derive(Debug)]
pub struct Lock {
    file: File,
}

impl Drop for Lock {
    /// Unlocks the file before it is closed. The lock belongs to the open file, and a child that
    /// another thread is starting holds a copy of it until it runs its program, so closing alone
    /// would leave the home locked until then.
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn absolute(path: &Path) -> Result<PathBuf, Error> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(env::current_dir()?.join(path))
    }
}

pub(crate) fn secure_directory(path: &Path) -> Result<(), Error> {
    secure_directory_for_host(path)
}

pub(crate) fn secure_file(path: &Path) -> Result<(), Error> {
    secure_file_for_host(path)
}

/// `~/.agent`. On Windows that is below `USERPROFILE`, not `LOCALAPPDATA`: a
/// packaged (MSIX) app, such as the Claude desktop app, and the shells it starts
/// can neither connect to nor delete an `AF_UNIX` socket under `AppData`, so
/// `agentctl` run from one could not reach agentd there.
fn default_home() -> Result<PathBuf, Error> {
    if !cfg!(any(unix, windows)) {
        return Err(Error::Invalid("unsupported host operating system".into()));
    }
    user_home_directory()
        .map(|home| home.join(".agent"))
        .ok_or_else(|| Error::Invalid(format!("{HOME_VARIABLE} is not set")))
}

#[cfg(unix)]
fn secure_directory_for_host(path: &Path) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt as _;

    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(unix)]
fn secure_file_for_host(path: &Path) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt as _;

    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn secure_directory_for_host(path: &Path) -> Result<(), Error> {
    secure_windows_path(path, true)
}

#[cfg(target_os = "windows")]
fn secure_file_for_host(path: &Path) -> Result<(), Error> {
    secure_windows_path(path, false)
}

#[cfg(target_os = "windows")]
fn secure_windows_path(path: &Path, inherit: bool) -> Result<(), Error> {
    let user = env::var("USERNAME").map_err(|error| Error::Invalid(error.to_string()))?;
    let grant = if inherit {
        format!("{user}:(OI)(CI)F")
    } else {
        format!("{user}:F")
    };
    let mut command = std::process::Command::new("icacls");
    command
        .arg(path)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(grant)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    super::process::configure_hidden(&mut command);
    let status = command.status()?;
    if !status.success() {
        return Err(Error::Io(std::io::Error::other(format!(
            "icacls failed for {} with {status}",
            path.display()
        ))));
    }
    Ok(())
}

#[cfg(not(any(unix, target_os = "windows")))]
fn secure_directory_for_host(_path: &Path) -> Result<(), Error> {
    Err(Error::Invalid("unsupported host operating system".into()))
}

#[cfg(not(any(unix, target_os = "windows")))]
fn secure_file_for_host(_path: &Path) -> Result<(), Error> {
    Err(Error::Invalid("unsupported host operating system".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_lock_frees_the_home_while_a_copy_of_its_file_is_open() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let home = ControlPlaneHome::resolve(Some(temporary.path())).expect("home");
        let lock = home.acquire_lock().expect("home lock");
        // A child that another thread is starting holds such a copy until it runs its program.
        let copy = lock.file.try_clone().expect("copy of the lock's file");

        drop(lock);

        home.acquire_lock().expect("the home is free once its lock is dropped");
        drop(copy);
    }
}
