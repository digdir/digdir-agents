use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    path::PathBuf,
    rc::Rc,
};

use ::sandbox::{SandboxPath, mount::Mount};
use common::blocking;

use crate::{Agent, AgentId, Error, MountSpec, definitions::DefinitionSource, progress::ProvisioningState};

use super::{AgentRecord, SharedAgentStore, Wakeup};

/// How long `apply` waits to measure the agents' disks for its overcommit warning. Each one is a
/// `stat` and a read of its extents, so this only passes when the filesystem stalls.
const OVERCOMMIT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Desired state supplied by a local API client.
#[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq, serde::Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ApplyRequest {
    /// Absolute directory against which local manifest sources are resolved.
    pub source_directory: PathBuf,
    /// Absolute path of the manifest being applied, recorded for discovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_path: Option<PathBuf>,
    /// Absolute path of the file supplying declared manifest values. Defaults to `.env` beside the
    /// manifest; omitted on an update keeps the recorded path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_file: Option<PathBuf>,
    /// Host folders for the manifest's bind mounts, in place of the sources it names or for those
    /// it names none, as for `run`. Omitted on an update keeps the agent's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub binds: Vec<super::BindSource>,
    /// Fail instead of updating when the name already identifies an agent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub create_only: bool,
    /// The files that may hold real keys, such as a checkout's `.env`, that the person agreed to let
    /// the agent read, as absolute host paths. agentd refuses the request when its mounts hold any
    /// other, also on an update, unless the agent was allowed to read it before.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub allow_exposed_files: BTreeSet<PathBuf>,
    /// Make or start the agent also while the filesystem holding the sandboxes' disks is below
    /// `lowDiskThreshold`, which agentd refuses otherwise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_low_disk: bool,
    /// Agent manifest to store.
    pub agent: Agent,
}

/// Wakes reconciliation after desired state changes.
pub trait Notifier {
    /// Schedules reconciliation without blocking the API request.
    fn notify(&self, id: crate::AgentId);
}

impl Notifier for Wakeup {
    fn notify(&self, id: crate::AgentId) {
        self.notify(id);
    }
}

/// Agent control plane facade for desired-state operations.
pub struct ControlPlane {
    pub(super) store: SharedAgentStore,
    pub(super) notifier: Rc<dyn Notifier>,
    provisioning: ProvisioningState,
    immediate_stops: ImmediateStops,
    volumes: Rc<dyn crate::volumes::VolumeStore>,
    sandboxes: Option<Rc<crate::sandbox::Service>>,
    pub(super) bundled: Option<super::bundled::Bundled>,
    host_disk: Option<super::HostDisk>,
}

/// Agents whose stop ends their sandbox at once, without letting the guest shut down.
///
/// The Control Plane records the request and the reconciler carries it out, also by cutting
/// short a graceful stop already under way. Each request belongs to the generation that stored
/// the stop, so only a start stored after it can supersede it.
#[derive(Clone, Default)]
pub struct ImmediateStops {
    requested: Rc<RefCell<HashMap<AgentId, u64>>>,
    changed: Rc<tokio::sync::Notify>,
}

impl ImmediateStops {
    /// Asks for the agent's stop stored at `generation` to be immediate, waking a graceful stop
    /// under way.
    pub(crate) fn request(&self, id: AgentId, generation: u64) {
        self.requested.borrow_mut().insert(id, generation);
        self.changed.notify_waiters();
    }

    /// The generation of the stop asked to be immediate, forgetting the request.
    pub(crate) fn take(&self, id: AgentId) -> Option<u64> {
        self.requested.borrow_mut().remove(&id)
    }

    /// Forgets a request that a start stored at `generation` superseded. A pass that read the
    /// agent before its stop was stored sees an older generation and keeps the request.
    pub(crate) fn supersede(&self, id: AgentId, generation: u64) {
        let mut requested = self.requested.borrow_mut();
        if requested.get(&id).is_some_and(|stop| *stop < generation) {
            requested.remove(&id);
        }
    }

    /// Completes, forgetting the request, once the agent's stop is asked to be immediate, and
    /// returns the generation of that stop.
    pub(crate) async fn requested(&self, id: AgentId) -> u64 {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            // Registered before the check, so a request between the two still wakes it.
            changed.as_mut().enable();
            if let Some(generation) = self.take(id) {
                return generation;
            }
            changed.await;
        }
    }
}

impl ControlPlane {
    /// Creates an agent control plane facade.
    #[must_use]
    pub fn new(store: SharedAgentStore, notifier: Rc<dyn Notifier>) -> Self {
        Self {
            store,
            notifier,
            provisioning: ProvisioningState::default(),
            immediate_stops: ImmediateStops::default(),
            volumes: Rc::new(crate::volumes::memory::InMemoryVolumeStore::new()),
            sandboxes: None,
            bundled: None,
            host_disk: None,
        }
    }

    /// Shows on every agent whether the filesystem holding its disk is low on space.
    #[must_use]
    pub fn with_host_disk(mut self, host_disk: super::HostDisk) -> Self {
        self.host_disk = Some(host_disk);
        self
    }

    /// Runs agents from `definitions`, keeping its copies of them in `home`, agentd's home, which
    /// no folder given for a bind mount may hold or be in.
    #[must_use]
    pub fn with_bundled(mut self, definitions: crate::bundled::Definitions, home: PathBuf) -> Self {
        self.bundled = Some(super::bundled::Bundled::new(definitions, home));
        self
    }

    /// Keeps an agent's selected secret file out of the directories volumes copy, as out of
    /// bind mounts.
    #[must_use]
    pub fn with_volumes(mut self, volumes: Rc<dyn crate::volumes::VolumeStore>) -> Self {
        self.volumes = volumes;
        self
    }

    /// Shares requests for immediate stops with the reconciler that carries them out.
    #[must_use]
    pub fn with_immediate_stops(mut self, immediate_stops: ImmediateStops) -> Self {
        self.immediate_stops = immediate_stops;
        self
    }

    /// The space on the host filesystem holding the sandboxes' disks, as last measured, or `None`
    /// when nothing measures it.
    #[must_use]
    pub fn host_disk(&self) -> Option<crate::local::disk::DiskSpace> {
        self.host_disk.as_ref().and_then(super::HostDisk::space)
    }

    /// Measures the root filesystem of each agent it gets or lists through `sandboxes`.
    #[must_use]
    pub fn with_sandboxes(mut self, sandboxes: Rc<crate::sandbox::Service>) -> Self {
        self.sandboxes = Some(sandboxes);
        self
    }

    /// Projects the reconciler's in-memory provisioning state onto returned agents.
    #[must_use]
    pub fn with_provisioning(mut self, provisioning: ProvisioningState) -> Self {
        self.provisioning = provisioning;
        self
    }

    /// Stores desired state and returns without waiting for reconciliation.
    ///
    /// # Errors
    ///
    /// Returns an error when the request is invalid, changes an immutable field, conflicts with deletion,
    /// or cannot be stored.
    pub async fn apply(&self, request: ApplyRequest) -> Result<Agent, Error> {
        // Boxed, as storing is a large future of its own.
        let applied = Box::pin(self.store_applied(request)).await?;
        Ok(self.with_overcommit(applied).await)
    }

    /// Stores the desired state `request` gives, as [`Self::apply`] does, without its warnings.
    async fn store_applied(&self, request: ApplyRequest) -> Result<Agent, Error> {
        let given = self.validate_bind_sources(&request.binds).await?;
        // Boxed, as preparing reads the filesystem through several steps that would otherwise
        // make every caller's future as large.
        let prepared = Box::pin(self.prepare_local(
            request.source_directory,
            request.manifest_path,
            request.env_file,
            request.agent,
        ))
        .await?;
        let name = prepared.agent.metadata.name.clone();
        let run_state = prepared.agent.spec.run_state;

        loop {
            let result = match self.store.get_by_name(&name).await {
                Ok(current) => {
                    if request.create_only {
                        return Err(Error::Invalid(format!("an agent named {name:?} already exists")));
                    }
                    if current.agent.metadata.deletion_timestamp.is_some() {
                        return Err(Error::Conflict);
                    }
                    if !prepared.same_definition(&current) {
                        return Err(name_clash(&name, &current));
                    }
                    // An update that gives no folders keeps the agent's, as its mounts cannot change.
                    let given = if request.binds.is_empty() {
                        current
                            .bindings
                            .iter()
                            .map(|(target, source)| super::BindSource {
                                source: source.clone(),
                                target: Some(target.clone()),
                            })
                            .collect()
                    } else {
                        given.clone()
                    };
                    let mut bound = prepared.clone();
                    Box::pin(bound.bind(&given)).await?;
                    let mut desired = bound.agent;
                    validate_immutable_fields(&current, &desired)?;
                    desired.spec.set_run_state(applied_run_state(run_state, Some(&current)));
                    self.admit_start(Some(&current.agent), &desired, request.allow_low_disk)
                        .await?;
                    let mut record = AgentRecord {
                        id: current.id,
                        source_directory: prepared.source_directory.clone(),
                        manifest_path: prepared.manifest_path.clone().or_else(|| current.manifest_path.clone()),
                        env_file: prepared.env_file.clone().or_else(|| current.env_file.clone()),
                        agent: desired,
                        // Decided when the agent was created.
                        optional_mount_sources: current.optional_mount_sources.clone(),
                        volume_revisions: current.volume_revisions.clone(),
                        origin: prepared.origin.clone(),
                        lifetime: current.lifetime,
                        bindings: bound.bindings,
                        exposed_files: BTreeSet::new(),
                    };
                    // What the agent could read before was agreed to, so only another file asks again.
                    let allowed = request
                        .allow_exposed_files
                        .union(&current.exposed_files)
                        .cloned()
                        .collect();
                    self.check_exposed_files(&mut record, &allowed).await?;
                    // The folders it was given count too: `run` finds an agent by them.
                    if current.agent.spec == record.agent.spec
                        && current.source_directory == record.source_directory
                        && current.manifest_path == record.manifest_path
                        && current.env_file == record.env_file
                        && current.bindings == record.bindings
                        && current.exposed_files == record.exposed_files
                    {
                        self.notifier.notify(current.id);
                        return Ok(self.resource(current));
                    }

                    let expected_generation = current.agent.metadata.generation;
                    record.agent.metadata.generation = expected_generation + 1;
                    record.agent.metadata.restart_timestamp = current.agent.metadata.restart_timestamp;
                    record.agent.status = current.agent.status.clone();
                    self.store
                        .put(record.clone(), expected_generation)
                        .await
                        .map(|()| record)
                }
                Err(Error::NotFound) => {
                    let mut new = prepared.clone();
                    Box::pin(new.bind(&given)).await?;
                    new.agent.spec.set_run_state(applied_run_state(run_state, None));
                    self.admit_start(None, &new.agent, request.allow_low_disk).await?;
                    Box::pin(self.create(&new, crate::Lifetime::UntilDeleted, &request.allow_exposed_files)).await
                }
                Err(error) => return Err(error),
            };

            match result {
                Err(Error::Conflict) => {}
                Err(error) => return Err(error),
                Ok(record) => {
                    self.notifier.notify(record.id);
                    let progress = self.provisioning.summary(record.id);
                    return Ok(projected(record, progress));
                }
            }
        }
    }

    /// Adds to `applied` the warning that the agents' root disks can grow past the free space on
    /// a filesystem holding them, the applied agent's among them.
    ///
    /// It is worked out on apply, when the person chooses capacities, rather than on every read,
    /// since it measures every agent's disk. The agent is stored by then, so a failure to work it
    /// out, or a measurement that takes longer than [`OVERCOMMIT_DEADLINE`], only leaves it out.
    async fn with_overcommit(&self, mut applied: Agent) -> Agent {
        let Some(sandboxes) = &self.sandboxes else {
            return applied;
        };
        match tokio::time::timeout(OVERCOMMIT_DEADLINE, self.overcommit(sandboxes)).await {
            Ok(Ok(warning)) => applied.status.conditions.extend(warning),
            Ok(Err(error)) => tracing::debug!(%error, "could not compare the agents' disks with free space"),
            Err(_) => tracing::debug!(
                deadline = ?OVERCOMMIT_DEADLINE,
                "gave up comparing the agents' disks with free space"
            ),
        }
        applied
    }

    /// Works out the warning [`Self::with_overcommit`] adds, if any.
    async fn overcommit(&self, sandboxes: &crate::sandbox::Service) -> Result<Option<crate::Condition>, Error> {
        let records = self
            .store
            .list()
            .await?
            .into_iter()
            .filter(|record| record.agent.metadata.deletion_timestamp.is_none())
            .collect::<Vec<_>>();
        Ok(sandboxes
            .root_disk_room(&records)
            .await?
            .into_iter()
            .find_map(|(space, room)| super::host_disk::overcommitted(space, room)))
    }

    /// Records in `record` the files that may hold real keys in its bind mounts, once the person has
    /// agreed to each of them in `allowed`, and refuses one that would expose an agent's environment
    /// file in a sandbox.
    ///
    /// The agent can reach the internet, so it may read such a file only when the person agreed to
    /// that file. An environment file holds the real values that mediation exists to keep out of
    /// sandboxes, so no agent may see one: neither in this agent's bind mounts, nor this agent's in
    /// another agent's or in a volume's copy, which any agent may mount. The mounts checked are those
    /// the agent's sandbox gets, with canonical sources: an optional source that has since moved,
    /// such as through a symbolic link, keeps the directory the agent was created with.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ExposedFiles`] naming every such file in its bind mounts when the person has
    /// not agreed to them all.
    pub(super) async fn check_exposed_files(
        &self,
        record: &mut AgentRecord,
        allowed: &BTreeSet<PathBuf>,
    ) -> Result<(), Error> {
        let own = environment_file(record).await?;
        let mut environment_files = own.iter().cloned().collect::<Vec<_>>();
        let mut others = Vec::new();
        for other in self.store.list().await? {
            if other.id == record.id || other.agent.metadata.deletion_timestamp.is_some() {
                continue;
            }
            environment_files.extend(present_environment_file(&other).await?);
            others.push(other);
        }
        let folders = record
            .indexed_sandbox_mounts()
            .filter_map(|(_, mount)| match mount {
                Mount::Bind { source, target, .. } => Some((source, Some(target))),
                _ => None,
            })
            .collect();
        let found = crate::exposed::find(folders, environment_files).await?;
        record.exposed_files = crate::exposed::consented(found, allowed)?;

        // This agent's environment file, in what other agents see.
        let Some(own) = own else {
            return Ok(());
        };
        let secret_file = &own.file;
        let mut mounts = Vec::new();
        for volume in self.volumes.list().await? {
            let crate::volumes::VolumeSpec::Copy { source } = volume.volume.spec;
            let name = format!("Volume {:?}", volume.volume.metadata.name);
            // Agents may still mount revisions of an earlier source.
            let sources = std::iter::once(source)
                .chain(
                    volume
                        .volume
                        .status
                        .revisions
                        .into_iter()
                        .map(|revision| revision.source),
                )
                .collect::<BTreeSet<_>>();
            mounts.extend(sources.into_iter().map(|source| (name.clone(), "copies", source)));
        }
        for other in &others {
            mounts.extend(
                bind_mount_sources(other)
                    .into_iter()
                    .map(|(_, source)| (format!("Agent {:?}", other.agent.metadata.name), "bind-mounts", source)),
            );
        }
        for (mount, verb, source) in &mounts {
            if secret_file.starts_with(source) {
                return Err(Error::Invalid(format!(
                    "{mount} {verb} {} which contains {}, the environment file of agent {:?}, so its sandbox would \
                     see the real values.\n\n{}",
                    source.display(),
                    secret_file.display(),
                    record.agent.metadata.name,
                    crate::exposed::MOVING_OFF,
                )));
            }
        }
        Ok(())
    }

    /// Gets desired and most recently observed state.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent does not exist or storage fails.
    pub async fn get(&self, name: &str) -> Result<Agent, Error> {
        let record = self.store.get_by_name(name).await?;
        Ok(self.measured(record).await)
    }

    /// Lists every active agent ordered by name.
    ///
    /// # Errors
    ///
    /// Returns an error when storage cannot be read.
    pub async fn list(&self) -> Result<Vec<Agent>, Error> {
        let records = self.store.list().await?;
        Ok(futures_util::future::join_all(records.into_iter().map(|record| self.measured(record))).await)
    }

    /// Reads an agent's stored status and the complete progress of its latest
    /// pass. When `output` names that pass, only later output is included.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent does not exist or storage fails.
    pub async fn progress(
        &self,
        name: &str,
        output: Option<crate::progress::OutputPosition>,
    ) -> Result<(crate::Status, Option<crate::progress::Provisioning>), Error> {
        let record = self.store.get_by_name(name).await?;
        let provisioning = self.provisioning.get(record.id).map(|mut provisioning| {
            if let Some(output) = output.filter(|output| output.pass == provisioning.pass) {
                provisioning.progress = provisioning.progress.output_from(output.sequence);
            }
            provisioning
        });
        Ok((record.agent.status, provisioning))
    }

    /// Resolves the closest agent source directory containing `directory`.
    ///
    /// # Errors
    ///
    /// Returns an error when no agent matches, several are found equally close, or
    /// storage cannot be read.
    pub async fn resolve_directory(&self, directory: &std::path::Path) -> Result<Agent, Error> {
        self.resolve_directory_variant(directory, None).await
    }

    /// Resolves the closest agent associated with `directory`, optionally by
    /// the variant encoded in its recorded leaf manifest filename.
    ///
    /// When several closest agents tie without an explicit variant, exactly one
    /// agent originating from the default `agent.yaml` manifest is preferred.
    ///
    /// # Errors
    ///
    /// Returns an error when no agent matches, selection remains ambiguous, or
    /// storage cannot be read.
    pub async fn resolve_directory_variant(
        &self,
        directory: &std::path::Path,
        variant: Option<&crate::AgentVariantName>,
    ) -> Result<Agent, Error> {
        if !directory.is_absolute() {
            return Err(Error::Invalid("directory must be absolute".into()));
        }
        let directory = canonical_or_original(directory).await;
        let records = self.store.list().await?;
        let definition_sources = definition_sources(&records, &directory).await?;
        let mut matches = Vec::new();
        for (record, definition_source) in records.into_iter().zip(definition_sources) {
            // How close a match is: its depth, then whether it is one of the agent's own
            // directories rather than its definition source, which loses a tie.
            let mut closest: Option<(usize, bool)> = None;
            let sources = association_directories(&record)
                .map(|source| (source, true))
                .chain(definition_source.map(|source| (source, false)));
            for (source, own) in sources {
                let source = canonical_or_original(&source).await;
                if directory.starts_with(&source) {
                    closest = closest.max(Some((source.components().count(), own)));
                }
            }
            if let Some(closeness) = closest {
                matches.push((record, closeness));
            }
        }
        let Some(closest) = matches.iter().map(|(_, closeness)| *closeness).max() else {
            return Err(Error::NotFound);
        };
        matches.retain(|(_, closeness)| *closeness == closest);
        if let Some(variant) = variant {
            let filename = variant.filename();
            matches.retain(|(record, _)| {
                record
                    .manifest_path
                    .as_deref()
                    .and_then(std::path::Path::file_name)
                    .is_some_and(|name| name == filename.as_str())
            });
            if matches.is_empty() {
                return Err(Error::Invalid(format!(
                    "no agent associated with this directory was applied from {filename}"
                )));
            }
        } else if matches.len() > 1
            && matches
                .iter()
                .all(|(record, _)| record.source_directory == matches[0].0.source_directory)
        {
            // Variants of one definition prefer its `agent.yaml`. Agents from different
            // definitions stay ambiguous, as nothing says which one is meant.
            let defaults = matches
                .iter()
                .enumerate()
                .filter_map(|(index, (record, _))| {
                    let filename = record
                        .manifest_path
                        .as_deref()
                        .and_then(std::path::Path::file_name)
                        .or_else(|| Some(std::ffi::OsStr::new(crate::manifest::MANIFEST_FILE)));
                    (filename == Some(std::ffi::OsStr::new(crate::manifest::MANIFEST_FILE))).then_some(index)
                })
                .collect::<Vec<_>>();
            if let [index] = defaults.as_slice() {
                return Ok(self.resource(matches.swap_remove(*index).0));
            }
        }
        if matches.len() != 1 {
            let mut names = matches
                .iter()
                .map(|(record, _)| record.agent.metadata.name.clone())
                .collect::<Vec<_>>();
            names.sort();
            return Err(Error::Invalid(format!(
                "more than one agent is found here ({}); pass --agent NAME or --variant VARIANT",
                names.join(", ")
            )));
        }
        matches
            .pop()
            .map(|(record, _)| self.resource(record))
            .ok_or(Error::NotFound)
    }

    /// Records whether an agent's sandbox runs and returns the agent as stored,
    /// without waiting for the reconciler to stop or start it. A change is a new
    /// generation; setting the run state the agent already has changes nothing.
    /// Running is a [`Self::start`] that does not allow a low disk.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent does not exist, is being deleted, or
    /// cannot be stored, or as [`Self::start`] says.
    pub async fn set_run_state(&self, name: &str, state: crate::RunState) -> Result<Agent, Error> {
        if state == crate::RunState::Running {
            return self.start(name, false).await;
        }
        let record = self
            .change_desired(name, |agent| {
                let changed = agent.spec.run_state() != state;
                agent.spec.set_run_state(state);
                Ok(changed)
            })
            .await?;
        Ok(self.resource(record))
    }

    /// Records an agent as running, as [`Self::set_run_state`] does. A stopped agent is not
    /// started while the filesystem holding the sandboxes' disks is low, unless `allow_low_disk`.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent does not exist, is being deleted, cannot be stored, or is
    /// stopped while the filesystem is low and `allow_low_disk` is not given.
    pub async fn start(&self, name: &str, allow_low_disk: bool) -> Result<Agent, Error> {
        // Measuring the free space takes a while, so it comes before the change, which is retried
        // on a concurrent write. An agent stopped meanwhile is a conflict rather than started
        // unchecked.
        let checked = self.store.get_by_name(name).await?.agent.spec.is_stopped();
        if checked {
            self.admit(allow_low_disk).await?;
        }
        let record = self
            .change_desired(name, |agent| {
                if !agent.spec.is_stopped() {
                    return Ok(false);
                }
                if !checked {
                    return Err(Error::Conflict);
                }
                agent.spec.set_run_state(crate::RunState::Running);
                Ok(true)
            })
            .await?;
        Ok(self.resource(record))
    }

    /// Refuses to make or start a sandbox while the filesystem holding the sandboxes' disks is
    /// low, unless `allow_low_disk`; see [`super::HostDisk::admit`].
    pub(super) async fn admit(&self, allow_low_disk: bool) -> Result<(), Error> {
        match &self.host_disk {
            Some(host_disk) => host_disk.admit(allow_low_disk).await,
            None => Ok(()),
        }
    }

    /// Refuses `desired` as [`Self::admit`] does when it starts an agent: a new one, when `current`
    /// is `None`, or one `current` has stopped. An agent already running keeps the space it holds.
    async fn admit_start(&self, current: Option<&Agent>, desired: &Agent, allow_low_disk: bool) -> Result<(), Error> {
        let starts = !desired.spec.is_stopped() && current.is_none_or(|current| current.spec.is_stopped());
        if starts {
            self.admit(allow_low_disk).await
        } else {
            Ok(())
        }
    }

    /// Records an agent as stopped, as [`Self::set_run_state`] does, and has the reconciler end
    /// its sandbox at once instead of letting the guest shut down.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent does not exist, is being deleted, or cannot be stored.
    pub async fn stop_now(&self, name: &str) -> Result<Agent, Error> {
        let id = self.store.get_by_name(name).await?.id;
        let stopping = self.set_run_state(name, crate::RunState::Stopped).await?;
        // Requested once the stop's generation is known; a graceful stop a pass began meanwhile
        // is cut short by it.
        self.immediate_stops.request(id, stopping.metadata.generation);
        Ok(stopping)
    }

    /// Records a restart of an agent as a new generation and returns the agent as stored, without
    /// waiting for the reconciler to carry it out. The reconciler stops the sandbox as a stop
    /// does, then starts it on the same disk; a stopped agent is started. With `now`, the stop
    /// ends the sandbox at once, as [`Self::stop_now`] does.
    ///
    /// The restart is stored with the run state, so no other write can come between its stop and
    /// its start, and the reconciler finishes it even when the client goes away.
    ///
    /// # Errors
    ///
    /// Returns an error when the agent does not exist, is being deleted, or cannot be stored.
    pub async fn restart(&self, name: &str, now: bool) -> Result<Agent, Error> {
        let requested = time::OffsetDateTime::now_utc();
        let record = self
            .change_desired(name, |agent| {
                agent.spec.set_run_state(crate::RunState::Running);
                agent.metadata.restart_timestamp = Some(requested);
                Ok(true)
            })
            .await?;
        if now {
            self.immediate_stops
                .request(record.id, record.agent.metadata.generation);
        }
        Ok(self.resource(record))
    }

    /// Stores `change` to an agent's desired state as a new generation, retrying it on a
    /// concurrent write, wakes the reconciler and returns the agent as stored. When `change`
    /// reports that it changed nothing, nothing is stored and the reconciler is only woken. When
    /// it fails, nothing is stored.
    async fn change_desired(
        &self,
        name: &str,
        change: impl Fn(&mut Agent) -> Result<bool, Error>,
    ) -> Result<AgentRecord, Error> {
        loop {
            let mut record = self.store.get_by_name(name).await?;
            if record.agent.metadata.deletion_timestamp.is_some() {
                return Err(Error::Conflict);
            }
            if change(&mut record.agent)? {
                let expected_generation = record.agent.metadata.generation;
                record.agent.metadata.generation = expected_generation + 1;
                match self.store.put(record.clone(), expected_generation).await {
                    Ok(()) => {}
                    Err(Error::Conflict) => continue,
                    Err(error) => return Err(error),
                }
            }
            self.notifier.notify(record.id);
            return Ok(record);
        }
    }

    /// Marks an agent for asynchronous release. Repeated deletion is safe.
    ///
    /// # Errors
    ///
    /// Returns an error when the deletion marker cannot be stored.
    pub async fn delete(&self, name: &str) -> Result<(), Error> {
        match self.store.mark_deleting(name).await {
            Ok(record) => {
                self.notifier.notify(record.id);
                Ok(())
            }
            Err(Error::NotFound) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl ControlPlane {
    /// Like [`Self::resource`], and with the host storage the agent's root filesystem takes.
    ///
    /// It is measured for each request rather than kept in status, since measuring one file per agent is
    /// cheaper than keeping a stored copy current, also for a stopped agent no reconciler visits.
    /// An agent whose sandbox cannot be measured is returned without it.
    async fn measured(&self, record: AgentRecord) -> Agent {
        let usage = match &self.sandboxes {
            Some(sandboxes) => sandboxes.root_filesystem_usage(&record).await.unwrap_or_else(|error| {
                tracing::debug!(agent = %record.agent.metadata.name, %error, "could not measure root filesystem");
                None
            }),
            None => None,
        };
        let mut agent = self.resource(record);
        agent.status.root_filesystem = usage;
        agent
    }

    /// Converts a stored record to its API representation, projecting
    /// provisioning progress, provenance and volume revisions into status.
    pub(super) fn resource(&self, record: AgentRecord) -> Agent {
        let progress = self.provisioning.summary(record.id);
        let mut agent = projected(record, progress);
        agent
            .status
            .conditions
            .extend(self.host_disk.as_ref().and_then(super::HostDisk::condition));
        agent
    }
}

/// The agent a stored record holds, with the `progress` of its pass, its phase, origin, provenance and
/// the revisions of the volumes it mounts projected into status.
pub(super) fn projected(record: AgentRecord, progress: Option<crate::progress::Provisioning>) -> Agent {
    let mut agent = record.agent;
    agent.status.progress = progress;
    agent.metadata.agent_id = Some(record.id);
    agent.status.volumes = agent
        .spec
        .sandbox
        .mounts
        .iter()
        .filter_map(|mount| match mount {
            crate::MountSpec::Volume { volume, target, .. } => Some(crate::MountedVolume {
                target: target.clone(),
                volume: volume.clone(),
                revision: record.volume_revisions.get(target)?.as_ref().map(|pin| pin.revision),
            }),
            _ => None,
        })
        .collect();
    agent.status.provenance = Some(crate::Provenance {
        source_directory: record.source_directory,
        manifest_path: record.manifest_path,
        env_file: record.env_file,
    });
    agent.status.origin = Some(record.origin);
    agent.status.lifetime = (record.lifetime != crate::Lifetime::UntilDeleted).then_some(record.lifetime);
    agent.status.bindings = record.bindings;
    agent.status.phase = Some(agent.work_out_phase());
    agent
}

/// The run state an apply stores: the manifest's, else the agent's own, so
/// applying a manifest that omits it never stops or starts the agent.
pub(super) fn applied_run_state(requested: Option<crate::RunState>, current: Option<&AgentRecord>) -> crate::RunState {
    requested
        .or_else(|| current.map(|current| current.agent.spec.run_state()))
        .unwrap_or_default()
}

pub(super) fn validate_immutable_fields(current: &AgentRecord, desired: &Agent) -> Result<(), Error> {
    if current.agent.spec.sandbox.image != desired.spec.sandbox.image {
        return Err(Error::Immutable("spec.sandbox.image"));
    }
    if current.agent.spec.sandbox.platform != desired.spec.sandbox.platform {
        return Err(Error::Immutable("spec.sandbox.platform"));
    }
    if current.agent.spec.sandbox.init_system != desired.spec.sandbox.init_system {
        return Err(Error::Immutable("spec.sandbox.initSystem"));
    }
    if current.agent.spec.sandbox.resources.root_filesystem.mode()
        != desired.spec.sandbox.resources.root_filesystem.mode()
    {
        return Err(Error::Immutable("spec.sandbox.resources.rootFilesystem.mode"));
    }
    if current.agent.spec.sandbox.mounts != desired.spec.sandbox.mounts {
        return Err(Error::Immutable("spec.sandbox.mounts"));
    }
    if current.agent.spec.home != desired.spec.home {
        return Err(Error::Immutable("spec.home"));
    }
    // An agent that allowed all hosts may have resolved an allowed name with a DNS resolver of its
    // own, and its network keeps that answer. A list counts only answers from the platform's DNS,
    // so the agent starts again without them.
    if current.agent.spec.network.allow == crate::NetworkAllow::All
        && desired.spec.network.allow != crate::NetworkAllow::All
    {
        return Err(Error::Immutable("spec.network.allow"));
    }
    let current_kinds = current
        .agent
        .spec
        .harnesses
        .iter()
        .map(|harness| harness.kind)
        .collect::<std::collections::BTreeSet<_>>();
    let desired_kinds = desired
        .spec
        .harnesses
        .iter()
        .map(|harness| harness.kind)
        .collect::<std::collections::BTreeSet<_>>();
    if current_kinds != desired_kinds {
        return Err(Error::Immutable("spec.harnesses.type"));
    }
    let current_auth = current
        .agent
        .spec
        .harnesses
        .iter()
        .map(|harness| (harness.kind, harness.auth))
        .collect::<std::collections::BTreeSet<_>>();
    let desired_auth = desired
        .spec
        .harnesses
        .iter()
        .map(|harness| (harness.kind, harness.auth))
        .collect::<std::collections::BTreeSet<_>>();
    if current_auth != desired_auth {
        return Err(Error::Immutable("spec.harnesses.auth"));
    }
    Ok(())
}

/// Another definition's agent has the name: nothing about this agent changed, so it is not an immutable field.
fn name_clash(name: &str, other: &AgentRecord) -> Error {
    let from = match &other.origin {
        crate::Origin::Reference { reference, .. } => format!("from definition {reference:?}"),
        crate::Origin::Local => format!("from {}", other.source_directory.display()),
    };
    Error::Invalid(format!(
        "an agent named {name:?} was already applied {from}; choose another name in metadata.name or pass `--name`"
    ))
}

/// Resolves each bind mount's source, the one `given` for it or else the manifest's, returning the
/// canonical sources of the optional ones that exist, and the given ones that differ from the
/// manifest's, by target. The `given` sources are canonical.
///
/// A required source is replaced by its canonical form, so the sandbox keeps the directory it was
/// created with. An optional one keeps the path it declares, so that applying the same manifest
/// again compares equal whether the directory has since appeared or disappeared.
pub(super) async fn resolve_mount_sources(
    agent: &mut Agent,
    source_directory: &std::path::Path,
    given: &[super::BindSource],
) -> Result<(BTreeMap<SandboxPath, PathBuf>, BTreeMap<SandboxPath, PathBuf>), Error> {
    let mut chosen = given_sources(&agent.spec.sandbox.mounts, given)?;
    let mut optional_sources = BTreeMap::new();
    let mut bindings = BTreeMap::new();
    for (index, mount) in agent.spec.sandbox.mounts.iter_mut().enumerate() {
        let MountSpec::Bind {
            source,
            target,
            optional,
            ..
        } = mount
        else {
            continue;
        };
        let field = format!("spec.sandbox.mounts[{index}].source");
        let declared = source
            .as_deref()
            .map(|source| crate::manifest::resolve_host_path(source_directory, source, &field))
            .transpose()?;
        let unresolved = match (chosen.remove(&index), declared) {
            (Some(given), declared) => {
                // A folder that is the manifest's own source is not one the agent was given.
                let declared = match declared {
                    Some(declared) => Some(canonical_or_original(&declared).await),
                    None => None,
                };
                if declared.as_ref() != Some(&given) {
                    bindings.insert(target.clone(), given.clone());
                }
                given
            }
            (None, Some(declared)) => declared,
            (None, None) => {
                return Err(Error::Invalid(format!(
                    "spec.sandbox.mounts[{index}] names no source, so it needs a folder for {}: \
                     give one with `--mount FOLDER`, or as the folder of `agentctl run DEFINITION FOLDER`",
                    target.as_str()
                )));
            }
        };
        if *optional {
            *source = Some(unresolved.clone());
            let present = tokio::fs::try_exists(&unresolved).await.map_err(|error| {
                Error::Invalid(format!("{field} {} cannot be checked: {error}", unresolved.display()))
            })?;
            if !present {
                continue;
            }
        }
        let resolved = common::fs::canonicalize_async(&unresolved)
            .await
            .map_err(|error| Error::Invalid(format!("{field} {} cannot be resolved: {error}", unresolved.display())))?;
        if !tokio::fs::metadata(&resolved).await?.is_dir() {
            return Err(Error::Invalid(format!(
                "{field} {} must identify a directory",
                resolved.display()
            )));
        }
        if *optional {
            optional_sources.insert(target.clone(), resolved);
            continue;
        }
        *source = Some(resolved);
    }
    Ok((optional_sources, bindings))
}

/// Which bind mount, by its index, each of the `given` sources is for: the one with its target, or
/// the one without a source.
fn given_sources(mounts: &[MountSpec], given: &[super::BindSource]) -> Result<BTreeMap<usize, PathBuf>, Error> {
    let mut chosen = BTreeMap::new();
    for bind in given {
        let index = if let Some(target) = &bind.target {
            mounts
                .iter()
                .position(|mount| matches!(mount, MountSpec::Bind { target: bound, .. } if bound == target))
                .ok_or_else(|| Error::Invalid(format!("the manifest has no bind mount at {}", target.as_str())))?
        } else {
            let unsourced = mounts
                .iter()
                .enumerate()
                .filter(|(_, mount)| matches!(mount, MountSpec::Bind { source: None, .. }))
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            match unsourced.as_slice() {
                [index] => *index,
                [] => {
                    return Err(Error::Invalid(format!(
                        "the manifest has no bind mount without a source for {} to fill; name the target \
                         of the one it replaces, as `--mount SOURCE:TARGET`",
                        bind.source.display()
                    )));
                }
                _ => {
                    return Err(Error::Invalid(format!(
                        "the manifest has {} bind mounts without a source; name each one's target, as \
                         `--mount SOURCE:TARGET`",
                        unsourced.len()
                    )));
                }
            }
        };
        if chosen.insert(index, bind.source.clone()).is_some() {
            return Err(Error::Invalid(format!(
                "two folders are given for spec.sandbox.mounts[{index}]"
            )));
        }
    }
    Ok(chosen)
}

pub(super) fn validate_request_paths(
    source_directory: &std::path::Path,
    manifest_path: Option<&std::path::Path>,
    env_file: Option<&std::path::Path>,
) -> Result<(), Error> {
    if !source_directory.is_absolute() {
        return Err(Error::Invalid("sourceDirectory must be absolute".into()));
    }
    if let Some(manifest) = manifest_path
        && manifest.parent() != Some(source_directory)
    {
        return Err(Error::Invalid(
            "manifestPath must name a file in sourceDirectory".into(),
        ));
    }
    if let Some(env_file) = env_file
        && !env_file.is_absolute()
    {
        return Err(Error::Invalid("envFile must be absolute".into()));
    }
    Ok(())
}

/// The canonical source of each bind mount the agent's sandbox gets, named by its field.
fn bind_mount_sources(record: &AgentRecord) -> Vec<(String, PathBuf)> {
    record
        .indexed_sandbox_mounts()
        .filter_map(|(index, mount)| match mount {
            Mount::Bind { source, .. } => Some((format!("spec.sandbox.mounts[{index}]"), source)),
            _ => None,
        })
        .collect()
}

async fn canonical_or_original(path: &std::path::Path) -> PathBuf {
    common::fs::canonicalize_async(path)
        .await
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Rejects copying the host directory `source`, named by `field`, into sandboxes when it holds an
/// active agent's environment file, whose real values the sandboxes would see. `source` is
/// canonical. Applying a volume refuses such a file already, so this catches an agent applied
/// since that reads one.
///
/// # Errors
///
/// Returns [`Error::Invalid`] naming the file, or an error when the agents cannot be read.
pub(crate) async fn reject_secrets_in_copy(
    agents: &dyn super::AgentStore,
    field: &str,
    source: &std::path::Path,
) -> Result<(), Error> {
    for applied in environment_files(agents).await? {
        if applied.file.starts_with(source) {
            return Err(Error::Invalid(format!(
                "{field} copies {} which contains {}, the environment file of {}, so the sandboxes would see its \
                 real values.\n\n{}",
                source.display(),
                applied.file.display(),
                applied.agent,
                crate::exposed::MOVING_OFF,
            )));
        }
    }
    Ok(())
}

/// The environment files the active agents read values from, each with the agent that reads it, while
/// the file exists.
///
/// # Errors
///
/// Returns an error when the agents cannot be read.
pub(crate) async fn environment_files(agents: &dyn super::AgentStore) -> Result<Vec<crate::exposed::Applied>, Error> {
    let mut files = Vec::new();
    for agent in agents.list().await? {
        if agent.agent.metadata.deletion_timestamp.is_none() {
            files.extend(present_environment_file(&agent).await?);
        }
    }
    Ok(files)
}

/// The environment file `record`'s agent reads values from, secret or not, if it reads any: the file
/// it records, or its `.env` when that exists. The file may hold more keys than the agent reads.
async fn environment_file(record: &AgentRecord) -> Result<Option<crate::exposed::Applied>, Error> {
    let variables = crate::exposed::variables(&record.agent.spec);
    if variables.is_empty() {
        return Ok(None);
    }
    let path = record.env_file_path();
    if record.env_file.is_none() && !tokio::fs::try_exists(&path).await? {
        return Ok(None);
    }
    Ok(Some(crate::exposed::Applied {
        file: canonical_secret_file(&path).await,
        agent: format!("agent/{}", record.agent.metadata.name),
        variables,
    }))
}

/// [`environment_file`] of an agent other than the one being checked, while the file exists. One
/// that is gone, such as once `agentctl update` has stored its values and deleted it, holds nothing
/// another agent could see. The agent being checked is refused a file inside its mounts even before
/// the file exists, as it would see the file once created.
async fn present_environment_file(record: &AgentRecord) -> Result<Option<crate::exposed::Applied>, Error> {
    Ok(match environment_file(record).await? {
        Some(applied) if tokio::fs::symlink_metadata(&applied.file).await.is_ok() => Some(applied),
        _ => None,
    })
}

/// Canonical form of a secret file for comparison against canonical bind mount sources.
///
/// The file, and any number of its parent directories, may not exist yet. The nearest existing
/// ancestor is canonicalized and the missing components appended, so a symlink anywhere above
/// the file still compares equal to the resolved mount source.
async fn canonical_secret_file(path: &std::path::Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut ancestor = path;
    loop {
        if let Ok(canonical) = common::fs::canonicalize_async(ancestor).await {
            return missing
                .iter()
                .rev()
                .fold(canonical, |joined, component| joined.join(component));
        }
        match (ancestor.parent(), ancestor.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name);
                ancestor = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// The definition source of each agent in `records`, as [`crate::definitions::source`] finds it, when the agent is
/// found from `directory` through it: from anywhere in a repository, but from a folder holding `agents/` only when
/// `directory` is that folder.
///
/// Finding a source reads the filesystem, so it stays off the local async runtime.
async fn definition_sources(
    records: &[AgentRecord],
    directory: &std::path::Path,
) -> Result<Vec<Option<PathBuf>>, Error> {
    let sources = records
        .iter()
        .map(|record| record.source_directory.clone())
        .collect::<Vec<_>>();
    let directory = directory.to_path_buf();
    blocking::run("finding the agents' definition sources", move || {
        sources
            .iter()
            .map(|source| match crate::definitions::source(source)? {
                DefinitionSource::Repository(root) => Some(root.to_path_buf()),
                DefinitionSource::Folder(folder) => {
                    let folder = common::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
                    (directory == folder).then_some(folder)
                }
            })
            .collect()
    })
    .await
    .map_err(Error::from)
}

fn association_directories(record: &AgentRecord) -> impl Iterator<Item = PathBuf> {
    std::iter::once(record.source_directory.clone())
        .chain(bind_mount_sources(record).into_iter().map(|(_, source)| source))
}
