//! The Settings page: starting at login, updates, and what this installation is.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    time::{Duration, Instant},
};

use agent::{local::home::ControlPlaneHome, upgrade::InstallPaths};
use serde::Serialize;
use ts_rs::TS;

use agent::gui::autostart;

/// How long a check for an update is trusted. GitHub answers 60 unauthenticated requests an hour.
const CHECK_INTERVAL: Duration = Duration::from_hours(1);
/// How long a check that failed is kept before the next view checks again, since a failure is usually brief.
const FAILED_CHECK_INTERVAL: Duration = Duration::from_mins(1);

/// What the Settings page shows.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../web/src/generated/")]
pub(crate) struct SettingsView {
    pub(crate) version: String,
    /// Where agentctl keeps its data.
    pub(crate) home: String,
    pub(crate) start_at_login: bool,
    pub(crate) update: UpdateView,
}

/// Whether a newer release is available, and how installing it goes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase", tag = "state")]
#[ts(export, export_to = "../web/src/generated/")]
pub(crate) enum UpdateView {
    /// This build does not update itself, and why.
    Unsupported { reason: String },
    /// The release installed is the latest.
    UpToDate,
    /// A newer release can be installed, and why the last attempt to install it failed, if it did.
    Available { version: String, failed: Option<String> },
    /// An update is installing.
    Running { version: String },
    /// The check for an update failed, and why.
    Failed { reason: String },
}

/// The settings, and the update this GUI started.
#[derive(Debug)]
pub(crate) struct Settings {
    home: ControlPlaneHome,
    agentctl: PathBuf,
    checked: Mutex<Option<(Instant, UpdateView)>>,
    /// Whether the GUI starts at login, kept since only this GUI changes it and asking the desktop can be slow. The tray
    /// follows it, as the page can change it.
    start_at_login: tokio::sync::watch::Sender<bool>,
}

impl Settings {
    pub(crate) fn new(home: ControlPlaneHome, agentctl: PathBuf) -> Self {
        Self {
            home,
            agentctl,
            checked: Mutex::default(),
            start_at_login: tokio::sync::watch::Sender::new(autostart::enabled()),
        }
    }

    /// The control-plane home this GUI serves.
    pub(crate) const fn home(&self) -> &ControlPlaneHome {
        &self.home
    }

    /// Offers again, with why it failed, the update of `version` that failed after it stopped the GUI that started
    /// it.
    pub(crate) fn with_failed_update(self, failed: Option<(String, String)>) -> Self {
        if let Some((version, reason)) = failed {
            *self.lock() = Some((
                Instant::now(),
                UpdateView::Available {
                    version,
                    failed: Some(reason),
                },
            ));
        }
        self
    }

    /// Whether the GUI starts at login.
    pub(crate) fn starts_at_login(&self) -> bool {
        *self.start_at_login.borrow()
    }

    /// Whether the GUI starts at login, as it changes.
    pub(crate) fn start_at_login_changes(&self) -> tokio::sync::watch::Receiver<bool> {
        self.start_at_login.subscribe()
    }

    pub(crate) async fn view(&self) -> SettingsView {
        SettingsView {
            version: agent::build_version().to_owned(),
            home: self.home.path().display().to_string(),
            start_at_login: self.starts_at_login(),
            update: self.update_view().await,
        }
    }

    /// The version to update to, when there is one.
    pub(crate) async fn available(&self) -> Option<String> {
        match self.update_view().await {
            UpdateView::Available { version, .. } => Some(version),
            _ => None,
        }
    }

    async fn update_view(&self) -> UpdateView {
        if agent::release_version().is_none() {
            return UpdateView::Unsupported {
                reason: "This development build does not update itself. Install a newer one with make user-install."
                    .into(),
            };
        }
        let seen = {
            let checked = self.lock();
            let trusted = |view: &UpdateView| match view {
                UpdateView::Running { .. } => Duration::MAX,
                UpdateView::Failed { .. } => FAILED_CHECK_INTERVAL,
                _ => CHECK_INTERVAL,
            };
            if let Some((at, view)) = &*checked
                && at.elapsed() < trusted(view)
            {
                return view.clone();
            }
            checked.as_ref().map(|(at, _)| *at)
        };
        let view = match InstallPaths::resolve() {
            // `agentctl self update` updates the managed installation, which a copy installed on its own is not part of,
            // and `--bin-dir` can point a copy at another installation's agentctl.
            Ok(paths) => match self.in_release(&paths) {
                Ok(true) => match agent::upgrade::available_update(&paths).await {
                    Ok((_, Some(version))) => UpdateView::Available { version, failed: None },
                    Ok((_, None)) => UpdateView::UpToDate,
                    Err(error) => UpdateView::Failed {
                        reason: format!("Could not check for updates: {error}"),
                    },
                },
                Ok(false) => UpdateView::Unsupported {
                    reason: "This copy was installed on its own and does not update itself. Install the new release the way you installed this one.".into(),
                },
                Err(error) => UpdateView::Failed {
                    reason: format!("Could not check for updates: {error}"),
                },
            },
            Err(error) => UpdateView::Failed {
                reason: error.to_string(),
            },
        };
        let mut checked = self.lock();
        // The tray and a page can check at once, and an update may have started meanwhile. What was stored since this
        // check began is newer, so it stays, and an update that is running is never shown as available again.
        if let Some((at, newer)) = &*checked
            && Some(*at) != seen
        {
            return newer.clone();
        }
        *checked = Some((Instant::now(), view.clone()));
        view
    }

    /// Whether both this GUI and the agentctl that would update it are in the managed installation's active release.
    fn in_release(&self, paths: &InstallPaths) -> Result<bool, agent::Error> {
        let gui = std::env::current_exe()?;
        Ok(agent::upgrade::runs_from_current_release(paths, &gui)?
            && agent::upgrade::runs_from_current_release(paths, &self.agentctl)?)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<(Instant, UpdateView)>> {
        self.checked.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Turns starting at login on or off.
    pub(crate) fn set_start_at_login(&self, enabled: bool) -> Result<(), String> {
        let command = enabled.then(|| autostart::this_program(self.home.path())).transpose()?;
        autostart::set(command.as_ref())?;
        self.start_at_login.send_replace(enabled);
        Ok(())
    }

    /// Starts `agentctl self update` to `offered`, the release the page showed, in a process of its own. It stops this
    /// GUI and starts the new one, so it must outlive this process. Its output goes to `gui-update.log` in the home,
    /// and a failure shows on the page.
    pub(crate) fn update(self: &std::sync::Arc<Self>, offered: &str) -> Result<(), String> {
        // Marked running while the check holds the lock, so a second request, such as from another tab, finds it.
        let (available, version) = {
            let mut checked = self.lock();
            let available = checked.clone();
            let version = match &available {
                // Another page or the tray may have checked again since this page showed its offer.
                Some((_, UpdateView::Available { version, .. })) if version != offered => {
                    return Err(format!(
                        "agentctl {version} is available now. Look at what it brings, and update again."
                    ));
                }
                Some((_, UpdateView::Available { version, .. })) => version.clone(),
                Some((_, UpdateView::Running { .. })) => return Err("An update is already running.".into()),
                _ => return Err("No update is available.".into()),
            };
            *checked = Some((
                Instant::now(),
                UpdateView::Running {
                    version: version.clone(),
                },
            ));
            drop(checked);
            (available, version)
        };
        let started = self.start_update(version);
        if started.is_err() {
            *self.lock() = available;
        }
        started
    }

    fn start_update(self: &std::sync::Arc<Self>, version: String) -> Result<(), String> {
        let log_path = self.home.path().join("gui-update.log");
        let log = std::fs::File::create(&log_path)
            .map_err(|error| format!("could not create {}: {error}", log_path.display()))?;
        let errors = log
            .try_clone()
            .map_err(|error| format!("could not open {}: {error}", log_path.display()))?;
        let mut command = std::process::Command::new(&self.agentctl);
        command
            .arg("--home")
            .arg(self.home.path())
            // The release the page showed, not one that came out since.
            .args(["self", "update", "--version", &version])
            .env(agent::gui::instance::OPEN_AFTER_UPDATE, "1")
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(errors);
        agent::local::process::configure_detached(&mut command);
        let mut child = tokio::process::Command::from(command)
            .spawn()
            .map_err(|error| format!("could not run {}: {error}", self.agentctl.display()))?;
        let settings = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            let view = match child.wait().await {
                // The update stops this GUI before it switches releases, so a GUI still here was not stopped, such
                // as one started from a development build.
                Ok(status) if status.success() => UpdateView::UpToDate,
                // The release is still there to install, so the person can try again once they have read why.
                Ok(status) => UpdateView::Available {
                    version,
                    failed: Some(last_line(&log_path).unwrap_or_else(|| format!("The update failed ({status})."))),
                },
                Err(error) => UpdateView::Available {
                    version,
                    failed: Some(format!("Could not wait for the update: {error}")),
                },
            };
            *settings.lock() = Some((Instant::now(), view));
        });
        Ok(())
    }

    /// Runs `agentctl` with `arguments` on this home and waits for it, for a change it makes on the person's behalf.
    pub(crate) async fn agentctl(&self, arguments: &[&str]) -> Result<(), String> {
        let mut command = std::process::Command::new(&self.agentctl);
        command
            .arg("--home")
            .arg(self.home.path())
            .args(arguments.iter().map(OsString::from))
            .stdin(Stdio::null());
        agent::local::process::configure_hidden(&mut command);
        let output = tokio::process::Command::from(command)
            .output()
            .await
            .map_err(|error| format!("could not run {}: {error}", self.agentctl.display()))?;
        if output.status.success() {
            Ok(())
        } else {
            let errors = String::from_utf8_lossy(&output.stderr);
            Err(errors.trim().lines().last().unwrap_or("agentctl failed").to_owned())
        }
    }
}

fn last_line(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    #[test]
    fn a_gui_started_again_after_a_failed_update_offers_it_with_why() {
        let directory = tempfile::TempDir::new().expect("home");
        let home = ControlPlaneHome::resolve(Some(directory.path())).expect("home");
        let failed = Some((
            "v9.0.0".to_owned(),
            "agentd would not stop: a session is working".to_owned(),
        ));
        let settings = Settings::new(home, directory.path().join("agentctl")).with_failed_update(failed);

        let view = settings.lock().as_ref().map(|(_, view)| view.clone());
        assert_eq!(
            view,
            Some(UpdateView::Available {
                version: "v9.0.0".into(),
                failed: Some("agentd would not stop: a session is working".into()),
            })
        );
    }

    // An agentctl whose update fails is /usr/bin/false.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_update_can_be_tried_again() {
        let directory = tempfile::TempDir::new().expect("home");
        let home = ControlPlaneHome::resolve(Some(directory.path())).expect("home");
        let settings = std::sync::Arc::new(Settings::new(home, PathBuf::from("/usr/bin/false")));
        *settings.lock() = Some((
            Instant::now(),
            UpdateView::Available {
                version: "v9.0.0".into(),
                failed: None,
            },
        ));

        settings.update("v8.0.0").expect_err("an offer since replaced");
        settings.update("v9.0.0").expect("update starts");
        let deadline = Instant::now() + Duration::from_secs(10);
        while matches!(&*settings.lock(), Some((_, UpdateView::Running { .. }))) {
            assert!(Instant::now() < deadline, "the update never ended");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let view = settings.lock().as_ref().map(|(_, view)| view.clone());
        assert!(
            matches!(&view, Some(UpdateView::Available { version, failed: Some(_) }) if version == "v9.0.0"),
            "{view:?}"
        );
        settings.update("v9.0.0").expect("the update can be tried again");
    }
}
