//! Durable installation and state shared by an updater and the first daemon startup.

use std::{
    collections::BTreeSet,
    env,
    fs::{self, File, OpenOptions},
    io::{Read as _, Write as _},
    path::{Component, Path, PathBuf},
    process::Command,
    sync::OnceLock,
    time::Duration,
};

use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::{Error, local::home::ControlPlaneHome, sessions};

const INSTALL_FORMAT: u32 = 1;
const JOURNAL_FORMAT: u32 = 1;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_mins(1);
const INSTALL_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(windows)]
const RELEASE_RENAME_TIMEOUT: Duration = Duration::from_secs(15);
const BUSY_EXECUTABLE_TIMEOUT: Duration = Duration::from_secs(2);
/// The programs every release has.
const REQUIRED_BINARIES: [&str; 2] = ["agentctl", "agentd"];
/// The programs a release may also have. Releases from before the GUI lack it, and installing, rolling back to or
/// downgrading to one of them works as before.
const OPTIONAL_BINARIES: [&str; 1] = ["agent-gui"];

/// Filesystem locations for one managed agentctl installation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallPaths {
    root: PathBuf,
    bin: PathBuf,
}

impl InstallPaths {
    /// Resolves environment overrides and platform defaults.
    ///
    /// # Errors
    ///
    /// Returns an error when the platform's user directory cannot be resolved.
    pub fn resolve() -> Result<Self, Error> {
        let root = match env::var_os("AGENT_INSTALL_ROOT").filter(|value| !value.is_empty()) {
            Some(path) => absolute(Path::new(&path))?,
            None => match inferred_install_root()? {
                Some(path) => path,
                None => default_install_root()?,
            },
        };
        let bin = match env::var_os("AGENT_INSTALL_DIR").filter(|value| !value.is_empty()) {
            Some(path) => absolute(Path::new(&path))?,
            None if root.join("install.json").is_file() => InstallMetadata::read_from_root(&root)?.bin_directory,
            #[cfg(unix)]
            None => default_bin_directory()?,
            #[cfg(windows)]
            None => root.join("bin"),
        };
        Ok(Self { root, bin })
    }

    /// Constructs explicit locations for installer handoff and tests.
    ///
    /// # Errors
    ///
    /// Returns an error unless both paths are absolute.
    pub fn new(root: PathBuf, bin: PathBuf) -> Result<Self, Error> {
        if !root.is_absolute() || !bin.is_absolute() {
            return Err(Error::Invalid("installation paths must be absolute".into()));
        }
        Ok(Self { root, bin })
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn bin(&self) -> &Path {
        &self.bin
    }

    #[must_use]
    pub fn releases(&self) -> PathBuf {
        self.root.join("releases")
    }

    #[must_use]
    pub fn current(&self) -> PathBuf {
        self.root.join("current")
    }

    #[must_use]
    pub fn journal(&self) -> PathBuf {
        self.root.join("update.json")
    }

    #[must_use]
    pub fn metadata(&self) -> PathBuf {
        self.root.join("install.json")
    }

    /// Serializes installers and updaters.
    ///
    /// # Errors
    ///
    /// Returns an error when the lock cannot be created or acquired.
    pub async fn lock(&self) -> Result<InstallLock, Error> {
        fs::create_dir_all(&self.root)?;
        crate::local::home::secure_directory(&self.root)?;
        let path = self.root.join("install.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        crate::local::home::secure_file(&path)?;
        let deadline = tokio::time::Instant::now() + INSTALL_LOCK_TIMEOUT;
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(Error::Daemon("another agentctl update is already running".into()));
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(Error::Io(error)),
            }
        }
        Ok(InstallLock { file })
    }

    /// Whether an installer or updater holds the lock that [`InstallPaths::lock`] takes. Creates
    /// nothing, so it can be asked of any agentctl, managed or not.
    ///
    /// # Errors
    ///
    /// Returns an error when an existing lock cannot be opened or queried.
    pub fn update_running(&self) -> Result<bool, Error> {
        let file = match File::open(self.root.join("install.lock")) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(error)) => Err(Error::Io(error)),
        }
    }
}

#[derive(Debug)]
pub struct InstallLock {
    file: File,
}

impl Drop for InstallLock {
    /// Unlocks the file before it is closed. The lock belongs to the open file, and a child that
    /// another thread is starting holds a copy of it until it runs its program, so closing alone
    /// would leave the lock held until then.
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Non-secret facts about a managed installation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct InstallMetadata {
    format_version: u32,
    repository: String,
    target: String,
    bin_directory: PathBuf,
}

impl InstallMetadata {
    #[must_use]
    pub fn new(repository: String, bin_directory: PathBuf) -> Self {
        Self {
            format_version: INSTALL_FORMAT,
            repository,
            target: package_target().into(),
            bin_directory,
        }
    }

    #[must_use]
    pub fn repository(&self) -> &str {
        &self.repository
    }

    /// Writes the metadata atomically.
    ///
    /// # Errors
    ///
    /// Returns an error when serialization or durable replacement fails.
    pub fn write(&self, paths: &InstallPaths) -> Result<(), Error> {
        atomic_json(&paths.metadata(), self)
    }

    /// Reads and validates the managed installation metadata.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid, incompatible, or unreadable metadata.
    pub fn read(paths: &InstallPaths) -> Result<Self, Error> {
        Self::read_from_root(paths.root())
    }

    fn read_from_root(root: &Path) -> Result<Self, Error> {
        let metadata: Self = serde_json::from_slice(&fs::read(root.join("install.json"))?)?;
        if metadata.format_version != INSTALL_FORMAT
            || metadata.target != package_target()
            || !metadata.bin_directory.is_absolute()
        {
            return Err(Error::Invalid(
                "managed agentctl installation has an incompatible format or target".into(),
            ));
        }
        Ok(metadata)
    }
}

/// One resolved release package.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Release {
    pub version: String,
    pub repository: String,
    pub local_archive: Option<PathBuf>,
    pub local_checksum: Option<PathBuf>,
}

impl Release {
    /// Resolves an explicit release, a local package, or the latest GitHub release.
    ///
    /// # Errors
    ///
    /// Returns an error when release resolution or version validation fails.
    pub async fn resolve(version: Option<&str>, repository: String) -> Result<Self, Error> {
        let local_archive = env::var_os("AGENT_LOCAL_ARCHIVE")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let version = match version {
            Some(version) => normalize_version(version)?,
            None if local_archive.is_some() => normalize_version(
                &env::var("AGENT_VERSION")
                    .map_err(|_| Error::Invalid("AGENT_VERSION is required with AGENT_LOCAL_ARCHIVE".into()))?,
            )?,
            None => latest_release(&repository).await?,
        };
        let local_checksum = local_archive.as_ref().map(|archive| {
            env::var_os("AGENT_LOCAL_ARCHIVE_SHA256")
                .map_or_else(|| PathBuf::from(format!("{}.sha256", archive.display())), PathBuf::from)
        });
        Ok(Self {
            version,
            repository,
            local_archive,
            local_checksum,
        })
    }

    #[must_use]
    pub fn directory_name(&self) -> String {
        format!("{}-{}", self.version, package_target())
    }

    fn archive_name() -> String {
        format!("agent-{}.tar.gz", package_target())
    }
}

/// Whether the release directory `release` has the GUI.
#[must_use]
pub fn has_gui(release: &Path) -> bool {
    release.join(binary_name("agent-gui")).is_file()
}

/// Adds the GUI to `release`, a release of `version` from `repository` that lacks it, and returns whether it did.
///
/// The GUI comes from its archive beside the release's own. A release from before the GUI has no such archive.
///
/// Updaters from before the GUI accept only an archive of agentctl and agentd, so the GUI has an archive of its own,
/// and the release's own updater adds it while it completes the update. A local package's GUI archive is beside
/// `AGENT_LOCAL_ARCHIVE`, named `agent-gui-` in place of its leading `agent-`, as `agentctl/package.sh` makes it.
/// The caller holds the install lock.
///
/// # Errors
///
/// Returns an error when the archive cannot be fetched, does not match its checksum, or holds a GUI that is not this
/// release's.
pub async fn add_gui(release: &Path, version: &str, repository: &str) -> Result<bool, Error> {
    let gui = binary_name("agent-gui");
    if release.join(&gui).exists() {
        return Ok(false);
    }
    let temporary = tempfile::Builder::new().prefix("agent-gui-").tempdir()?;
    let archive = temporary.path().join("agent-gui.tar.gz");
    let checksum = temporary.path().join("agent-gui.tar.gz.sha256");
    let local = env::var_os("AGENT_LOCAL_ARCHIVE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    if let Some(local) = local {
        let Some(name) = local
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("agent-"))
        else {
            return Ok(false);
        };
        let source = local.with_file_name(format!("agent-gui-{name}"));
        if !source.is_file() {
            return Ok(false);
        }
        fs::copy(&source, &archive)?;
        fs::copy(format!("{}.sha256", source.display()), &checksum)?;
    } else {
        let name = format!("agent-gui-{}.tar.gz", package_target());
        let base = format!("https://github.com/{repository}/releases/download/agentctl/{version}");
        if !download_if_published(&format!("{base}/{name}"), &archive).await? {
            return Ok(false);
        }
        download(&format!("{base}/{name}.sha256"), &checksum).await?;
    }
    add_gui_from(release, version, &archive, &checksum)?;
    Ok(true)
}

/// Adds the GUI in `archive`, after checking it against `checksum`, to `release` of `version`.
fn add_gui_from(release: &Path, version: &str, archive: &Path, checksum: &Path) -> Result<(), Error> {
    let gui = binary_name("agent-gui");
    verify_checksum(archive, checksum)?;
    let extracted = tempfile::Builder::new().prefix("agent-gui-").tempdir()?;
    extract_exactly(archive, extracted.path(), std::slice::from_ref(&gui))?;
    // Copied beside it first, so the release never holds half a binary.
    // A release with anything else in it fails validation, so a copy that fails leaves nothing behind.
    let partial = release.join(format!(".{gui}.partial"));
    if let Err(error) =
        fs::copy(extracted.path().join(&gui), &partial).and_then(|_| fs::rename(&partial, release.join(&gui)))
    {
        let _ = fs::remove_file(&partial);
        return Err(error.into());
    }
    if let Err(error) = validate_release_directory(release, version) {
        let _ = fs::remove_file(release.join(&gui));
        return Err(error);
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StagedRelease {
    pub release: Release,
    pub path: PathBuf,
}

/// Downloads, verifies, extracts, and validates a release without changing `current`.
///
/// # Errors
///
/// Returns an error when download, checksum, archive, or binary validation fails.
pub async fn stage_release(paths: &InstallPaths, release: Release) -> Result<StagedRelease, Error> {
    let final_path = paths.releases().join(release.directory_name());
    {
        let _lock = paths.lock().await?;
        if final_path.exists() && validate_release_directory(&final_path, &release.version).is_ok() {
            return Ok(StagedRelease {
                release,
                path: final_path,
            });
        }
    }
    let temporary = tempfile::Builder::new().prefix("agent-release-").tempdir()?;
    let archive = temporary.path().join(Release::archive_name());
    let checksum = temporary.path().join(format!("{}.sha256", Release::archive_name()));
    if let Some(local) = &release.local_archive {
        fs::copy(local, &archive)?;
        fs::copy(
            release
                .local_checksum
                .as_ref()
                .ok_or_else(|| Error::Invalid("local package checksum is missing".into()))?,
            &checksum,
        )?;
    } else {
        let base = format!(
            "https://github.com/{}/releases/download/agentctl/{}",
            release.repository, release.version
        );
        download(&format!("{base}/{}", Release::archive_name()), &archive).await?;
        download(&format!("{base}/{}.sha256", Release::archive_name()), &checksum).await?;
    }
    verify_checksum(&archive, &checksum)?;
    let extracted = temporary.path().join("release");
    fs::create_dir(&extracted)?;
    extract_archive(&archive, &extracted)?;
    let final_path = publish_release(paths, &extracted, &release.version).await?;
    Ok(StagedRelease {
        release,
        path: final_path,
    })
}

/// Validates and publishes an extracted package while serializing release ownership.
///
/// A release that is already published is kept while it runs. One that does not run gets its binaries
/// replaced by new files. macOS can refuse to run a file whose contents were written in place while a
/// process had it open, even with the same bytes, until every such process exits. A new file is a
/// different file to the kernel, so it runs while those processes keep the old one.
///
/// # Errors
///
/// Returns an error when the package is invalid or another update holds the install lock.
pub async fn publish_release(paths: &InstallPaths, source: &Path, version: &str) -> Result<PathBuf, Error> {
    validate_release_directory(source, version)?;
    let _lock = paths.lock().await?;
    fs::create_dir_all(paths.releases())?;
    crate::local::home::secure_directory(&paths.releases())?;
    let final_path = paths.releases().join(format!("{version}-{}", package_target()));
    let published = final_path.exists();
    if published && validate_release_directory(&final_path, version).is_ok() {
        return Ok(final_path);
    }
    let staging = tempfile::Builder::new()
        .prefix(".staging-")
        .tempdir_in(paths.releases())?;
    let binaries = release_binaries(source)?;
    for binary in &binaries {
        fs::copy(source.join(binary), staging.path().join(binary))?;
    }
    validate_release_directory(staging.path(), version)?;
    if published {
        // Each rename swaps in a new file, so a launch sees either the old or the new binary.
        for binary in &binaries {
            fs::rename(staging.path().join(binary), final_path.join(binary))?;
        }
        // A program the package lacks, such as the GUI of a package that has none, would fail validation.
        for binary in all_binary_names()
            .into_iter()
            .filter(|binary| !binaries.contains(binary))
        {
            let stale = final_path.join(binary);
            if stale.try_exists()? {
                fs::remove_file(stale)?;
            }
        }
        #[cfg(unix)]
        sync_directory(&final_path)?;
        validate_release_directory(&final_path, version)?;
        return Ok(final_path);
    }
    #[cfg(windows)]
    let published = rename_release(staging.path(), &final_path).await;
    #[cfg(not(windows))]
    let published = fs::rename(staging.path(), &final_path);
    published.map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!(
                "publish agentctl release {} to {}: {error}",
                staging.path().display(),
                final_path.display()
            ),
        )
    })?;
    #[cfg(unix)]
    sync_directory(&paths.releases())?;
    Ok(final_path)
}

#[cfg(windows)]
async fn rename_release(source: &Path, target: &Path) -> std::io::Result<()> {
    let deadline = tokio::time::Instant::now() + RELEASE_RENAME_TIMEOUT;
    loop {
        match fs::rename(source, target) {
            // Freshly executed binaries can remain locked by Windows scanners.
            // ERROR_SHARING_VIOLATION does not map to PermissionDenied in Rust.
            Err(error) if matches!(error.raw_os_error(), Some(5 | 32)) && tokio::time::Instant::now() < deadline => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                tokio::time::sleep(Duration::from_millis(100).min(remaining)).await;
            }
            result => return result,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdatePhase {
    Prepared,
    Migrated,
    Activated,
    Complete,
}

/// Target-owned durable update journal.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct UpdateJournal {
    format_version: u32,
    pub previous_release: Option<PathBuf>,
    pub target_release: PathBuf,
    pub target_version: String,
    pub phase: UpdatePhase,
}

impl UpdateJournal {
    #[must_use]
    pub const fn new(previous_release: Option<PathBuf>, target_release: PathBuf, target_version: String) -> Self {
        Self {
            format_version: JOURNAL_FORMAT,
            previous_release,
            target_release,
            target_version,
            phase: UpdatePhase::Prepared,
        }
    }

    /// Reads an unfinished journal, treating completed journals as absent.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid, unsupported, or unsafe journal data.
    pub fn read_unfinished(paths: &InstallPaths) -> Result<Option<Self>, Error> {
        let bytes = match fs::read(paths.journal()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let journal: Self = serde_json::from_slice(&bytes)?;
        if journal.format_version != JOURNAL_FORMAT {
            return Err(Error::Invalid("unsupported agentctl update journal format".into()));
        }
        if journal.phase == UpdatePhase::Complete {
            return Ok(None);
        }
        journal.validate(paths)?;
        Ok(Some(journal))
    }

    /// Durably advances the state machine.
    ///
    /// # Errors
    ///
    /// Returns an error for backward movement or a failed write.
    pub fn advance(&mut self, paths: &InstallPaths, phase: UpdatePhase) -> Result<(), Error> {
        if phase < self.phase {
            return Err(Error::Invalid("Agent update journal cannot move backwards".into()));
        }
        self.phase = phase;
        atomic_json(&paths.journal(), self)
    }

    /// Removes a journal before migration has committed.
    ///
    /// # Errors
    ///
    /// Returns an error after migration or when the journal cannot be removed durably.
    pub fn discard_before_migration(&self, paths: &InstallPaths) -> Result<(), Error> {
        if self.phase != UpdatePhase::Prepared {
            return Err(Error::Invalid(
                "an agentctl update journal can only be discarded before migration".into(),
            ));
        }
        fs::remove_file(paths.journal())?;
        #[cfg(unix)]
        sync_directory(paths.root())?;
        Ok(())
    }

    fn validate(&self, paths: &InstallPaths) -> Result<(), Error> {
        let releases = canonical_or_absolute(&paths.releases())?;
        for path in self
            .previous_release
            .iter()
            .chain(std::iter::once(&self.target_release))
        {
            if !path.is_absolute() {
                return Err(Error::Invalid(
                    "Agent update journal names a release outside the install root".into(),
                ));
            }
            let resolved = common::fs::canonicalize(path).map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    Error::Invalid(format!(
                        "Agent update journal {} names a release that no longer exists: {}",
                        paths.journal().display(),
                        path.display()
                    ))
                } else {
                    Error::Io(error)
                }
            })?;
            if resolved.parent() != Some(releases.as_path()) {
                return Err(Error::Invalid(
                    "Agent update journal names a release outside the install root".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Whether `program` is one of the programs in the release `paths` has active, so that updating that installation
/// updates it. A standalone copy elsewhere is not, and a managed update would leave it as it is.
///
/// # Errors
///
/// Returns an error when `program` or the active release cannot be resolved.
pub fn runs_from_current_release(paths: &InstallPaths, program: &Path) -> Result<bool, Error> {
    let Some(current) = current_release(paths)? else {
        return Ok(false);
    };
    let program = common::fs::canonicalize(program)?;
    Ok(program.parent() == Some(common::fs::canonicalize(&current)?.as_path()))
}

/// Reads the active release pointer, treating a missing release as absent.
///
/// # Errors
///
/// Returns an error when the pointer or release cannot be read, or the release is not a directory.
pub fn current_release(paths: &InstallPaths) -> Result<Option<PathBuf>, Error> {
    let Some(release) = read_current(paths)? else {
        return Ok(None);
    };
    match fs::metadata(&release) {
        Ok(metadata) if metadata.is_dir() => Ok(Some(release)),
        Ok(_) => Err(Error::Invalid(format!(
            "current agentctl release is not a directory: {}",
            release.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
fn read_current(paths: &InstallPaths) -> Result<Option<PathBuf>, Error> {
    match fs::read_link(paths.current()) {
        Ok(target) => Ok(Some(if target.is_absolute() {
            target
        } else {
            paths.root.join(target)
        })),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
fn read_current(paths: &InstallPaths) -> Result<Option<PathBuf>, Error> {
    match fs::read_to_string(paths.current()) {
        Ok(target) => Ok(Some(PathBuf::from(target.trim()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Atomically selects a release and refreshes the user-visible launch paths.
///
/// # Errors
///
/// Returns an error for an unsafe target or a failed filesystem operation.
pub fn activate_release(paths: &InstallPaths, target: &Path) -> Result<(), Error> {
    let releases = canonical_or_absolute(&paths.releases())?;
    let target = common::fs::canonicalize(target)?;
    if !target.is_absolute() || target.parent() != Some(releases.as_path()) {
        return Err(Error::Invalid(
            "target release is outside the managed releases directory".into(),
        ));
    }
    activate_links(paths, &target)?;
    #[cfg(unix)]
    sync_directory(paths.root())?;
    Ok(())
}

#[cfg(unix)]
fn activate_links(paths: &InstallPaths, target: &Path) -> Result<(), Error> {
    replace_directory_link(&paths.current(), target)?;
    fs::create_dir_all(paths.bin())?;
    let required = required_binary_names();
    for binary in all_binary_names() {
        let link = paths.bin.join(&binary);
        if required.contains(&binary) || target.join(&binary).exists() {
            replace_file_link(&link, &paths.current().join(binary))?;
        } else if link
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            // A release without it, such as one from before the GUI, leaves no link to a program that is gone.
            fs::remove_file(link)?;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn activate_links(paths: &InstallPaths, target: &Path) -> Result<(), Error> {
    replace_windows_pointer(&paths.current(), target)?;
    fs::create_dir_all(paths.bin())?;
    let root = windows_command_path(paths.root()).replace('%', "%%");
    for binary in REQUIRED_BINARIES.iter().chain(&OPTIONAL_BINARIES) {
        let launcher = paths.bin().join(format!("{binary}.cmd"));
        let optional = OPTIONAL_BINARIES.contains(binary);
        if optional && !target.join(binary_name(binary)).exists() {
            // A release without it, such as one from before the GUI, leaves no launcher of a program that is gone.
            if launcher.try_exists()? {
                fs::remove_file(&launcher)?;
            }
            continue;
        }
        let legacy = paths.bin().join(format!("{binary}.exe"));
        if legacy.exists() {
            fs::remove_file(legacy)?;
        }
        // The GUI's launcher starts it and returns, rather than wait while it runs, as cmd.exe would.
        let run = if optional {
            format!("start \"\" \"%AGENT_CURRENT%\\{binary}.exe\" %*")
        } else {
            format!("\"%AGENT_CURRENT%\\{binary}.exe\" %*")
        };
        let script = format!("@echo off\r\nsetlocal\r\nset /p AGENT_CURRENT=<\"{root}\\current\"\r\n{run}\r\n");
        // cmd.exe reads batch files lazily, so replacing the active launcher can corrupt its next command.
        if !launcher.try_exists()? {
            replace_windows_file(&launcher, script.as_bytes())?;
        }
    }
    Ok(())
}

/// Durably requests one target-daemon session relaunch pass.
///
/// # Errors
///
/// Returns an error when the marker cannot be written securely.
pub fn create_session_relaunch_marker(home: &ControlPlaneHome, build_version: &str) -> Result<(), Error> {
    home.prepare()?;
    atomic_json(
        &home.pending_session_relaunch_path(),
        &SessionRelaunchMarker {
            build_version: build_version.into(),
        },
    )
}

/// Keeps current and previous releases plus anything needed by an unfinished update.
///
/// # Errors
///
/// Returns an error when releases cannot be enumerated or removed.
pub fn prune_releases(paths: &InstallPaths, previous: Option<&Path>) -> Result<(), Error> {
    let mut keep = BTreeSet::new();
    keep.extend(current_release(paths)?);
    keep.extend(previous.map(Path::to_path_buf));
    if let Some(journal) = UpdateJournal::read_unfinished(paths)? {
        keep.insert(journal.target_release);
        keep.extend(journal.previous_release);
    }
    let keep = keep
        .into_iter()
        .map(common::fs::canonicalize)
        .collect::<Result<BTreeSet<_>, _>>()?;
    for entry in fs::read_dir(paths.releases())? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() && !keep.contains(&common::fs::canonicalize(&path)?) {
            fs::remove_dir_all(path)?;
        }
    }
    Ok(())
}

#[must_use]
pub const fn package_target() -> &'static str {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "linux-x86_64"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "linux-aarch64"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "macos-aarch64"
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "windows-x86_64"
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        "windows-aarch64"
    } else {
        "unsupported"
    }
}

/// Runs and acknowledges a pending post-upgrade session relaunch pass.
///
/// # Errors
///
/// Returns an error while retaining the marker when the pass cannot complete safely.
pub async fn consume_pending_session_relaunch(
    home: &ControlPlaneHome,
    service: &sessions::Service,
) -> Result<(), Error> {
    let path = home.pending_session_relaunch_path();
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    crate::local::home::secure_file(&path)?;
    let marker: SessionRelaunchMarker = serde_json::from_slice(&bytes)?;
    if marker.build_version != crate::build_version() {
        return Err(Error::Daemon(format!(
            "Session relaunch marker targets build {:?}, but this agentd is {:?}",
            marker.build_version,
            crate::build_version()
        )));
    }
    service.relaunch_after_upgrade().await?;
    tokio::fs::remove_file(path).await?;
    #[cfg(unix)]
    sync_directory(home.path())?;
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SessionRelaunchMarker {
    build_version: String,
}

/// Where releases come from when the installation does not say.
pub const DEFAULT_REPOSITORY: &str = "digdir/digdir-agents";

/// The repository this installation updates from: the one it was installed from, or else `AGENT_GITHUB_REPOSITORY`,
/// or else [`DEFAULT_REPOSITORY`].
///
/// # Errors
///
/// Returns an error when the installation's metadata cannot be read.
pub fn repository(paths: &InstallPaths) -> Result<String, Error> {
    match InstallMetadata::read(paths) {
        Ok(metadata) => Ok(metadata.repository().to_owned()),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(env::var("AGENT_GITHUB_REPOSITORY").unwrap_or_else(|_| DEFAULT_REPOSITORY.into()))
        }
        Err(error) => Err(error),
    }
}

/// The version installed here, and the latest release when it is newer, which `agentctl self update` installs.
///
/// # Errors
///
/// Returns an error when the installed release is not valid or GitHub cannot be asked.
pub async fn available_update(paths: &InstallPaths) -> Result<(String, Option<String>), Error> {
    let installed = current_release(paths)?
        .as_deref()
        .map(managed_release_version)
        .transpose()?
        .unwrap_or_else(|| crate::build_version().to_owned());
    let latest = latest_release(&repository(paths)?).await?;
    let parse = |version: &str| semver::Version::parse(version.strip_prefix('v').unwrap_or(version));
    let newer = match (parse(&installed), parse(&latest)) {
        (Ok(installed), Ok(latest)) => latest > installed,
        _ => false,
    };
    Ok((installed, newer.then_some(latest)))
}

async fn latest_release(repository: &str) -> Result<String, Error> {
    #[derive(Deserialize)]
    struct GithubRelease {
        tag_name: String,
    }
    let client = http_client()?;
    for page in 1_u32.. {
        let releases = client
            .get(format!(
                "https://api.github.com/repos/{repository}/releases?per_page=100&page={page}"
            ))
            .header(reqwest::header::USER_AGENT, "agentctl-updater")
            .send()
            .await
            .map_err(|error| Error::Daemon(format!("resolve agentctl release: {error}")))?
            .error_for_status()
            .map_err(|error| Error::Daemon(format!("resolve agentctl release: {error}")))?
            .json::<Vec<GithubRelease>>()
            .await
            .map_err(|error| Error::Daemon(format!("decode agentctl releases: {error}")))?;
        if let Some(version) = releases
            .iter()
            .find_map(|release| release.tag_name.strip_prefix("agentctl/"))
        {
            return normalize_version(version);
        }
        if releases.len() < 100 {
            break;
        }
    }
    Err(Error::Invalid("GitHub has no agentctl release".into()))
}

/// Downloads `url` to `path` and returns whether it was there: false when GitHub has no such asset.
async fn download_if_published(url: &str, path: &Path) -> Result<bool, Error> {
    let response = http_client()?
        .get(url)
        .header(reqwest::header::USER_AGENT, "agentctl-updater")
        .send()
        .await
        .map_err(|error| Error::Daemon(format!("download agentctl package: {error}")))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(false);
    }
    let bytes = response
        .error_for_status()
        .map_err(|error| Error::Daemon(format!("download agentctl package: {error}")))?
        .bytes()
        .await
        .map_err(|error| Error::Daemon(format!("read agentctl package: {error}")))?;
    fs::write(path, bytes)?;
    Ok(true)
}

async fn download(url: &str, path: &Path) -> Result<(), Error> {
    let bytes = http_client()?
        .get(url)
        .header(reqwest::header::USER_AGENT, "agentctl-updater")
        .send()
        .await
        .map_err(|error| Error::Daemon(format!("download agentctl package: {error}")))?
        .error_for_status()
        .map_err(|error| Error::Daemon(format!("download agentctl package: {error}")))?
        .bytes()
        .await
        .map_err(|error| Error::Daemon(format!("read agentctl package: {error}")))?;
    fs::write(path, bytes)?;
    Ok(())
}

fn http_client() -> Result<&'static reqwest::Client, Error> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .connect_timeout(HTTP_CONNECT_TIMEOUT)
                .timeout(HTTP_REQUEST_TIMEOUT)
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| Error::Daemon(format!("create agentctl update HTTP client: {error}")))
}

fn normalize_version(version: &str) -> Result<String, Error> {
    let trimmed = version.trim();
    let bare = trimmed.strip_prefix('v').unwrap_or(trimmed);
    semver::Version::parse(bare)
        .map_err(|error| Error::Invalid(format!("invalid agentctl release version: {error}")))?;
    Ok(format!("v{bare}"))
}

fn verify_checksum(archive: &Path, checksum: &Path) -> Result<(), Error> {
    let expected = fs::read_to_string(checksum)?
        .split_whitespace()
        .next()
        .ok_or_else(|| Error::Invalid("Agent checksum file is empty".into()))?
        .to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Error::Invalid("Agent checksum is not SHA-256".into()));
    }
    let mut input = File::open(archive)?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 8 * 1024];
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    let actual = common::hex::encode(&digest.finalize());
    if actual != expected {
        return Err(Error::Invalid("Agent archive checksum mismatch".into()));
    }
    Ok(())
}

/// Extracts the release's archive, which holds exactly agentctl and agentd.
fn extract_archive(archive: &Path, destination: &Path) -> Result<(), Error> {
    extract_exactly(archive, destination, &required_binary_names())
}

/// Extracts `archive`, which must hold exactly the binaries `expected` names, into `destination`.
fn extract_exactly(archive: &Path, destination: &Path, expected: &[String]) -> Result<(), Error> {
    let mut package = tar::Archive::new(GzDecoder::new(File::open(archive)?));
    let expected = expected.iter().cloned().collect::<BTreeSet<_>>();
    let mut found = BTreeSet::new();
    for entry in package
        .entries()
        .map_err(|error| Error::Invalid(format!("invalid agentctl archive: {error}")))?
    {
        let mut entry = entry.map_err(|error| Error::Invalid(format!("invalid agentctl archive: {error}")))?;
        let path = entry
            .path()
            .map_err(|error| Error::Invalid(format!("invalid agentctl archive: {error}")))?;
        let mut components = path.components();
        let Some(Component::Normal(name)) = components.next() else {
            return Err(Error::Invalid("Agent archive contains an invalid path".into()));
        };
        if components.next().is_some() {
            return Err(Error::Invalid(
                "Agent archive must contain only top-level binaries".into(),
            ));
        }
        let name = name
            .to_str()
            .ok_or_else(|| Error::Invalid("Agent archive contains a non-UTF-8 path".into()))?;
        // Refused like any other extra entry, but named, since the generic message does not lead to the cause.
        if name.strip_prefix("._").is_some_and(|binary| expected.contains(binary)) {
            return Err(Error::Invalid(format!(
                "agentctl archive entry {name:?} is macOS metadata (an AppleDouble entry), which tar adds for a file \
                 with extended attributes. Pack the archive without it, such as with COPYFILE_DISABLE=1 set for tar"
            )));
        }
        if !expected.contains(name) || !found.insert(name.to_owned()) || !entry.header().entry_type().is_file() {
            return Err(Error::Invalid(format!("unexpected agentctl archive entry {name:?}")));
        }
        entry.unpack(destination.join(name)).map_err(|error| {
            // tar's message names the file, and its cause, such as a full disk, says why.
            let cause = std::error::Error::source(&error).map_or_else(String::new, |cause| format!(": {cause}"));
            Error::Invalid(format!("could not unpack the agentctl archive: {error}{cause}"))
        })?;
    }
    if found != expected {
        let names = expected.into_iter().collect::<Vec<_>>().join(" and ");
        return Err(Error::Invalid(format!("Agent archive does not contain {names}")));
    }
    Ok(())
}

/// Validates the package's contents and the build version each of its programs reports.
///
/// # Errors
///
/// Returns an error when the directory is not one matched release.
pub fn validate_release_directory(path: &Path, version: &str) -> Result<(), Error> {
    for binary in release_binaries(path)? {
        let executable = path.join(&binary);
        require_executable(&executable)?;
        let output = run_version(&executable)?;
        let actual = String::from_utf8_lossy(&output.stdout);
        let name = binary.trim_end_matches(std::env::consts::EXE_SUFFIX);
        if !output.status.success() || actual.trim() != format!("{name} {version}") {
            return Err(Error::Invalid(format!(
                "{} reports {:?}; expected {name} {version:?}",
                executable.display(),
                actual.trim()
            )));
        }
    }
    Ok(())
}

/// Runs a binary with `--version`, waiting while it is busy. Linux refuses to run a file that any
/// process has open for writing, and a child that another thread forks keeps a copy of the
/// descriptor the file was written with until that child execs.
fn run_version(executable: &Path) -> std::io::Result<std::process::Output> {
    let deadline = std::time::Instant::now() + BUSY_EXECUTABLE_TIMEOUT;
    loop {
        let mut command = Command::new(executable);
        command.arg("--version");
        // agent-gui checks for updates, and has no console for this one to share.
        crate::local::process::configure_hidden(&mut command);
        match command.output() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

/// Reads and validates the version encoded by one managed release directory.
///
/// # Errors
///
/// Returns an error when the directory name or package contents are invalid.
pub fn managed_release_version(path: &Path) -> Result<String, Error> {
    let name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .ok_or_else(|| Error::Invalid("managed agentctl release has an invalid directory name".into()))?;
    let version = name
        .strip_suffix(&format!("-{}", package_target()))
        .ok_or_else(|| Error::Invalid("managed agentctl release does not match this platform".into()))?;
    let version = normalize_version(version)?;
    validate_release_directory(path, &version)?;
    Ok(version)
}

#[cfg(unix)]
fn require_executable(path: &Path) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt as _;
    if fs::metadata(path)?.permissions().mode() & 0o111 == 0 {
        return Err(Error::Invalid(format!("{} is not executable", path.display())));
    }
    Ok(())
}

#[cfg(windows)]
fn require_executable(path: &Path) -> Result<(), Error> {
    if !path.is_file() {
        return Err(Error::Invalid(format!("{} is not a file", path.display())));
    }
    Ok(())
}

fn binary_name(stem: &str) -> String {
    format!("{stem}{}", std::env::consts::EXE_SUFFIX)
}

fn required_binary_names() -> Vec<String> {
    REQUIRED_BINARIES.iter().map(|stem| binary_name(stem)).collect()
}

fn all_binary_names() -> Vec<String> {
    REQUIRED_BINARIES
        .iter()
        .chain(&OPTIONAL_BINARIES)
        .map(|stem| binary_name(stem))
        .collect()
}

/// The programs a release directory holds, checked to be every required one and nothing that is not a program of
/// a release.
fn release_binaries(path: &Path) -> Result<Vec<String>, Error> {
    let entries = fs::read_dir(path)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<BTreeSet<_>, _>>()?;
    let known = all_binary_names();
    let required = required_binary_names();
    let only_known = entries.iter().all(|entry| {
        entry
            .to_str()
            .is_some_and(|name| known.iter().any(|binary| binary == name))
    });
    let complete = required
        .iter()
        .all(|binary| entries.contains(std::ffi::OsStr::new(binary)));
    if !only_known || !complete {
        return Err(Error::Invalid(
            "Agent release directory must contain agentctl and agentd, and agent-gui at most besides them".into(),
        ));
    }
    Ok(known
        .into_iter()
        .filter(|binary| entries.contains(std::ffi::OsStr::new(binary)))
        .collect())
}

fn atomic_json(path: &Path, value: &impl Serialize) -> Result<(), Error> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Invalid("state path has no parent directory".into()))?;
    fs::create_dir_all(parent)?;
    crate::local::home::secure_directory(parent)?;
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&temporary)?;
    crate::local::home::secure_file(&temporary)?;
    file.write_all(&serde_json::to_vec_pretty(value)?)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)?;
    #[cfg(unix)]
    sync_directory(parent)?;
    Ok(())
}

fn canonical_or_absolute(path: &Path) -> Result<PathBuf, Error> {
    if path.exists() {
        Ok(common::fs::canonicalize(path)?)
    } else if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Err(Error::Invalid("managed installation path must be absolute".into()))
    }
}

fn absolute(path: &Path) -> Result<PathBuf, Error> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(env::current_dir()?.join(path))
    }
}

fn inferred_install_root() -> Result<Option<PathBuf>, Error> {
    let executable = common::fs::canonicalize(env::current_exe()?)?;
    Ok(install_root_for_executable(&executable)
        .filter(|root| root.join("install.json").is_file() || root.join("update.json").is_file()))
}

fn install_root_for_executable(executable: &Path) -> Option<PathBuf> {
    let releases = executable.parent()?.parent()?;
    if releases.file_name()? != "releases" {
        return None;
    }
    releases.parent().map(Path::to_path_buf)
}

#[cfg(unix)]
fn default_install_root() -> Result<PathBuf, Error> {
    if let Some(path) = env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(path).join("agent"));
    }
    env::var_os("HOME")
        .map(PathBuf::from)
        .map(|path| path.join(".local/share/agent"))
        .ok_or_else(|| Error::Invalid("HOME is not set".into()))
}

#[cfg(unix)]
fn default_bin_directory() -> Result<PathBuf, Error> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .map(|path| path.join(".local/bin"))
        .ok_or_else(|| Error::Invalid("HOME is not set".into()))
}

#[cfg(windows)]
fn default_install_root() -> Result<PathBuf, Error> {
    env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|path| path.join("Agent"))
        .ok_or_else(|| Error::Invalid("LOCALAPPDATA is not set".into()))
}

#[cfg(unix)]
fn replace_directory_link(link: &Path, target: &Path) -> Result<(), Error> {
    use std::os::unix::fs::symlink;
    replace_symlink(link, |temporary| symlink(target, temporary))
}

#[cfg(unix)]
fn replace_file_link(link: &Path, target: &Path) -> Result<(), Error> {
    use std::os::unix::fs::symlink;
    replace_symlink(link, |temporary| symlink(target, temporary))
}

#[cfg(unix)]
fn replace_symlink(link: &Path, create: impl FnOnce(&Path) -> std::io::Result<()>) -> Result<(), Error> {
    let temporary = link.with_extension(format!("next-{}", std::process::id()));
    let _ = fs::remove_file(&temporary);
    create(&temporary)?;
    fs::rename(temporary, link)?;
    Ok(())
}

#[cfg(windows)]
fn replace_windows_pointer(path: &Path, target: &Path) -> Result<(), Error> {
    let target = windows_command_path(target);
    replace_windows_file(path, format!("{target}\r\n").as_bytes())
}

#[cfg(windows)]
fn windows_command_path(path: &Path) -> String {
    let path = path.to_string_lossy();
    if let Some(path) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{path}");
    }
    if let Some(path) = path.strip_prefix(r"\\?\") {
        return path.to_owned();
    }
    path.into_owned()
}

#[cfg(windows)]
fn replace_windows_file(path: &Path, contents: &[u8]) -> Result<(), Error> {
    let temporary = path.with_extension(format!("next-{}", std::process::id()));
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&temporary)?;
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temporary, path)?;
    Ok(())
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<(), Error> {
    File::open(path)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_journal_does_not_require_retained_releases() {
        for (keep_previous, keep_target) in [(true, false), (false, true), (false, false)] {
            let temporary = tempfile::TempDir::new().expect("temporary directory");
            let paths =
                InstallPaths::new(temporary.path().join("install"), temporary.path().join("bin")).expect("paths");
            let previous = paths.releases().join("previous");
            let target = paths.releases().join("target");
            if keep_previous {
                fs::create_dir_all(&previous).expect("previous release");
            }
            if keep_target {
                fs::create_dir_all(&target).expect("target release");
            }
            let mut journal = UpdateJournal::new(Some(previous), target, "v2.0.0".into());
            journal
                .advance(&paths, UpdatePhase::Complete)
                .expect("completed journal");

            assert_eq!(
                UpdateJournal::read_unfinished(&paths).expect("ignore completed journal"),
                None
            );
        }
    }

    #[test]
    fn unfinished_journal_still_requires_its_releases() {
        for phase in [UpdatePhase::Prepared, UpdatePhase::Migrated, UpdatePhase::Activated] {
            for missing_previous in [false, true] {
                let temporary = tempfile::TempDir::new().expect("temporary directory");
                let paths =
                    InstallPaths::new(temporary.path().join("install"), temporary.path().join("bin")).expect("paths");
                let previous = paths.releases().join("previous");
                let target = paths.releases().join("target");
                fs::create_dir_all(if missing_previous { &target } else { &previous }).expect("retained release");
                let mut journal = UpdateJournal::new(Some(previous), target, "v2.0.0".into());
                journal.advance(&paths, phase).expect("unfinished journal");

                let error = UpdateJournal::read_unfinished(&paths).expect_err("missing release");
                assert!(error.to_string().contains("release that no longer exists"), "{error}");
            }
        }
    }

    #[test]
    fn completed_journal_still_requires_a_supported_format() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let paths = InstallPaths::new(temporary.path().join("install"), temporary.path().join("bin")).expect("paths");
        let mut journal = UpdateJournal::new(None, paths.releases().join("missing"), "v2.0.0".into());
        journal.format_version = JOURNAL_FORMAT + 1;
        journal
            .advance(&paths, UpdatePhase::Complete)
            .expect("completed journal");

        let error = UpdateJournal::read_unfinished(&paths).expect_err("unsupported format");
        assert!(
            error.to_string().contains("unsupported agentctl update journal format"),
            "{error}"
        );
    }

    #[test]
    fn only_a_program_in_the_active_release_runs_from_it() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let paths = InstallPaths::new(temporary.path().join("install"), temporary.path().join("bin")).expect("paths");
        let release = paths.releases().join("current");
        let standalone = temporary.path().join("standalone");
        for directory in [&release, &standalone] {
            fs::create_dir_all(directory).expect("directory");
            fs::write(directory.join("agentctl"), "").expect("program");
        }
        assert!(!runs_from_current_release(&paths, &release.join("agentctl")).expect("no release yet"));

        activate_release(&paths, &release).expect("activation");

        assert!(runs_from_current_release(&paths, &release.join("agentctl")).expect("managed"));
        assert!(!runs_from_current_release(&paths, &standalone.join("agentctl")).expect("standalone"));
    }

    #[test]
    fn current_release_ignores_a_dangling_pointer() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let paths = InstallPaths::new(temporary.path().join("install"), temporary.path().join("bin")).expect("paths");
        let release = paths.releases().join("previous");
        fs::create_dir_all(&release).expect("release");
        activate_release(&paths, &release).expect("activation");
        assert!(current_release(&paths).expect("current release").is_some());
        fs::remove_dir(&release).expect("prune release");

        assert_eq!(current_release(&paths).expect("missing current release"), None);
    }

    #[test]
    fn pruning_ignores_completed_journals_with_missing_releases() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let paths = InstallPaths::new(temporary.path().join("install"), temporary.path().join("bin")).expect("paths");
        let current = paths.releases().join("current");
        let obsolete = paths.releases().join("obsolete");
        fs::create_dir_all(&current).expect("current release");
        fs::create_dir(&obsolete).expect("obsolete release");
        activate_release(&paths, &current).expect("activation");
        let mut journal = UpdateJournal::new(
            Some(paths.releases().join("missing-previous")),
            paths.releases().join("missing-target"),
            "v2.0.0".into(),
        );
        journal
            .advance(&paths, UpdatePhase::Complete)
            .expect("completed journal");

        prune_releases(&paths, None).expect("prune releases");

        assert!(current.is_dir());
        assert!(!obsolete.exists());
    }

    #[test]
    fn pruning_preserves_releases_needed_by_an_unfinished_update() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let paths = InstallPaths::new(temporary.path().join("install"), temporary.path().join("bin")).expect("paths");
        let current = paths.releases().join("current");
        let previous = paths.releases().join("previous");
        let target = paths.releases().join("target");
        let obsolete = paths.releases().join("obsolete");
        for release in [&current, &previous, &target, &obsolete] {
            fs::create_dir_all(release).expect("release");
        }
        activate_release(&paths, &current).expect("activation");
        let mut journal = UpdateJournal::new(Some(previous.clone()), target.clone(), "v2.0.0".into());
        journal
            .advance(&paths, UpdatePhase::Migrated)
            .expect("unfinished journal");

        prune_releases(&paths, None).expect("prune releases");

        for release in [current, previous, target] {
            assert!(release.is_dir(), "{} must be retained", release.display());
        }
        assert!(!obsolete.exists());
    }

    #[cfg(windows)]
    fn lock_release_path(path: &Path) -> File {
        use std::os::windows::fs::OpenOptionsExt as _;

        // Allow readers and writers, but hold back FILE_SHARE_DELETE, as a
        // scanner can while inspecting a freshly executed release.
        OpenOptions::new()
            .read(true)
            .share_mode(0x0000_0001 | 0x0000_0002)
            // FILE_FLAG_BACKUP_SEMANTICS opens a directory.
            .custom_flags(if path.is_dir() { 0x0200_0000 } else { 0 })
            .open(path)
            .expect("lock release path")
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn release_rename_waits_for_a_transient_windows_lock() {
        for (lock_directory, lock_duration) in [
            (false, Duration::from_millis(150)),
            (true, Duration::from_millis(150)),
            (false, Duration::from_secs(8)),
            (true, Duration::from_secs(8)),
        ] {
            let temporary = tempfile::TempDir::new().expect("temporary directory");
            let source = temporary.path().join("staging");
            let target = temporary.path().join("published");
            let binary = source.join("agentctl.exe");
            fs::create_dir(&source).expect("staging directory");
            fs::write(&binary, b"package").expect("binary");
            let lock = lock_release_path(if lock_directory { &source } else { &binary });
            let error = fs::rename(&source, &target).expect_err("release is locked");
            assert!(matches!(error.raw_os_error(), Some(5 | 32)), "{error}");
            let started = tokio::time::Instant::now();

            let (result, ()) = tokio::join!(rename_release(&source, &target), async {
                tokio::time::sleep(lock_duration).await;
                drop(lock);
            });

            result.expect("publish after the lock is released");
            assert!(started.elapsed() <= lock_duration + Duration::from_millis(100));
            assert_eq!(
                fs::read(target.join("agentctl.exe")).expect("published binary"),
                b"package"
            );
            assert!(!source.exists());
        }
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn release_rename_stops_retrying_a_persistent_windows_lock() {
        for lock_directory in [false, true] {
            let temporary = tempfile::TempDir::new().expect("temporary directory");
            let source = temporary.path().join("staging");
            let target = temporary.path().join("published");
            let binary = source.join("agentctl.exe");
            fs::create_dir(&source).expect("staging directory");
            fs::write(&binary, b"package").expect("binary");
            let _lock = lock_release_path(if lock_directory { &source } else { &binary });
            let started = tokio::time::Instant::now();

            let error = rename_release(&source, &target)
                .await
                .expect_err("release remains locked");

            assert!(matches!(error.raw_os_error(), Some(5 | 32)), "{error}");
            assert_eq!(started.elapsed(), Duration::from_secs(15));
            assert!(binary.is_file());
            assert!(!target.exists());
        }
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn release_rename_does_not_retry_unrelated_errors() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let source = temporary.path().join("staging");
        let target = temporary.path().join("missing/published");
        fs::create_dir(&source).expect("staging directory");
        let started = tokio::time::Instant::now();

        let error = rename_release(&source, &target)
            .await
            .expect_err("missing parent directory");

        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(source.is_dir());
        assert!(!target.exists());
    }

    #[cfg(windows)]
    #[test]
    fn command_paths_do_not_use_the_windows_verbatim_prefix() {
        assert_eq!(
            windows_command_path(Path::new(r"\\?\C:\Agent\releases\v2")),
            r"C:\Agent\releases\v2"
        );
        assert_eq!(
            windows_command_path(Path::new(r"\\?\UNC\server\share\Agent")),
            r"\\server\share\Agent"
        );
    }

    #[test]
    fn journal_rejects_release_outside_install_root() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let root = temporary.path().join("root");
        let paths = InstallPaths::new(root, temporary.path().join("bin")).expect("paths");
        fs::create_dir_all(paths.releases()).expect("releases");
        let outside = temporary.path().join("elsewhere");
        fs::create_dir(&outside).expect("release outside install root");
        let mut journal = UpdateJournal::new(None, outside, "v2.0.0".into());
        journal
            .advance(&paths, UpdatePhase::Prepared)
            .expect("unfinished journal");

        let error = UpdateJournal::read_unfinished(&paths).expect_err("release outside install root");
        assert!(
            error.to_string().contains("release outside the install root"),
            "{error}"
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn install_lock_reports_a_concurrent_update() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let paths = InstallPaths::new(temporary.path().join("install"), temporary.path().join("bin")).expect("paths");
        let _first = paths.lock().await.expect("first lock");

        let error = paths.lock().await.expect_err("second lock");

        assert!(error.to_string().contains("another agentctl update is already running"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn update_running_reports_a_held_install_lock() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let paths = InstallPaths::new(temporary.path().join("install"), temporary.path().join("bin")).expect("paths");
        assert!(!paths.update_running().expect("no installation"));
        assert!(!paths.root().exists(), "asking creates nothing");

        let lock = paths.lock().await.expect("lock");
        assert!(paths.update_running().expect("held"));
        // A child that another thread is starting holds such a copy until it runs its program.
        let copy = lock.file.try_clone().expect("copy of the lock's file");
        drop(lock);
        assert!(!paths.update_running().expect("released"));
        drop(copy);
    }

    #[test]
    fn managed_executable_identifies_its_install_root() {
        let root = Path::new("managed/agent");
        let executable = root.join("releases/v2.0.0-linux-x86_64/agentctl");

        assert_eq!(install_root_for_executable(&executable), Some(root.to_path_buf()));
        assert_eq!(install_root_for_executable(Path::new("agentctl")), None);
    }

    #[test]
    fn install_metadata_preserves_the_visible_bin_directory() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let paths =
            InstallPaths::new(temporary.path().join("install"), temporary.path().join("custom-bin")).expect("paths");
        InstallMetadata::new("example/repository".into(), paths.bin().to_path_buf())
            .write(&paths)
            .expect("metadata");

        let metadata = InstallMetadata::read(&paths).expect("read metadata");

        assert_eq!(metadata.repository(), "example/repository");
        assert_eq!(metadata.bin_directory, paths.bin());
    }

    #[test]
    fn relaunch_marker_is_owner_only() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let home = ControlPlaneHome::resolve(Some(temporary.path())).expect("home");
        create_session_relaunch_marker(&home, "v2").expect("marker");
        let marker: SessionRelaunchMarker =
            serde_json::from_slice(&fs::read(home.pending_session_relaunch_path()).expect("read marker"))
                .expect("decode marker");
        assert_eq!(marker.build_version, "v2");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(home.pending_session_relaunch_path())
                    .expect("metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn checksum_failure_does_not_create_a_release_or_current_pointer() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let archive = temporary.path().join("broken.tar.gz");
        let checksum = temporary.path().join("broken.tar.gz.sha256");
        fs::write(&archive, b"not an archive").expect("archive");
        fs::write(&checksum, format!("{}  broken.tar.gz\n", "0".repeat(64))).expect("checksum");
        let paths = InstallPaths::new(temporary.path().join("install"), temporary.path().join("bin")).expect("paths");
        let release = Release {
            version: "v1.0.0".into(),
            repository: "example/repository".into(),
            local_archive: Some(archive),
            local_checksum: Some(checksum),
        };

        let error = stage_release(&paths, release).await.expect_err("checksum mismatch");

        assert!(error.to_string().contains("checksum mismatch"));
        assert!(!paths.current().exists());
        assert!(!paths.releases().exists());
    }

    #[test]
    fn archive_with_macos_metadata_is_refused_by_name() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let archive = temporary.path().join("agent.tar.gz");
        let metadata = format!("._{}", required_binary_names()[0]);
        let mut package = tar::Builder::new(flate2::write::GzEncoder::new(
            File::create(&archive).expect("archive"),
            flate2::Compression::fast(),
        ));
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_mode(0o755);
        header.set_cksum();
        package
            .append_data(&mut header, &metadata, std::io::empty())
            .expect("entry");
        package
            .into_inner()
            .expect("archive")
            .finish()
            .expect("compressed archive");
        let destination = temporary.path().join("release");
        fs::create_dir(&destination).expect("destination");

        let error = extract_archive(&archive, &destination)
            .expect_err("macOS metadata")
            .to_string();

        // The error leads to the cause and the remedy: which entry, what it is and how to pack without it.
        assert!(error.contains(&format!("{metadata:?}")), "names the entry: {error}");
        assert!(error.contains("macOS metadata"), "says it is macOS metadata: {error}");
        assert!(error.contains("COPYFILE_DISABLE=1"), "names the remedy: {error}");
        assert!(!destination.join(&metadata).exists());
    }

    #[cfg(unix)]
    #[test]
    fn activation_and_pruning_use_canonical_release_paths() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let paths = InstallPaths::new(temporary.path().join("install"), temporary.path().join("bin")).expect("paths");
        let release = paths.releases().join("v1.0.0-linux-x86_64");
        fs::create_dir_all(&release).expect("release");
        for binary in required_binary_names() {
            fs::write(release.join(binary), []).expect("binary");
        }

        activate_release(&paths, &release).expect("activation");

        assert_eq!(
            current_release(&paths).expect("current"),
            Some(common::fs::canonicalize(&release).expect("canonical release"))
        );
        for binary in required_binary_names() {
            assert_eq!(
                fs::read_link(paths.bin().join(&binary)).expect("visible link"),
                paths.current().join(binary)
            );
        }
        let stale = paths.releases().join("v0.9.0-linux-x86_64");
        fs::create_dir(&stale).expect("stale release");
        prune_releases(&paths, None).expect("prune releases");
        assert!(release.exists());
        assert!(!stale.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_release_has_agentctl_and_agentd_and_may_have_the_gui() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let release = temporary.path().join("release");
        write_release(&release, "v1.0.0");
        validate_release_directory(&release, "v1.0.0").expect("a release from before the GUI");

        write_binary(&release.join("agent-gui"), "echo agent-gui v1.0.0");
        validate_release_directory(&release, "v1.0.0").expect("a release with the GUI");

        write_binary(&release.join("agent-gui"), "echo agent-gui v0.9.0");
        assert!(
            validate_release_directory(&release, "v1.0.0").is_err(),
            "a GUI from another build"
        );
        write_binary(&release.join("agent-gui"), "echo agent-gui v1.0.0");
        fs::write(release.join("notes.txt"), "").expect("extra file");
        assert!(
            validate_release_directory(&release, "v1.0.0").is_err(),
            "a file that is no program"
        );
        fs::remove_file(release.join("notes.txt")).expect("remove");
        fs::remove_file(release.join("agentd")).expect("remove");
        assert!(validate_release_directory(&release, "v1.0.0").is_err(), "no agentd");
    }

    #[test]
    fn the_release_archive_holds_agentctl_and_agentd_and_the_gui_has_its_own() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let extract = |name: &str, entries: &[String], expected: &[String]| {
            let archive = temporary.path().join(name);
            pack(
                &archive,
                &entries.iter().map(|entry| (entry.as_str(), "")).collect::<Vec<_>>(),
            );
            let destination = temporary.path().join(format!("{name}.extracted"));
            fs::create_dir(&destination).expect("destination");
            extract_exactly(&archive, &destination, expected)
        };
        let release = required_binary_names();
        let gui = vec![binary_name("agent-gui")];
        extract("release.tar.gz", &release, &release).expect("agentctl and agentd");
        extract("gui.tar.gz", &gui, &gui).expect("the GUI");
        assert!(
            extract("release-with-gui.tar.gz", &all_binary_names(), &release).is_err(),
            "the GUI is not in the release's archive, which updaters from before it would refuse"
        );
        assert!(extract("gui-with-more.tar.gz", &release, &gui).is_err());
    }

    /// Packs `entries`, each a name and a file's contents, into the gzipped tar `archive`, with its checksum beside it.
    fn pack(archive: &Path, entries: &[(&str, &str)]) {
        let mut package = tar::Builder::new(flate2::write::GzEncoder::new(
            File::create(archive).expect("archive"),
            flate2::Compression::fast(),
        ));
        for (name, contents) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            package
                .append_data(&mut header, name, contents.as_bytes())
                .expect("entry");
        }
        package
            .into_inner()
            .expect("archive")
            .finish()
            .expect("compressed archive");
        let digest = common::hex::encode(&Sha256::digest(fs::read(archive).expect("archive")));
        fs::write(format!("{}.sha256", archive.display()), format!("{digest}  archive\n")).expect("checksum");
    }

    #[cfg(unix)]
    #[test]
    fn an_update_adds_the_gui_to_a_release_installed_without_it() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let release = temporary.path().join("v1.0.0-macos-aarch64");
        write_release(&release, "v1.0.0");
        let archive = temporary.path().join("agent-gui-macos-aarch64.tar.gz");
        let checksum = temporary.path().join("agent-gui-macos-aarch64.tar.gz.sha256");

        pack(&archive, &[("agent-gui", "#!/bin/sh\necho agent-gui v0.9.0\n")]);
        assert!(
            add_gui_from(&release, "v1.0.0", &archive, &checksum).is_err(),
            "a GUI from another build"
        );
        assert!(!release.join("agent-gui").exists(), "and nothing is left of it");

        pack(&archive, &[("agent-gui", "#!/bin/sh\necho agent-gui v1.0.0\n")]);
        fs::write(&checksum, "0".repeat(64)).expect("wrong checksum");
        assert!(add_gui_from(&release, "v1.0.0", &archive, &checksum).is_err());

        pack(&archive, &[("agent-gui", "#!/bin/sh\necho agent-gui v1.0.0\n")]);
        add_gui_from(&release, "v1.0.0", &archive, &checksum).expect("the GUI");
        validate_release_directory(&release, "v1.0.0").expect("a release with the GUI");
    }

    #[cfg(unix)]
    #[test]
    fn activation_links_the_gui_while_the_release_has_it() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let paths = InstallPaths::new(temporary.path().join("install"), temporary.path().join("bin")).expect("paths");
        let with_gui = paths.releases().join("v1.1.0-linux-x86_64");
        let without_gui = paths.releases().join("v1.0.0-linux-x86_64");
        for (release, binaries) in [(&with_gui, all_binary_names()), (&without_gui, required_binary_names())] {
            fs::create_dir_all(release).expect("release");
            for binary in binaries {
                fs::write(release.join(binary), []).expect("binary");
            }
        }

        activate_release(&paths, &with_gui).expect("activation");
        assert_eq!(
            fs::read_link(paths.bin().join("agent-gui")).expect("link to the GUI"),
            paths.current().join("agent-gui")
        );

        activate_release(&paths, &without_gui).expect("activation");
        assert!(
            paths.bin().join("agent-gui").symlink_metadata().is_err(),
            "no link to a GUI the release lacks"
        );
        assert!(paths.bin().join("agentctl").symlink_metadata().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn managed_release_version_comes_from_the_active_package() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let release = temporary.path().join(format!("v2.3.4-preview.1-{}", package_target()));
        write_release(&release, "v2.3.4-preview.1");

        assert_eq!(
            managed_release_version(&release).expect("managed version"),
            "v2.3.4-preview.1"
        );
    }

    #[cfg(unix)]
    fn write_binary(path: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        fs::write(path, format!("#!/bin/sh\n{script}\n")).expect("binary");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("executable");
    }

    #[cfg(unix)]
    fn write_release(path: &Path, version: &str) {
        fs::create_dir_all(path).expect("release directory");
        for name in REQUIRED_BINARIES {
            write_binary(&path.join(name), &format!("echo {name} {version}"));
        }
    }

    #[cfg(unix)]
    fn inode(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt as _;
        fs::metadata(path).expect("metadata").ino()
    }

    // macOS runs a binary that is open for writing, so it is never busy there.
    #[cfg(target_os = "linux")]
    #[test]
    fn validation_runs_a_binary_once_it_is_no_longer_open_for_writing() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let release = temporary.path().join("release");
        write_release(&release, "v1.0.0");
        // As a child that another thread forks keeps the descriptor a binary was written with,
        // until it execs.
        let writer = OpenOptions::new()
            .write(true)
            .open(release.join("agentctl"))
            .expect("open for writing");

        let validated = std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                drop(writer);
            });
            validate_release_directory(&release, "v1.0.0")
        });

        validated.expect("the release runs");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn validation_fails_for_a_binary_that_stays_open_for_writing() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let release = temporary.path().join("release");
        write_release(&release, "v1.0.0");
        let _writer = OpenOptions::new()
            .write(true)
            .open(release.join("agentctl"))
            .expect("open for writing");

        let error = validate_release_directory(&release, "v1.0.0").expect_err("a busy binary does not run");

        assert!(
            matches!(&error, Error::Io(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy),
            "{error:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "local")]
    async fn publishing_replaces_a_published_release_that_does_not_run() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let paths = InstallPaths::new(temporary.path().join("install"), temporary.path().join("bin")).expect("paths");
        let source = temporary.path().join("source");
        write_release(&source, "v1.0.0");
        let published = paths.releases().join(format!("v1.0.0-{}", package_target()));
        write_release(&published, "v1.0.0");
        // As macOS does with a file it refuses to run.
        write_binary(&published.join("agentctl"), "kill -KILL $$");
        let refused = inode(&published.join("agentctl"));

        let path = publish_release(&paths, &source, "v1.0.0").await.expect("published");

        assert_eq!(path, published);
        validate_release_directory(&published, "v1.0.0").expect("the release runs");
        assert_ne!(
            inode(&published.join("agentctl")),
            refused,
            "a new file, not new contents"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "local")]
    async fn publishing_keeps_a_published_release_that_runs() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let paths = InstallPaths::new(temporary.path().join("install"), temporary.path().join("bin")).expect("paths");
        let source = temporary.path().join("source");
        write_release(&source, "v1.0.0");
        let published = paths.releases().join(format!("v1.0.0-{}", package_target()));
        write_release(&published, "v1.0.0");
        let files = REQUIRED_BINARIES.map(|name| inode(&published.join(name)));

        publish_release(&paths, &source, "v1.0.0").await.expect("published");

        assert_eq!(REQUIRED_BINARIES.map(|name| inode(&published.join(name))), files);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "local")]
    async fn publishing_over_a_release_that_does_not_run_drops_a_gui_the_package_lacks() {
        let temporary = tempfile::TempDir::new().expect("temporary directory");
        let paths = InstallPaths::new(temporary.path().join("install"), temporary.path().join("bin")).expect("paths");
        let source = temporary.path().join("source");
        write_release(&source, "v1.0.0");
        let published = paths.releases().join(format!("v1.0.0-{}", package_target()));
        write_release(&published, "v1.0.0");
        write_binary(&published.join("agentctl"), "kill -KILL $$");
        write_binary(&published.join("agent-gui"), "echo agent-gui v0.9.0");

        publish_release(&paths, &source, "v1.0.0").await.expect("published");

        assert!(!published.join("agent-gui").exists());
        validate_release_directory(&published, "v1.0.0").expect("the release runs");
    }
}
