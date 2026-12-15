use std::path::Path;

use agent::{Agent, ConditionStatus};

/// Lists the declared access capabilities, or `-` when there are none.
pub(crate) fn format_access(spec: &agent::Spec) -> String {
    if spec.access.is_empty() {
        return "-".into();
    }
    spec.access
        .iter()
        .map(|capability| match capability {
            agent::AccessSpec::Ssh {} => "ssh",
            agent::AccessSpec::Vnc {} => "vnc",
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Renders an SSH access descriptor as aligned `key: value` lines.
pub(crate) fn ssh_access_lines(access: &agent::ssh::AccessInfo) -> Vec<String> {
    vec![
        format!("Type:        {}", access.kind),
        format!("Agent:       {}", access.agent),
        format!("Agent ID:    {}", access.agent_id),
        format!("Alias:       {}", access.alias),
        format!("User:        {}", access.user),
        format!("Identity:    {}", access.identity_file.display()),
        format!("Known hosts: {}", access.known_hosts_file.display()),
        format!("Config:      {}", access.config_file.display()),
        format!("Proxy:       {}", access.proxy_command),
        format!("Directory:   {}", access.working_directory),
        format!("Connect:     ssh -F {} {}", access.config_file.display(), access.alias),
    ]
}

/// Renders a VNC access descriptor as aligned `key: value` lines. The commands it suggests name
/// `home`, the control-plane home the agent belongs to, as the forwarding command does.
pub(crate) fn vnc_access_lines(access: &agent::vnc::AccessInfo, home: &Path) -> Vec<String> {
    let agentctl = agent::vnc::agentctl_command(home);
    vec![
        format!("Type:        {}", access.kind),
        format!("Agent:       {}", access.agent),
        format!("Agent ID:    {}", access.agent_id),
        format!("Guest port:  {}", access.guest_port),
        access.web_guest_port.map_or_else(
            || "Web port:    - (none, or unknown until the agent is next reconciled)".to_owned(),
            |port| format!("Web port:    {port}  ({agentctl} vnc --web {})", access.agent),
        ),
        format!("Forward:     {}", access.forward_command),
        format!("Connect:     {agentctl} vnc {}", access.agent),
    ]
}

/// Where an agent's secrets come from: the environment file, and the secrets stored under a name.
fn secret_sources(agent: &Agent) -> String {
    let mut sources = Vec::new();
    if agent.spec.reads_secret_file()
        && let Some(provenance) = &agent.status.provenance
    {
        sources.push(
            provenance
                .env_file
                .clone()
                .unwrap_or_else(|| provenance.source_directory.join(agent::control_plane::ENV_FILE))
                .display()
                .to_string(),
        );
    }
    let stored = agent
        .spec
        .secrets
        .iter()
        .filter_map(|secret| secret.name.as_deref())
        .collect::<Vec<_>>();
    if !stored.is_empty() {
        sources.push(format!("stored {}", stored.join(", ")));
    }
    if sources.is_empty() {
        "-".to_owned()
    } else {
        sources.join("; ")
    }
}

pub(crate) fn describe_agent_lines(agent: &Agent) -> Vec<String> {
    let provider = agent
        .status
        .sandbox
        .as_ref()
        .map_or("-", |assignment| assignment.provider().as_str());
    let sandbox = agent
        .status
        .sandbox
        .as_ref()
        .and_then(agent::sandbox::Assignment::id)
        .map_or_else(|| "-".into(), ToString::to_string);

    let source = match (&agent.status.origin, &agent.status.provenance) {
        (Some(agent::Origin::Reference { reference, .. }), _) => format!("definition {reference}"),
        (_, provenance) => provenance.as_ref().map_or_else(
            || "-".into(),
            |provenance| {
                provenance
                    .manifest_path
                    .as_ref()
                    .unwrap_or(&provenance.source_directory)
                    .display()
                    .to_string()
            },
        ),
    };

    let secrets = secret_sources(agent);
    let agent_id = agent
        .metadata
        .agent_id
        .as_ref()
        .map_or_else(|| "-".into(), ToString::to_string);

    let mut lines = vec![
        format!("Name:       {}", agent.metadata.name),
        format!("Agent ID:   {agent_id}"),
        format!("Generation: {}", agent.metadata.generation),
        format!("Run state:  {:?}", agent.spec.run_state()),
    ];
    if agent.status.is_ephemeral() {
        lines.push("Lifetime:   until its client is gone".to_owned());
    }
    lines.push(format!("Source:     {source}"));
    lines.extend(
        agent
            .status
            .bindings
            .iter()
            .map(|(target, source)| format!("Mounted:    {} at {}", source.display(), target.as_str())),
    );
    lines.extend([
        format!("Secrets:    {secrets}"),
        format!("Harnesses:  {}", format_harnesses(&agent.spec)),
        format!("Access:     {}", format_access(&agent.spec)),
        format!("Provider:   {provider}"),
        format!("Sandbox:    {sandbox}"),
    ]);
    if let Some(failure) = agent.status.failure {
        lines.push(format!("Failure:    {}", failure_kind(failure)));
    }
    if let Some(provisioning) = &agent.status.progress {
        let progress = &provisioning.progress;
        lines.extend(provisioning_lines(
            progress,
            progress.output().lines().map(|line| line.text.as_str()),
        ));
    }
    lines.push("Conditions:".to_owned());
    if agent.status.conditions.is_empty() {
        lines.push("  None".to_owned());
        return lines;
    }
    let rows = agent
        .status
        .conditions
        .iter()
        .map(|condition| {
            vec![
                condition.kind.clone(),
                condition_status(condition.status).into(),
                condition.reason.clone(),
                condition.last_transition_time.map_or_else(|| "-".into(), format_age),
                condition.message.clone(),
            ]
        })
        .collect::<Vec<_>>();
    lines.extend(table_lines(&["TYPE", "STATUS", "REASON", "AGE", "MESSAGE"], &rows));
    lines
}

/// The agents table `agentctl get agents` prints, with the `-o wide` columns when `wide`.
pub(crate) fn agents_table(agents: &[Agent], wide: bool) -> Vec<String> {
    // Ephemeral agents are listed only when asked for, and then said to be.
    let lifetimes = agents.iter().any(|agent| agent.status.is_ephemeral());
    let mut headers = vec!["NAME"];
    if lifetimes {
        headers.push("LIFETIME");
    }
    headers.extend(["READY", "STATUS", "HARNESSES", "PROVIDER"]);
    if wide {
        headers.push("DISK");
    }
    let rows = agents
        .iter()
        .map(|agent| {
            // READY follows the phase, so it cannot say True beside a STATUS such as Terminating.
            let phase = agent.phase();
            let ready_value = if phase == agent::AgentPhase::Ready {
                "True"
            } else {
                "False"
            };
            let status = phase.as_str();
            let provider = agent
                .status
                .sandbox
                .as_ref()
                .map_or("-", |assignment| assignment.provider().as_str());
            let mut row = vec![agent.metadata.name.clone()];
            if lifetimes {
                let lifetime = if agent.status.is_ephemeral() { "ephemeral" } else { "-" };
                row.push(lifetime.into());
            }
            row.extend([
                ready_value.into(),
                status.into(),
                format_harnesses(&agent.spec),
                provider.into(),
            ]);
            if wide {
                row.push(
                    agent
                        .status
                        .root_filesystem
                        .map_or_else(|| "-".to_owned(), root_filesystem_usage),
                );
            }
            row
        })
        .collect::<Vec<_>>();
    with_host_disk_warning(agents, table_lines(&headers, &rows))
}

/// The host storage a root filesystem takes out of its capacity, such as `12Gi/100Gi`.
pub(crate) fn root_filesystem_usage(usage: sandbox::RootFilesystemUsage) -> String {
    format!(
        "{}/{}",
        approximate_bytes(usage.allocated_bytes()),
        approximate_bytes(usage.capacity_bytes())
    )
}

/// The `HostDiskLow` condition the agents report while the host's disk is low, which every agent on
/// it reports alike.
pub(crate) fn host_disk_low(agents: &[Agent]) -> Option<&agent::Condition> {
    agents.iter().find_map(|agent| {
        agent.status.conditions.iter().find(|condition| {
            condition.kind == agent::Condition::HOST_DISK_LOW && condition.status == ConditionStatus::True
        })
    })
}

/// Says once under the table that the host's disk is low.
fn with_host_disk_warning(agents: &[Agent], mut lines: Vec<String>) -> Vec<String> {
    if let Some(low) = host_disk_low(agents) {
        lines.push(String::new());
        lines.push(format!("Warning: host disk low: {}", low.message));
    }
    lines
}

/// `bytes` in the largest binary unit it fills, such as `12Gi`, with one decimal below ten of it.
pub(crate) fn approximate_bytes(bytes: u64) -> String {
    const UNITS: [(u64, &str); 4] = [(1 << 40, "Ti"), (1 << 30, "Gi"), (1 << 20, "Mi"), (1 << 10, "Ki")];
    let Some((size, suffix)) = UNITS.into_iter().find(|(size, _)| bytes >= *size) else {
        return bytes.to_string();
    };
    // In tenths of the unit, rounded, so that 1.96Gi shows as 2Gi rather than 2.0Gi.
    let tenths = (u128::from(bytes) * 10 + u128::from(size) / 2) / u128::from(size);
    if tenths < 100 && tenths % 10 != 0 {
        format!("{}.{}{suffix}", tenths / 10, tenths % 10)
    } else {
        format!("{}{suffix}", (tenths + 5) / 10)
    }
}

/// An agent's readiness and, after a failed pass, whether it is retried.
pub(crate) fn readiness_lines(status: &agent::Status) -> Vec<String> {
    let ready = status.ready_condition().map_or_else(
        || "Unknown".to_owned(),
        |ready| match ready.status {
            ConditionStatus::True => "True".to_owned(),
            condition => format!("{} ({})", condition_status(condition), ready.detail().trim_end()),
        },
    );
    let mut lines = vec![format!("Ready:      {ready}")];
    if let Some(failure) = status.failure {
        lines.push(format!("Failure:    {}", failure_kind(failure)));
    }
    lines
}

/// Renders a pass: its phases with the steps they still retain, the step in
/// progress, the failure detail when it failed, then `output` under its own
/// heading.
pub(crate) fn provisioning_lines<'a>(
    progress: &sandbox::progress::Progress,
    output: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let mut lines = vec!["Provisioning:".to_owned()];
    for phase in progress.finished() {
        lines.push(format!(
            "  {} {} ({})",
            outcome_mark(phase.outcome),
            phase.phase.label,
            crate::progress::duration(phase.elapsed_ms)
        ));
        lines.extend(phase.steps.iter().map(step_line));
    }
    if let Some(current) = progress.current() {
        lines.push(format!(
            "  → {} ({})",
            current.phase.label,
            format_age(current.started_at)
        ));
        lines.extend(current.finished_steps.iter().map(step_line));
        if let Some(step) = progress.current_step() {
            lines.push(format!("    {}{}", step.name, measurement(step.measurement)));
        }
    }
    if let sandbox::progress::OperationStatus::Failed { detail } = progress.status() {
        lines.push(format!("  Failed: {detail}"));
    }
    let mut output = output.into_iter().peekable();
    if output.peek().is_some() {
        lines.push("  Output:".to_owned());
        lines.extend(output.map(|line| format!("    {line}")));
    }
    lines
}

fn step_line(step: &sandbox::progress::FinishedStep) -> String {
    format!(
        "    {} {}{} ({})",
        outcome_mark(step.outcome),
        step.name,
        measurement(step.measurement),
        crate::progress::duration(step.elapsed_ms)
    )
}

const fn outcome_mark(outcome: sandbox::Outcome) -> &'static str {
    match outcome {
        sandbox::Outcome::Failed => "✗",
        _ => "✓",
    }
}

fn measurement(measurement: Option<sandbox::progress::Measurement>) -> String {
    measurement.map_or_else(String::new, |measurement| {
        format!(": {}", crate::progress::format_measurement(measurement))
    })
}

pub(crate) const fn failure_kind(kind: agent::FailureKind) -> &'static str {
    match kind {
        agent::FailureKind::Invalid => "Invalid (waits for the change Ready names)",
        agent::FailureKind::Transient => "Transient (retrying in the background)",
    }
}

pub(crate) const fn condition_status(status: ConditionStatus) -> &'static str {
    match status {
        ConditionStatus::True => "True",
        ConditionStatus::False => "False",
        ConditionStatus::Unknown => "Unknown",
    }
}

pub(crate) fn format_harnesses(spec: &agent::Spec) -> String {
    if spec.harnesses.is_empty() {
        return "-".into();
    }
    spec.harnesses
        .iter()
        .map(|harness| {
            let suffix = if spec.harnesses.len() == 1 || harness.default {
                " (default)"
            } else {
                ""
            };
            let version = harness
                .version
                .as_deref()
                .map(|version| format!(" {version}"))
                .unwrap_or_default();
            format!("{}{version}{suffix}", harness.kind.as_str())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) const fn session_state(state: agent::sessions::State) -> &'static str {
    match state {
        agent::sessions::State::Starting => "Starting",
        agent::sessions::State::Working => "Working",
        agent::sessions::State::WaitingForInput => "WaitingForInput",
        agent::sessions::State::Idle => "Idle",
        agent::sessions::State::Archiving => "Archiving",
        agent::sessions::State::Archived => "Archived",
        agent::sessions::State::Failed => "Failed",
    }
}

pub(crate) fn format_age(created_at: time::OffsetDateTime) -> String {
    let seconds = (time::OffsetDateTime::now_utc() - created_at).whole_seconds().max(0);
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86_400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
    }
}

/// Renders turns as `agentctl turns` prints them: a heading per turn, then one
/// line per text part or tool call, marked with its author. A call that asks the
/// operator something is followed by its questions and their options, so the
/// reader can answer with `agentctl prompt`.
pub(crate) fn turn_lines(turns: &[agent::sessions::Turn]) -> Vec<String> {
    use agent::sessions::{Part, Role};
    let mut lines = Vec::new();
    for (index, turn) in turns.iter().enumerate() {
        if index > 0 {
            lines.push(String::new());
        }
        lines.push(format!("=== turn {} ===", index + 1));
        for message in &turn.messages {
            let who = match message.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            };
            for part in &message.parts {
                match part {
                    Part::Text { text } => lines.push(format!("[{who}] {text}")),
                    Part::ToolCall {
                        name,
                        failed,
                        questions,
                    } => {
                        let mark = if *failed { " (failed)" } else { "" };
                        lines.push(format!("[{who}] -> {name}{mark}"));
                        for question in questions {
                            let header = if question.header.is_empty() {
                                String::new()
                            } else {
                                format!("[{}] ", question.header)
                            };
                            let any = if question.multi_select { " (one or more)" } else { "" };
                            lines.push(format!("    {header}{}{any}", question.question));
                            for (number, option) in question.options.iter().enumerate() {
                                let description = if option.description.is_empty() {
                                    String::new()
                                } else {
                                    format!(": {}", option.description)
                                };
                                lines.push(format!("      {}. {}{description}", number + 1, option.label));
                            }
                        }
                    }
                }
            }
        }
    }
    lines
}

pub(crate) fn table_lines(headers: &[&str], rows: &[Vec<String>]) -> Vec<String> {
    let widths = headers
        .iter()
        .enumerate()
        .map(|(index, header)| {
            rows.iter()
                .filter_map(|row| row.get(index))
                .map(String::len)
                .max()
                .unwrap_or_default()
                .max(header.len())
        })
        .collect::<Vec<_>>();
    let mut lines = vec![row_line(
        &headers.iter().map(|value| (*value).to_owned()).collect::<Vec<_>>(),
        &widths,
    )];
    lines.extend(rows.iter().map(|row| row_line(row, &widths)));
    lines
}

fn row_line(values: &[String], widths: &[usize]) -> String {
    let mut line = String::new();
    for (index, value) in values.iter().enumerate() {
        line.push_str(value);
        if index + 1 < values.len() {
            let width = widths.get(index).copied().unwrap_or_default();
            for _ in value.len()..width + 2 {
                line.push(' ');
            }
        }
    }
    line
}

/// One row per volume: its latest revision, its state, and how many agents use it. The state of a
/// copy being taken or failed names the revision it becomes, such as `Failed (3)` beside revision 2,
/// so it doesn't read as the state of the revision shown.
/// The definitions agentd lists for `directory`, each as `agentctl run` takes it: by reference, or
/// as a path, relative to `directory` when it is inside it. A definition that cannot be read shows
/// why in place of its name.
pub(crate) fn definitions_table(
    definitions: &[agent::control_plane::DefinitionSummary],
    directory: &Path,
) -> Vec<String> {
    if definitions.is_empty() {
        return Vec::new();
    }
    let rows = definitions
        .iter()
        .map(|definition| {
            let written = definition.reference.clone().unwrap_or_else(|| {
                // A folder runs its agent.yaml, and a variant is named by its file.
                let path = if definition
                    .path
                    .file_name()
                    .is_some_and(|name| name == agent::manifest::MANIFEST_FILE)
                {
                    definition.path.parent().unwrap_or(&definition.path)
                } else {
                    &definition.path
                };
                // Joined with `/` on every host, as people write it and `agentctl run` takes it on Windows too.
                path.strip_prefix(directory).map_or_else(
                    |_| path.display().to_string(),
                    |relative| {
                        let mut text = String::from(".");
                        for component in relative.components() {
                            text.push('/');
                            text.push_str(&component.as_os_str().to_string_lossy());
                        }
                        text
                    },
                )
            });
            let name = match (&definition.name, &definition.error) {
                (Some(name), _) => name.clone(),
                (None, Some(error)) => format!("invalid: {}", error.lines().next().unwrap_or_default()),
                (None, None) => "-".to_owned(),
            };
            let folders = if definition.slots.is_empty() {
                "-".to_owned()
            } else {
                definition
                    .slots
                    .iter()
                    .map(::sandbox::SandboxPath::as_str)
                    .collect::<Vec<_>>()
                    .join(",")
            };
            vec![written, folders, name]
        })
        .collect::<Vec<_>>();
    table_lines(&["DEFINITION", "NEEDS FOLDERS FOR", "NAME"], &rows)
}

pub(crate) fn volumes_table(volumes: &[agent::volumes::Volume]) -> Vec<String> {
    if volumes.is_empty() {
        return Vec::new();
    }
    let rows = volumes
        .iter()
        .map(|volume| {
            let latest = volume.status.latest();
            let state = match (&volume.status.copy, latest) {
                _ if volume.metadata.deletion_timestamp.is_some() => "Terminating".to_owned(),
                (Some(copy), Some(_)) => format!("{} ({})", copy_state(copy), copy.number),
                (Some(copy), None) => copy_state(copy),
                (None, Some(_)) => "Ready".to_owned(),
                (None, None) => "-".to_owned(),
            };
            vec![
                volume.metadata.name.clone(),
                latest.map_or_else(|| "-".into(), |revision| revision.number.to_string()),
                state,
                latest.map_or_else(|| "-".into(), |revision| revision.files.to_string()),
                latest.map_or_else(|| "-".into(), |revision| crate::progress::bytes(revision.bytes)),
                volume.status.agents().len().to_string(),
            ]
        })
        .collect::<Vec<_>>();
    table_lines(&["NAME", "REVISION", "STATE", "FILES", "SIZE", "AGENTS"], &rows)
}

/// A volume's source, the copy being taken or failed, and every revision agentd keeps, with the
/// agents using each.
pub(crate) fn describe_volume_lines(volume: &agent::volumes::Volume) -> Vec<String> {
    let agent::volumes::VolumeSpec::Copy { source } = &volume.spec;
    let mut lines = vec![
        format!("Name:      {}", volume.metadata.name),
        "Type:      copy".to_owned(),
        format!("Source:    {}", source.display()),
    ];
    if let Some(manifest) = volume.status.manifest_path() {
        lines.push(format!("Manifest:  {}", manifest.display()));
    }
    if volume.metadata.deletion_timestamp.is_some() {
        lines.push("Deleting:  once no agent uses it".to_owned());
    }
    if let Some(copy) = &volume.status.copy {
        let state = copy.failure.as_ref().map_or_else(
            || copy_state(copy).to_lowercase(),
            |failure| format!("failed: {failure}"),
        );
        lines.push(format!("Copy:      revision {}, {state}", copy.number));
    }
    lines.push("Revisions:".to_owned());
    if volume.status.revisions.is_empty() {
        lines.push("  None".to_owned());
        return lines;
    }
    let latest = volume.status.latest().map(|revision| revision.number);
    let rows = volume
        .status
        .revisions
        .iter()
        .map(|revision| {
            let number = if Some(revision.number) == latest {
                format!("{} (latest)", revision.number)
            } else {
                revision.number.to_string()
            };
            vec![
                number,
                format_age(revision.created),
                revision.files.to_string(),
                crate::progress::bytes(revision.bytes),
                if revision.agents.is_empty() {
                    "-".into()
                } else {
                    revision.agents.join(", ")
                },
            ]
        })
        .collect::<Vec<_>>();
    lines.extend(table_lines(&["REVISION", "AGE", "FILES", "SIZE", "AGENTS"], &rows));
    lines
}

/// The state of a copy, with how much of it is done while it is taken, such as `Copying 42%`.
pub(crate) fn copy_state(copy: &agent::volumes::CopyStatus) -> String {
    if copy.failure.is_some() {
        return "Failed".to_owned();
    }
    let done = copy
        .progress
        .as_ref()
        .and_then(|copy| copy.progress.current_step()?.measurement)
        .and_then(|measurement| {
            let total = measurement.total.filter(|total| *total > 0)?;
            Some(measurement.completed.min(total) * 100 / total)
        });
    done.map_or_else(|| "Copying".to_owned(), |percent| format!("Copying {percent}%"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_show_the_questions_a_tool_call_asks() {
        let turns: Vec<agent::sessions::Turn> = serde_json::from_value(serde_json::json!([
            {"messages": [{"role": "assistant", "parts": [{
                "kind": "toolCall",
                "name": "AskUserQuestion",
                "questions": [
                    {"question": "Which role?", "header": "Role", "options": [
                        {"label": "Developer", "description": "Writes code"},
                        {"label": "Reviewer"}
                    ]},
                    {"question": "Which checks?", "multiSelect": true, "options": [{"label": "Lint"}]}
                ]
            }]}]}
        ]))
        .expect("turns");
        assert_eq!(
            turn_lines(&turns),
            [
                "=== turn 1 ===",
                "[assistant] -> AskUserQuestion",
                "    [Role] Which role?",
                "      1. Developer: Writes code",
                "      2. Reviewer",
                "    Which checks? (one or more)",
                "      1. Lint",
            ]
        );
    }

    #[test]
    fn describe_shows_the_failure_class_and_condition_age() {
        let mut agent: Agent =
            serde_yaml_ng::from_str(include_str!("../../../tests/fixtures/agent.yaml")).expect("fixture manifest");
        agent.status.failure = Some(agent::FailureKind::Transient);
        agent.status.conditions = vec![agent::Condition {
            kind: "Ready".into(),
            status: ConditionStatus::False,
            reason: "SandboxReconcileFailed".into(),
            message: "registry unavailable".into(),
            last_transition_time: Some(time::OffsetDateTime::now_utc() - time::Duration::minutes(3)),
        }];

        let mut progress = sandbox::progress::Progress::new();
        let step = sandbox::StepId::generate();
        progress.apply(&sandbox::ProgressEvent::PhaseStarted {
            phase: sandbox::SandboxPhase::ImageResolve.phase(),
        });
        progress.apply(&sandbox::ProgressEvent::StepStarted {
            id: step.clone(),
            name: "Pull OCI image".into(),
            unit: None,
            total: None,
        });
        progress.apply(&sandbox::ProgressEvent::StepOutput {
            id: step,
            stream: sandbox::OutputStream::Stderr,
            bytes: b"connection reset\n".to_vec().into(),
        });
        progress.fail("registry unavailable");
        agent.status.progress = Some(agent::progress::Provisioning {
            pass: agent::resources::Changes::new().revision(),
            progress,
        });

        let lines = describe_agent_lines(&agent);
        assert!(lines.contains(&"Failure:    Transient (retrying in the background)".to_owned()));
        // What Ready names may be outside the agent, such as a secret to store, so the line does not
        // send the reader to change the agent.
        agent.status.failure = Some(agent::FailureKind::Invalid);
        assert!(
            describe_agent_lines(&agent).contains(&"Failure:    Invalid (waits for the change Ready names)".to_owned())
        );
        for expected in [
            "Provisioning:",
            "  Failed: registry unavailable",
            "  Output:",
            "    connection reset",
        ] {
            assert!(
                lines.iter().any(|line| line == expected),
                "missing {expected:?} in {lines:#?}"
            );
        }
        assert!(lines.iter().any(|line| line.starts_with("  ✗ Resolve sandbox image (")));
        assert!(lines.iter().any(|line| line.contains(" AGE ")));
        assert!(
            lines
                .iter()
                .any(|line| line.contains("SandboxReconcileFailed") && line.contains(" 3m "))
        );
    }

    /// `-o wide` adds the host storage each agent's root filesystem takes out of its capacity, and a
    /// `-` for an agent that has not measured any, such as one without a sandbox yet.
    #[test]
    fn wide_agents_table_shows_root_filesystem_usage() {
        const GIBIBYTE: u64 = 1024 * 1024 * 1024;
        let fixture: Agent =
            serde_yaml_ng::from_str(include_str!("../../../tests/fixtures/agent.yaml")).expect("fixture manifest");
        let mut measured = fixture.clone();
        measured.metadata.name = "measured".into();
        measured.status.root_filesystem = Some(sandbox::RootFilesystemUsage::new(
            12 * GIBIBYTE + 100 * 1024 * 1024,
            100 * GIBIBYTE,
        ));
        let mut small = fixture.clone();
        small.metadata.name = "small".into();
        small.status.root_filesystem = Some(sandbox::RootFilesystemUsage::new(1536 * 1024 * 1024, 4 * GIBIBYTE));
        let mut unmeasured = fixture;
        unmeasured.metadata.name = "unmeasured".into();
        let agents = [measured, small, unmeasured];

        let wide = agents_table(&agents, true);
        let cells = |line: &str| line.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(cells(&wide[0]).last().map(String::as_str), Some("DISK"));
        assert_eq!(cells(&wide[1]).last().map(String::as_str), Some("12Gi/100Gi"));
        assert_eq!(cells(&wide[2]).last().map(String::as_str), Some("1.5Gi/4Gi"));
        assert_eq!(cells(&wide[3]).last().map(String::as_str), Some("-"));
        assert!(!agents_table(&agents, false)[0].contains("DISK"));
    }

    /// A definition below the current folder is written with `/` alone, also where the host uses `\`.
    #[test]
    fn definitions_table_writes_relative_paths_with_slashes() {
        let directory = Path::new(if cfg!(windows) { r"C:\src\app" } else { "/src/app" });
        let desktop = directory.join("agents").join("desktop");
        let definitions = [
            directory.join(agent::manifest::MANIFEST_FILE),
            desktop.join(agent::manifest::MANIFEST_FILE),
            desktop.join("agent.nested.yaml"),
        ]
        .map(|path| agent::control_plane::DefinitionSummary {
            path,
            aliases: Vec::new(),
            reference: None,
            name: Some("app".into()),
            error: None,
            slots: Vec::new(),
            environment_file_variables: Vec::new(),
            environment_file: None,
            platform_images: Vec::new(),
            ignored: false,
        });

        let written = definitions_table(&definitions, directory)
            .iter()
            .skip(1)
            .map(|line| line.split_whitespace().next().unwrap_or_default().to_owned())
            .collect::<Vec<_>>();

        assert_eq!(written, [".", "./agents/desktop", "./agents/desktop/agent.nested.yaml"]);
    }

    #[test]
    fn get_agents_says_ready_only_in_the_ready_phase() {
        let mut agent: Agent =
            serde_yaml_ng::from_str(include_str!("../../../tests/fixtures/agent.yaml")).expect("fixture manifest");
        agent.status.observed_generation = agent.metadata.generation;
        agent.status.conditions = vec![agent::Condition {
            kind: agent::Condition::READY.into(),
            status: agent::ConditionStatus::True,
            reason: "SandboxReady".into(),
            message: String::new(),
            last_transition_time: None,
        }];
        let mut terminating = agent.clone();
        terminating.metadata.deletion_timestamp = Some(time::OffsetDateTime::now_utc());
        // A newer agentd knows better than this build's reading of the conditions.
        let mut unknown = agent.clone();
        unknown.status.phase = Some(agent::AgentPhase::Unknown);

        let lines = agents_table(&[agent, terminating, unknown], false);
        let columns = |line: &String| line.split_whitespace().take(3).map(str::to_owned).collect::<Vec<_>>();

        assert_eq!(columns(&lines[1]), ["minimal", "True", "Ready"], "{lines:#?}");
        assert_eq!(columns(&lines[2]), ["minimal", "False", "Terminating"], "{lines:#?}");
        assert_eq!(columns(&lines[3]), ["minimal", "False", "Unknown"], "{lines:#?}");
    }

    #[test]
    fn describe_shows_the_lifetime_after_the_run_state_and_the_mounts_after_the_source() {
        let mut agent: Agent =
            serde_yaml_ng::from_str(include_str!("../../../tests/fixtures/agent.yaml")).expect("fixture manifest");
        agent.status.lifetime = Some(agent::Lifetime::Ephemeral);
        agent.status.bindings = ["/work/a", "/work/b"]
            .map(|target| (sandbox::SandboxPath::new(target), "/host".into()))
            .into();

        let lines = describe_agent_lines(&agent);
        let fields = lines
            .iter()
            .filter_map(|line| line.split_once(':').map(|(field, _)| field))
            .take(8)
            .collect::<Vec<_>>();

        assert_eq!(
            fields,
            [
                "Name",
                "Agent ID",
                "Generation",
                "Run state",
                "Lifetime",
                "Source",
                "Mounted",
                "Mounted"
            ],
            "{lines:#?}"
        );
    }

    #[test]
    fn describe_shows_the_agent_id() {
        let mut agent: Agent =
            serde_yaml_ng::from_str(include_str!("../../../tests/fixtures/agent.yaml")).expect("fixture manifest");
        agent.metadata.agent_id = Some("38f41de4-6ff7-4679-ae46-678bc61e4dcb".parse().expect("Agent ID"));

        let lines = describe_agent_lines(&agent);

        assert!(
            lines.contains(&"Agent ID:   38f41de4-6ff7-4679-ae46-678bc61e4dcb".to_owned()),
            "{lines:#?}"
        );
    }

    /// Pasted, every command `vnc-info` suggests reaches the agent's own home, not the default.
    #[test]
    fn vnc_info_commands_name_the_home() {
        let home = Path::new("/home/ada lovelace/.agent");
        let agentctl = agent::vnc::agentctl_command(home);
        let access = agent::vnc::AccessInfo {
            kind: "vnc".into(),
            agent: "viewer".into(),
            agent_id: "38f41de4-6ff7-4679-ae46-678bc61e4dcb".parse().expect("Agent ID"),
            guest_port: 5900,
            web_guest_port: Some(6080),
            forward_command: format!("{agentctl} port-forward agent/viewer :5900"),
        };

        let lines = vnc_access_lines(&access, home);

        assert!(
            lines.contains(&format!("Web port:    6080  ({agentctl} vnc --web viewer)")),
            "{lines:#?}"
        );
        assert!(
            lines.contains(&format!("Connect:     {agentctl} vnc viewer")),
            "{lines:#?}"
        );
    }
}
