//! Linux tmux session runtime and terminal capability.
//!
//! Tmux is the M0 Unix sandbox implementation detail behind sessions: it owns
//! the harness PTY, retained terminal state, normal-screen scrollback and client
//! attachment. Nothing tmux-native is persisted; the tmux session name is
//! derived from the platform `SessionId`. The conversation record is the
//! harness's own transcript file, located by the path the harness reported.

use ::sandbox::{
    SandboxHandle, SandboxPath,
    execution::{ExecutionOutput, ExecutionSpec, ExitStatus, StartExecutionRequest},
};

use crate::{
    Error, harness,
    sandbox::platform::{PORTABLE_TERMINAL, UTF8_LOCALE},
};

use super::{ConversationMark, LaunchContext, Observation};
use crate::sessions::{Activity, LaunchToken, Phase, Session, Turn, TurnSignals};

/// Quiet period after the latest hook event before input is pasted into a
/// harness that is not waiting for input. The start hook fires before the
/// harness TUI's input loop is up, and a paste that lands in that gap is lost;
/// tmux has no readiness signal of its own, so recent hook activity stands in.
const INPUT_READY_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
/// Bound on every session runtime execution in the guest, so a stalled guest
/// fails the operation instead of holding it.
const LIFECYCLE_EXECUTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const LIFECYCLE_EXECUTION_KILL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

// Set history-limit before pane creation; reapply on attach for existing servers.
// Mouse mode routes wheels to copy mode or the application: https://man.openbsd.org/tmux.1#mouse
// Reserve index 99: appending would grow terminal-features on every attach.
// Ctrl-Z would stop the harness with no shell to resume it, so swallow it in a session's
// own harness pane (a pane started with a command). It is bound on the shared tmux server,
// so the guard is scoped to agent-session-* names; every other pane, including a shell
// opened with Ctrl-b c, keeps normal job control and has Ctrl-Z forwarded.
// The status bar names the session as people know it and keeps the keys a newcomer forgets in
// view.
fn terminal_options() -> Vec<String> {
    [
        "set-option",
        "-g",
        "status-left",
        "[#{?@agent_session_name,#{@agent_session_name},#S}] ",
        ";",
        "set-option",
        "-g",
        "status-left-length",
        "40",
        ";",
        "set-option",
        "-g",
        "status-right",
        "Ctrl-b d detach · Ctrl-b c shell · Ctrl-b n next ",
        ";",
        "set-option",
        "-g",
        "status-right-length",
        "60",
        ";",
        "set-option",
        "-g",
        "history-limit",
        "50000",
        ";",
        "set-option",
        "-g",
        "mouse",
        "on",
        ";",
        "set-option",
        "-s",
        "focus-events",
        "on",
        ";",
        "set-option",
        "-s",
        "extended-keys",
        "on",
        ";",
        // CSI u keeps modified keys distinct, so Shift+Enter inserts a newline in harnesses that
        // read it; the default format works too. `-q` because tmux before 3.5 lacks the option and
        // would otherwise abort this whole command sequence, creating or attaching nothing.
        "set-option",
        "-sq",
        "extended-keys-format",
        "csi-u",
        ";",
        // tmux passes OSC 8 hyperlinks, such as the links a harness prints, only to terminals with
        // the hyperlinks feature, and shows just their text everywhere else.
        "set-option",
        "-s",
        "terminal-features[99]",
        "xterm*:extkeys:hyperlinks",
        ";",
        "bind-key",
        "-n",
        "C-z",
        "if-shell",
        "-F",
        "#{&&:#{m:agent-session-*,#{session_name}},#{!=:#{pane_start_command},}}",
        "",
        "send-keys C-z",
        ";",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn session_name(session: &Session) -> String {
    format!("agent-session-{}", session.id)
}

fn exact_target(session: &Session) -> String {
    format!("={}", session_name(session))
}

/// Exact-session pane target (`=name:`) for commands that address a pane rather
/// than a session; a bare `=name` resolves only for session-targeting commands.
fn pane_target(session: &Session) -> String {
    format!("={}:", session_name(session))
}

// Both timestamps come from the sandbox. A missing transcript is normal before
// the harness creates its conversation; its contents are not needed here.
const OBSERVE_SCRIPT: &str = include_str!("observe.sh");

// Stopping is repeated after an interrupted release, so a session that is
// already gone counts as stopped.
const STOP_SCRIPT: &str = include_str!("stop.sh");

/// The tmux user option holding a session's name, which the status bar shows.
const SESSION_NAME_OPTION: &str = "@agent_session_name";

/// The tmux window option that marks the harness's window. Its output is the
/// only window output the observation counts as the session's activity.
const HARNESS_WINDOW_OPTION: &str = "@agent_harness";

/// Observes attachment and the freshest terminal or transcript activity.
async fn observe(session: &Session, sandbox: &SandboxHandle) -> Result<Observation, Error> {
    let inspected = run_lifecycle_execution(
        sandbox,
        ExecutionSpec::command(
            SandboxPath::new("/bin/sh"),
            [
                "-c".into(),
                OBSERVE_SCRIPT.into(),
                "agent-session-observe".into(),
                session_name(session),
                session
                    .status
                    .reported
                    .harness_transcript_path
                    .clone()
                    .unwrap_or_default(),
            ],
        ),
        "tmux observation",
    )
    .await?;
    classify_observation(inspected.status, &inspected.stdout)
}

fn classify_observation(status: ExitStatus, stdout: &[u8]) -> Result<Observation, Error> {
    if status.code == 10 {
        return Ok(Observation::Missing);
    }
    if !status.success() {
        return Err(Error::Session(format!(
            "tmux observation failed with exit code {}",
            status.code
        )));
    }
    let output = std::str::from_utf8(stdout)
        .map_err(|error| Error::Session(format!("tmux returned non-UTF-8 observation: {error}")))?;
    parse_observation(output)
}

fn parse_observation(output: &str) -> Result<Observation, Error> {
    let mut fields = output.split_ascii_whitespace();
    // tmux counts the clients attached to the session, and more than one can be.
    let clients = fields
        .next()
        .ok_or_else(|| Error::Session("tmux returned an empty observation".into()))?
        .parse::<u32>()
        .map_err(|error| Error::Session(format!("tmux returned an invalid attached client count: {error}")))?;
    let idle_seconds = fields
        .next()
        .ok_or_else(|| Error::Session("tmux omitted its activity age".into()))?
        .parse::<u64>()
        .map_err(|error| Error::Session(format!("tmux returned an invalid activity age: {error}")))?;
    if fields.next().is_some() {
        return Err(Error::Session("tmux returned an invalid observation".into()));
    }
    Ok(Observation::Alive {
        attached: clients > 0,
        idle_seconds,
    })
}

/// Stops a tmux session, succeeding when it is already gone.
async fn stop(session: &Session, sandbox: &SandboxHandle) -> Result<(), Error> {
    let stopped = run_lifecycle_execution(
        sandbox,
        ExecutionSpec::command(
            SandboxPath::new("/bin/sh"),
            [
                "-c".into(),
                STOP_SCRIPT.into(),
                "agent-session-stop".into(),
                exact_target(session),
            ],
        ),
        "tmux stop",
    )
    .await?;
    if stopped.status.success() {
        Ok(())
    } else {
        Err(Error::Session(format!(
            "tmux failed to stop session {} with exit code {}",
            session.id, stopped.status.code
        )))
    }
}

async fn run_lifecycle_execution(
    sandbox: &SandboxHandle,
    spec: ExecutionSpec,
    operation: &str,
) -> Result<ExecutionOutput, Error> {
    let deadline = tokio::time::Instant::now() + LIFECYCLE_EXECUTION_TIMEOUT;
    let started = tokio::time::timeout_at(deadline, sandbox.start_execution(StartExecutionRequest::new(spec)))
        .await
        .map_err(|_| Error::Session(format!("{operation} timed out while starting")))??;
    let execution_id = started.id.clone();
    let mut collecting = std::pin::pin!(started.collect());
    if let Ok(output) = tokio::time::timeout_at(deadline, &mut collecting).await {
        output.map_err(Error::from)
    } else {
        match tokio::time::timeout(LIFECYCLE_EXECUTION_KILL_TIMEOUT, sandbox.kill_execution(&execution_id)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, %execution_id, "failed to kill timed-out session runtime execution");
            }
            Err(_) => tracing::warn!(%execution_id, "timed out killing session runtime execution"),
        }
        Err(Error::Session(format!("{operation} timed out")))
    }
}

/// Builds the tmux `new-session` arguments for one launch of `session`'s harness.
///
/// Per-launch values travel as tmux session environment (`-e`) rather than
/// becoming defaults for subsequently created sessions. Sessions share one
/// Unix identity and tmux server, so this is not a security boundary between
/// sibling sessions; the token only rejects stale or accidental reports. The
/// session's recorded model selection is part of every launch, resumed or not.
/// The harness also learns its agent, session name, host and source directory,
/// so it can say where it runs, and which harness it is.
fn launch_arguments(
    session: &Session,
    context: LaunchContext<'_>,
    token: &LaunchToken,
    resume: Option<&str>,
    initial_message: Option<&str>,
) -> Vec<String> {
    let launch = harness::launch_linux(
        session.harness,
        &harness::LaunchRequest {
            home: crate::sandbox::platform::HOME,
            resume,
            resume_transcript: session.status.reported.harness_transcript_path.as_deref(),
            initial_prompt: initial_message,
            model_selection: &session.model_selection,
            working_directory: context.working_directory,
        },
    );
    let mut arguments = terminal_options();
    arguments.extend(["new-session".into(), "-d".into(), "-s".into(), session_name(session)]);
    let session_environment = launch.environment.iter().cloned().chain([
        ("AGENT_SESSION_ID".into(), session.id.to_string()),
        ("AGENT_HARNESS".into(), session.harness.as_str().to_owned()),
        ("AGENT_NAME".into(), context.agent.to_owned()),
        ("AGENT_SESSION_NAME".into(), session.name.to_string()),
        ("AGENT_HOST".into(), context.host.to_owned()),
        (
            "AGENT_SOURCE_DIRECTORY".into(),
            context.source_directory.display().to_string(),
        ),
        ("AGENT_SESSION_TOKEN".into(), token.expose()),
        // TODO: Remove in the release after the first one with `PLATFORM_API_URL_FILE`, with
        // agentd's removal of `platform-api-port`. Hook scripts installed by earlier releases
        // read the endpoint only from here, and a relaunch after an upgrade can run before
        // setup replaces them; current hook scripts read `PLATFORM_API_URL_FILE` instead. An
        // upgrade that skips that release loses such a relaunch's reports until setup completes.
        (
            "AGENT_SESSION_HOOK_URL".into(),
            format!(
                "{}{}",
                context.platform_api_url,
                crate::platform_api::SESSION_HOOKS_PATH
            ),
        ),
    ]);
    for (name, value) in session_environment {
        arguments.push("-e".into());
        arguments.push(format!("{name}={value}"));
    }
    arguments.push(launch.command);
    arguments.extend([
        ";".into(),
        "set-option".into(),
        "-t".into(),
        pane_target(session),
        SESSION_NAME_OPTION.into(),
        session.name.to_string(),
        ";".into(),
        "set-option".into(),
        "-w".into(),
        "-t".into(),
        pane_target(session),
        HARNESS_WINDOW_OPTION.into(),
        "1".into(),
    ]);
    arguments
}

/// Creates the named detached tmux session running the harness.
async fn launch(
    session: &Session,
    sandbox: &SandboxHandle,
    context: LaunchContext<'_>,
    token: &LaunchToken,
    resume: Option<&str>,
    initial_message: Option<&str>,
) -> Result<(), Error> {
    let working_directory = SandboxPath::new(context.working_directory);
    let arguments = launch_arguments(session, context, token, resume, initial_message);
    let created = run_lifecycle_execution(
        sandbox,
        ExecutionSpec::command(SandboxPath::new("/usr/bin/tmux"), arguments)
            .with_working_directory(working_directory)
            .with_environment([
                ("HOME".into(), crate::sandbox::platform::HOME.into()),
                ("LANG".into(), UTF8_LOCALE.into()),
            ]),
        "tmux session launch",
    )
    .await?;
    if created.status.success() {
        return Ok(());
    }
    // Concurrent creation is excluded by per-session serialization, but an
    // "already exists" result from a raced earlier pass still converges.
    if matches!(observe(session, sandbox).await?, Observation::Alive { .. }) {
        return Ok(());
    }
    Err(Error::Session(format!(
        "tmux failed to create session {} with exit code {}",
        session.id, created.status.code
    )))
}

fn attach_arguments(session: &Session) -> Vec<String> {
    let mut arguments = terminal_options();
    // The host terminal's tab names the agent and the session it shows. The tmux server belongs
    // to this agent's sandbox, so the title is global and follows Ctrl-b n to the next session.
    // An agent name is a hostname, so it holds no `#` for tmux to expand.
    arguments.extend([
        "set-option".into(),
        "-g".into(),
        "set-titles".into(),
        "on".into(),
        ";".into(),
        "set-option".into(),
        "-g".into(),
        "set-titles-string".into(),
        format!(
            "{}/#{{?@agent_session_name,#{{@agent_session_name}},#S}}",
            session.agent
        ),
        ";".into(),
    ]);
    // A session-local override can shadow the global default on older sessions.
    arguments.extend([
        "set-option".into(),
        "-t".into(),
        pane_target(session),
        "mouse".into(),
        "on".into(),
        ";".into(),
        "attach-session".into(),
        "-t".into(),
        exact_target(session),
    ]);
    arguments
}

fn attach_spec(session: &Session) -> ExecutionSpec {
    ExecutionSpec::command(SandboxPath::new("/usr/bin/tmux"), attach_arguments(session))
        // Host-specific TERM names are not necessarily installed in the guest.
        // Use the broadly available baseline while tmux mediates the terminal.
        .with_environment([
            ("LANG".into(), UTF8_LOCALE.into()),
            ("TERM".into(), PORTABLE_TERMINAL.into()),
        ])
}

/// The M0 Unix session runtime backed by tmux.
#[derive(Clone, Copy, Debug, Default)]
pub struct Tmux;

impl super::SessionRuntime for Tmux {
    fn observe<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
    ) -> ::sandbox::LocalFuture<'a, Result<Observation, Error>> {
        Box::pin(observe(session, sandbox))
    }

    fn start<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
        context: LaunchContext<'a>,
        token: &'a LaunchToken,
        resume: Option<&'a str>,
        initial_prompt: Option<&'a str>,
    ) -> ::sandbox::LocalFuture<'a, Result<(), Error>> {
        Box::pin(launch(session, sandbox, context, token, resume, initial_prompt))
    }

    fn stop<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
    ) -> ::sandbox::LocalFuture<'a, Result<(), Error>> {
        Box::pin(stop(session, sandbox))
    }

    fn input_ready<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
    ) -> ::sandbox::LocalFuture<'a, Result<bool, Error>> {
        Box::pin(async move {
            if let Some(ready) =
                input_ready_from_reports(&session.status.reported.activity, time::OffsetDateTime::now_utc())
            {
                return Ok(ready);
            }
            let output = run_lifecycle_execution(sandbox, ExecutionSpec::command(
                SandboxPath::new("/bin/sh"),
                ["-c".into(),
                 "/usr/bin/tmux display-message -p -t \"$1\" '#{cursor_flag} #{cursor_y} #{pane_title}' && /usr/bin/tmux capture-pane -p -t \"$1\"".into(),
                 "agent-input-ready".into(), pane_target(session)],
            ), "input readiness check").await?;
            // Provisioning publishes the launch before its pane necessarily exists.
            // tmux exits 1 while there is no server or target pane to inspect.
            if output.status.code == 1 {
                return Ok(false);
            }
            if !output.status.success() {
                return Err(Error::Session("could not inspect the harness input readiness".into()));
            }
            let screen = std::str::from_utf8(&output.stdout)
                .map_err(|error| Error::Session(format!("invalid terminal input state: {error}")))?;
            Ok(ready_input(screen)
                .is_some_and(|(line, title)| harness::input_ready_without_report(session.harness, line, title)))
        })
    }

    fn prompt<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
        prompt: &'a str,
    ) -> ::sandbox::LocalFuture<'a, Result<(), Error>> {
        Box::pin(deliver(session, sandbox, prompt))
    }

    fn turns<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
        last: Option<usize>,
    ) -> ::sandbox::LocalFuture<'a, Result<Vec<Turn>, Error>> {
        Box::pin(turns(session, sandbox, last))
    }

    fn mark_conversation<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
        prompt: &'a str,
    ) -> ::sandbox::LocalFuture<'a, Result<ConversationMark, Error>> {
        Box::pin(mark_conversation(session, sandbox, prompt))
    }

    fn follow_conversation<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
        mark: &'a mut ConversationMark,
    ) -> ::sandbox::LocalFuture<'a, Result<TurnSignals, Error>> {
        Box::pin(follow_conversation(session, sandbox, mark))
    }

    fn terminal<'a>(
        &'a self,
        session: &'a Session,
        sandbox: &'a SandboxHandle,
        size: ::sandbox::terminal::TerminalSize,
    ) -> ::sandbox::LocalFuture<'a, Result<::sandbox::terminal::StartedTerminalExecution, Error>> {
        // tmux's client takes SIGTERM as a detach, so terminating this Execution leaves the session running.
        let request = ::sandbox::terminal::StartTerminalExecutionRequest::new(attach_spec(session), size);
        Box::pin(async move { Ok(sandbox.start_terminal_execution(request).await?) })
    }
}

/// Selects the current input cursor's line from a terminal snapshot. Readiness
/// must not be inferred from a prompt retained elsewhere in terminal history.
fn ready_input(screen: &str) -> Option<(&str, &str)> {
    let mut lines = screen.lines();
    let mut cursor = lines.next()?.split_whitespace();
    if cursor.next()? != "1" {
        return None;
    }
    let row = cursor.next()?.parse::<usize>().ok()?;
    let title = cursor.next()?;
    if cursor.next().is_some() {
        return None;
    }
    lines.nth(row).map(|line| (line, title))
}

/// Delivers operator input to a running tmux session.
///
/// Input is held for [`INPUT_READY_GRACE`] after the latest reported hook
/// event unless the harness is waiting for input (see [`input_ready_in`]). The
/// prompt is then written to a sandbox file and loaded into a private tmux
/// buffer, pasted into the session's pane with bracketed paste so newlines
/// stay literal input, then submitted with a trailing Enter after a short settling
/// interval so the TUI can consume the paste before handling submission. Bracketed paste
/// is why a multi-line prompt is not submitted line by line by the harness TUI.
///
/// File and buffer carry a per-delivery name, so two deliveries in flight for
/// the same session cannot overwrite each other's payload; the session service
/// additionally serializes deliveries per session.
async fn deliver(session: &Session, sandbox: &SandboxHandle, prompt: &str) -> Result<(), Error> {
    use std::io::Cursor;

    let buffer = format!("agent-prompt-{}-{}", session.id, uuid::Uuid::new_v4());
    let file = format!("/tmp/{buffer}");
    if let Some(quiet) = input_ready_in(&session.status.reported.activity, time::OffsetDateTime::now_utc()) {
        tokio::time::sleep(quiet).await;
    }
    tokio::time::timeout(
        LIFECYCLE_EXECUTION_TIMEOUT,
        sandbox.write_file(
            &SandboxPath::new(file.clone()),
            Box::pin(Cursor::new(prompt.as_bytes().to_vec())),
        ),
    )
    .await
    .map_err(|_| Error::Session("writing the prompt into the sandbox timed out".into()))??;
    let delivered = run_lifecycle_execution(
        sandbox,
        ExecutionSpec::command(
            SandboxPath::new("/bin/sh"),
            [
                "-c".into(),
                include_str!("deliver.sh").into(),
                "agent-session-deliver".into(),
                file,
                buffer,
                pane_target(session),
            ],
        ),
        "prompt delivery",
    )
    .await
    .map_err(|error| match error {
        Error::Session(message) if message == "prompt delivery timed out" => Error::Session(
            "prompt delivery timed out; the prompt may have reached the harness, so check turns before retrying".into(),
        ),
        error => error,
    })?;
    if delivered.status.success() {
        Ok(())
    } else {
        Err(Error::Session(format!(
            "tmux failed to deliver input to session {} with exit code {}",
            session.id, delivered.status.code
        )))
    }
}

/// Whether the harness can take input, as far as its reports tell, or `None` when it has not
/// reported in this launch and only its screen can tell.
fn input_ready_from_reports(activity: &Activity, now: time::OffsetDateTime) -> Option<bool> {
    match activity.phase {
        Phase::Ready => Some(true),
        _ if activity.blocked.is_some() => Some(true),
        Phase::Working => Some(input_ready_in(activity, now).is_none()),
        Phase::Unknown | Phase::Launching => activity.last_event_at.map(|_| input_ready_in(activity, now).is_none()),
    }
}

/// How much longer to hold input for a harness whose latest report is
/// recent, or `None` when it can take input now: a harness waiting for input,
/// or blocked on the operator, is ready by definition, and one whose last report
/// is older than [`INPUT_READY_GRACE`] has had its input loop up for at least that long.
fn input_ready_in(activity: &Activity, now: time::OffsetDateTime) -> Option<std::time::Duration> {
    if activity.phase == Phase::Ready || activity.blocked.is_some() {
        return None;
    }
    let last = activity.last_event_at?;
    // A clock that stepped back puts the event in the future. It counts as fresh, so `deliver`, which
    // sleeps once, waits at most the grace rather than the step. A caller that polls still sees it
    // as fresh until the clock catches up.
    let quiet = (now - last).max(time::Duration::ZERO);
    let grace = time::Duration::try_from(INPUT_READY_GRACE).ok()?;
    if quiet >= grace {
        None
    } else {
        std::time::Duration::try_from(grace - quiet).ok()
    }
}

/// Reads the harness transcript the session reported and parses it into turns.
///
/// The path travels as a positional argument, never interpolated into shell
/// text. A harness that has not reported a transcript yet, or has reported one
/// it has not created yet, has an empty conversation.
async fn turns(session: &Session, sandbox: &SandboxHandle, last: Option<usize>) -> Result<Vec<Turn>, Error> {
    const MAX_TRANSCRIPT_BYTES: usize = 64 * 1024 * 1024;
    const SCRIPT: &str = "[ -f \"$1\" ] || exit 0; exec /usr/bin/tail -c \"$2\" -- \"$1\"";
    let Some(path) = session.status.reported.harness_transcript_path.as_deref() else {
        return Ok(Vec::new());
    };
    if last == Some(0) {
        return Ok(Vec::new());
    }
    let read = run_lifecycle_execution(
        sandbox,
        ExecutionSpec::command(
            SandboxPath::new("/bin/sh"),
            [
                "-c".into(),
                SCRIPT.into(),
                "agent-session-transcript".into(),
                path.into(),
                (MAX_TRANSCRIPT_BYTES + 1).to_string(),
            ],
        ),
        "reading the session conversation",
    )
    .await?;
    if !read.status.success() {
        return Err(Error::Session(format!(
            "reading the conversation of session {} failed with exit code {}",
            session.id, read.status.code
        )));
    }
    parse_transcript_suffix(session.harness, &read.stdout, last, MAX_TRANSCRIPT_BYTES)
}

/// Most of the conversation one follow reads; the next follow reads on from there.
const FOLLOW_READ_BYTES: usize = 4 * 1024 * 1024;

/// Marks the end of the transcript the session reported. A transcript the harness has not
/// created yet ends at its start.
async fn mark_conversation(
    session: &Session,
    sandbox: &SandboxHandle,
    prompt: &str,
) -> Result<ConversationMark, Error> {
    const SCRIPT: &str = "[ -f \"$1\" ] || { echo 0; exit 0; }; exec /usr/bin/stat -c %s -- \"$1\"";
    let Some(tracker) = harness::TurnTracker::new(session.harness, prompt) else {
        return Ok(ConversationMark::default());
    };
    let path = session.status.reported.harness_transcript_path.clone();
    let offset = match path.as_deref() {
        Some(path) => {
            let size = run_lifecycle_execution(
                sandbox,
                ExecutionSpec::command(
                    SandboxPath::new("/bin/sh"),
                    [
                        "-c".into(),
                        SCRIPT.into(),
                        "agent-session-transcript-size".into(),
                        path.into(),
                    ],
                ),
                "marking the session conversation",
            )
            .await?;
            if !size.status.success() {
                return Err(Error::Session(format!(
                    "marking the conversation of session {} failed with exit code {}",
                    session.id, size.status.code
                )));
            }
            std::str::from_utf8(&size.stdout)
                .ok()
                .and_then(|size| size.trim().parse().ok())
                .ok_or_else(|| Error::Session("the transcript size is not a number".into()))?
        }
        None => 0,
    };
    Ok(ConversationMark {
        path,
        offset,
        tracker: Some(tracker),
    })
}

/// Reads the transcript from `mark` on, at most [`FOLLOW_READ_BYTES`], and folds its complete
/// lines. A line still being written is read again next time.
async fn follow_conversation(
    session: &Session,
    sandbox: &SandboxHandle,
    mark: &mut ConversationMark,
) -> Result<TurnSignals, Error> {
    const SCRIPT: &str = "[ -f \"$1\" ] || exit 0; /usr/bin/tail -c +\"$2\" -- \"$1\" | /usr/bin/head -c \"$3\"";
    let Some(tracker) = mark.tracker.as_mut() else {
        return Ok(TurnSignals::default());
    };
    let path = session.status.reported.harness_transcript_path.as_deref();
    if path != mark.path.as_deref() {
        // The harness reported its transcript after the mark, or started another one. All of it
        // came after the mark.
        mark.path = path.map(str::to_owned);
        mark.offset = 0;
    }
    let Some(path) = path else {
        return Ok(tracker.signals());
    };
    let read = run_lifecycle_execution(
        sandbox,
        ExecutionSpec::command(
            SandboxPath::new("/bin/sh"),
            [
                "-c".into(),
                SCRIPT.into(),
                "agent-session-transcript-follow".into(),
                path.into(),
                (mark.offset + 1).to_string(),
                FOLLOW_READ_BYTES.to_string(),
            ],
        ),
        "following the session conversation",
    )
    .await?;
    if !read.status.success() {
        return Err(Error::Session(format!(
            "following the conversation of session {} failed with exit code {}",
            session.id, read.status.code
        )));
    }
    let complete = complete_lines(&read.stdout, FOLLOW_READ_BYTES);
    tracker.push(&read.stdout[..complete]);
    mark.offset += complete as u64;
    Ok(tracker.signals())
}

/// The length of the complete lines at the start of `read`. A read of `limit` bytes without a
/// line end holds part of one longer line, which is passed over whole.
fn complete_lines(read: &[u8], limit: usize) -> usize {
    match read.iter().rposition(|byte| *byte == b'\n') {
        Some(end) => end + 1,
        None if read.len() >= limit => read.len(),
        None => 0,
    }
}

fn parse_transcript_suffix(
    kind: crate::Harness,
    bytes: &[u8],
    last: Option<usize>,
    max_bytes: usize,
) -> Result<Vec<Turn>, Error> {
    let truncated = bytes.len() > max_bytes;
    if truncated && last.is_none() {
        return Err(Error::Session(format!(
            "conversation exceeds the {} MiB read limit; retry with --last",
            max_bytes / 1024 / 1024
        )));
    }
    let bytes = if truncated {
        let after_partial_line = bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or_else(|| &bytes[bytes.len()..], |newline| &bytes[newline + 1..]);
        harness::trim_partial_transcript(kind, after_partial_line)
    } else {
        bytes
    };
    let mut turns = harness::parse_transcript(kind, bytes)?;
    if let Some(last) = last {
        if truncated && turns.len() < last {
            return Err(Error::Session(format!(
                "the last {last} complete turns do not fit within the {} MiB transcript read limit; request fewer turns",
                max_bytes / 1024 / 1024
            )));
        }
        if turns.len() > last {
            turns.drain(0..turns.len() - last);
        }
    }
    Ok(turns)
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use sandbox::{
        EnsureSandboxRequest, Platform, RetentionPolicy, RootFilesystem, SandboxHandle, SandboxName, SandboxResources,
        SandboxService, SandboxSpec,
        execution::{ExecutionEvent, ExecutionSpec, ExitStatus, Program},
        image::ImageSource,
        init::InitSystem,
        memory,
    };

    use crate::{
        harness,
        sessions::{Activity, Part, Phase},
    };

    use super::{INPUT_READY_GRACE, Observation, complete_lines, input_ready_in, parse_transcript_suffix};

    fn named_session() -> crate::sessions::Session {
        crate::sessions::Session {
            id: "dd4cdbaf-9ea0-477e-96dd-bbd6b1e4f7dc".parse().expect("Session ID"),
            agent_id: "38f41de4-6ff7-4679-ae46-678bc61e4dcb".parse().expect("Agent ID"),
            agent: "worker".into(),
            name: "review".to_string().try_into().expect("Session name"),
            harness: harness::test_harness(),
            model_selection: crate::ModelSelection::default(),
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            deletion_timestamp: None,
            archived_at: None,
            status: crate::sessions::Status::new(
                crate::sessions::Lifecycle::running(),
                crate::sessions::Reported::default(),
            ),
            activation_generation: 0,
            observed_activation_generation: 0,
        }
    }

    #[test]
    fn a_launch_tells_the_harness_where_it_runs_and_labels_the_session_with_its_name() {
        let session = named_session();
        let arguments = super::launch_arguments(
            &session,
            super::LaunchContext {
                platform_api_url: "http://platform",
                agent: "worker",
                source_directory: std::path::Path::new("/Users/someone/code/app"),
                host: "laptop",
                working_directory: crate::sandbox::platform::WORKING_DIRECTORY,
            },
            &crate::sessions::LaunchToken::generate(),
            None,
            None,
        );
        let new_session = arguments
            .iter()
            .position(|argument| argument == "new-session")
            .expect("new-session");
        let environment: Vec<&str> = arguments[new_session..]
            .windows(2)
            .filter(|pair| pair[0] == "-e")
            .map(|pair| pair[1].as_str())
            .collect();
        let harness = format!("AGENT_HARNESS={}", session.harness);
        for expected in [
            "AGENT_NAME=worker",
            "AGENT_SESSION_NAME=review",
            "AGENT_HOST=laptop",
            "AGENT_SOURCE_DIRECTORY=/Users/someone/code/app",
            "AGENT_SESSION_ID=dd4cdbaf-9ea0-477e-96dd-bbd6b1e4f7dc",
            harness.as_str(),
        ] {
            assert!(environment.contains(&expected), "{expected} in {environment:?}");
        }
        assert_eq!(
            arguments[arguments.len() - 13..],
            [
                ";",
                "set-option",
                "-t",
                "=agent-session-dd4cdbaf-9ea0-477e-96dd-bbd6b1e4f7dc:",
                "@agent_session_name",
                "review",
                ";",
                "set-option",
                "-w",
                "-t",
                "=agent-session-dd4cdbaf-9ea0-477e-96dd-bbd6b1e4f7dc:",
                "@agent_harness",
                "1"
            ],
            "the label and the harness's window are set on the new session, after its command: {arguments:?}"
        );
        assert!(
            super::OBSERVE_SCRIPT.contains(&format!("#{{?{},", super::HARNESS_WINDOW_OPTION)),
            "the observation counts the window the launch marks"
        );
    }

    #[test]
    fn the_extended_keys_format_is_set_quietly_so_older_tmux_still_runs_the_sequence() {
        let options = super::terminal_options();
        let position = options
            .iter()
            .position(|argument| argument == "extended-keys-format")
            .expect("format option");
        assert_eq!(options[position - 1], "-sq", "{options:?}");
        // No other option may use the quiet form: an unknown one elsewhere should still fail loudly.
        assert_eq!(options.iter().filter(|argument| *argument == "-sq").count(), 1);
    }

    async fn memory_sandbox() -> (Rc<memory::Provider>, SandboxHandle) {
        let backend = Rc::new(memory::Provider::new());
        let spec = SandboxSpec {
            image: ImageSource::Build {
                context: std::path::PathBuf::from("."),
                dockerfile: std::path::PathBuf::from("Dockerfile"),
                target: None,
            },
            platform: Platform::native("linux"),
            resources: SandboxResources::new(
                "1".parse().expect("CPU"),
                "512Mi".parse().expect("memory"),
                RootFilesystem::layered("1Gi".parse().expect("root filesystem")),
            ),
            init_system: InitSystem::Backend,
            retention_policy: RetentionPolicy::Retain,
        };
        let sandbox = SandboxService::new(backend.clone())
            .ensure(&EnsureSandboxRequest::new(
                SandboxName::new("conversation").expect("Sandbox name"),
                spec,
            ))
            .await
            .expect("Sandbox");
        (backend, sandbox)
    }

    /// Matches the execution that runs the script named `name` with `arguments` after it.
    fn runs(name: &'static str, arguments: Vec<String>) -> impl Fn(&ExecutionSpec) -> bool {
        move |spec| match spec.program() {
            Program::Command { args, .. } => args.get(2).is_some_and(|script| script == name) && args[3..] == arguments,
            Program::ImageEntrypoint => false,
        }
    }

    fn printed(stdout: &[u8]) -> Vec<ExecutionEvent> {
        vec![
            ExecutionEvent::Started { process_id: None },
            ExecutionEvent::Stdout(stdout.to_vec().into()),
            ExecutionEvent::Exited(ExitStatus { code: 0 }),
        ]
    }

    #[tokio::test(flavor = "local")]
    async fn following_the_conversation_reads_what_was_added_after_the_mark() {
        const FIRST: &str = "/home/agent/conversations/first.jsonl";
        const CLEARED: &str = "/home/agent/conversations/cleared.jsonl";
        const MARKER: &[u8] = b"{\"type\":\"user\",\"message\":{\"content\":\"[Request interrupted by user]\"}}\n";
        const ANSWER: &[u8] = b"{\"type\":\"assistant\",\"message\":{\"content\":[]}}\n";
        const STARTED_THEN_QUEUED: &[u8] = b"{\"type\":\"user\",\"turnOrigin\":\"human\",\"message\":{\"role\":\"user\",\"content\":\"Write a poem.\"}}\n{\"type\":\"queue-operation\",\"operation\":\"enqueue\",\"content\":\"Now a limerick.\"}\n";
        let follows = |path: &str, from: usize| {
            runs(
                "agent-session-transcript-follow",
                vec![path.into(), from.to_string(), super::FOLLOW_READ_BYTES.to_string()],
            )
        };
        let (backend, sandbox) = memory_sandbox().await;
        let mut session = named_session();
        assert!(
            harness::TurnTracker::new(session.harness, "").is_some(),
            "the test harness has a tracker"
        );
        session.status.reported.harness_transcript_path = Some(FIRST.into());

        // The conversation is 120 bytes long when the prompt is delivered, older markers included.
        backend.queue_execution_events_matching(
            runs("agent-session-transcript-size", vec![FIRST.into()]),
            printed(b"120\n"),
        );
        let mut mark = super::mark_conversation(&session, &sandbox, "Write a poem.")
            .await
            .expect("mark");

        // The answer so far, and a marker still being written.
        backend.queue_execution_events_matching(follows(FIRST, 121), printed(&[ANSWER, &MARKER[..10]].concat()));
        let signals = super::follow_conversation(&session, &sandbox, &mut mark)
            .await
            .expect("follow");
        assert!(!signals.interrupted, "a marker still being written");

        backend.queue_execution_events_matching(follows(FIRST, 121 + ANSWER.len()), printed(MARKER));
        let signals = super::follow_conversation(&session, &sandbox, &mut mark)
            .await
            .expect("follow");
        assert!(signals.interrupted, "the marker, read again once it is complete");

        // `/clear` starts another conversation, all of which came after the mark.
        backend.queue_execution_events_matching(
            runs("agent-session-transcript-size", vec![FIRST.into()]),
            printed(b"200\n"),
        );
        let mut mark = super::mark_conversation(&session, &sandbox, "Write a poem.")
            .await
            .expect("mark");
        session.status.reported.harness_transcript_path = Some(CLEARED.into());
        backend.queue_execution_events_matching(follows(CLEARED, 1), printed(MARKER));
        let signals = super::follow_conversation(&session, &sandbox, &mut mark)
            .await
            .expect("follow");
        assert!(signals.interrupted, "a new conversation is read from its start");

        // The conversation is followed for the prompt: input queued once its turn has started is
        // someone else's.
        backend.queue_execution_events_matching(
            runs("agent-session-transcript-size", vec![CLEARED.into()]),
            printed(b"0\n"),
        );
        let mut mark = super::mark_conversation(&session, &sandbox, "Write a poem.")
            .await
            .expect("mark");
        backend.queue_execution_events_matching(follows(CLEARED, 1), printed(STARTED_THEN_QUEUED));
        let signals = super::follow_conversation(&session, &sandbox, &mut mark)
            .await
            .expect("follow");
        assert!(!signals.pending, "input queued behind the prompt's turn");
    }

    #[tokio::test(flavor = "local")]
    async fn a_harness_whose_reports_say_it_all_has_no_conversation_followed() {
        let (backend, sandbox) = memory_sandbox().await;
        let mut session = named_session();
        session.status.reported.harness_transcript_path = Some("/home/agent/conversations/rollout.jsonl".into());
        let untracked = crate::Harness::ALL
            .into_iter()
            .filter(|harness| harness::TurnTracker::new(*harness, "").is_none())
            .collect::<Vec<_>>();
        assert_ne!(untracked, []);
        for harness in untracked {
            session.harness = harness;
            let mut mark = super::mark_conversation(&session, &sandbox, "Write a poem.")
                .await
                .expect("mark");
            let signals = super::follow_conversation(&session, &sandbox, &mut mark)
                .await
                .expect("follow");
            assert!(!signals.interrupted);
        }
        assert!(backend.execution_specs().is_empty(), "{:?}", backend.execution_specs());
    }

    #[test]
    fn following_reads_complete_lines_and_passes_over_a_line_longer_than_a_read() {
        assert_eq!(
            complete_lines(b"{\"a\":1}\n{\"b\":", 64),
            8,
            "a line still being written"
        );
        assert_eq!(complete_lines(b"{\"b\":", 64), 0);
        assert_eq!(complete_lines(b"", 64), 0);
        assert_eq!(complete_lines(&[b'x'; 64], 64), 64, "part of a longer line");
    }

    #[test]
    fn a_truncated_suffix_starts_at_the_first_complete_turn() {
        let transcript = concat!(
            "partial record\n",
            r#"{"type":"assistant","message":{"id":"old","content":[{"type":"text","text":"partial answer"}]}}"#,
            "\n",
            r#"{"type":"user","message":{"content":"latest prompt"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"id":"new","content":[{"type":"text","text":"latest answer"}]}}"#,
            "\n",
        );
        let turns = parse_transcript_suffix(
            harness::test_harness(),
            transcript.as_bytes(),
            Some(1),
            transcript.len() - 1,
        )
        .expect("last complete turn");
        assert!(matches!(
            turns[0].messages[0].parts[0],
            Part::Text { ref text } if text == "latest prompt"
        ));
    }

    #[test]
    fn a_truncated_transcript_requires_a_satisfiable_last_bound() {
        let transcript = concat!(
            "partial record\n",
            r#"{"type":"user","message":{"content":"only complete prompt"}}"#,
            "\n",
        );
        let max_bytes = transcript.len() - 1;

        let unbounded = parse_transcript_suffix(harness::test_harness(), transcript.as_bytes(), None, max_bytes)
            .expect_err("unbounded truncated transcript");
        assert!(unbounded.to_string().contains("retry with --last"));

        let too_many = parse_transcript_suffix(harness::test_harness(), transcript.as_bytes(), Some(2), max_bytes)
            .expect_err("too many complete turns");
        assert!(too_many.to_string().contains("request fewer turns"));
    }

    #[test]
    #[ignore = "requires Node.js and tmux; exercises input in an isolated terminal server"]
    fn delivery_and_transcript_freshness_in_a_real_terminal() {
        let output = std::process::Command::new("node")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/tmux_delivery.mjs"))
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/src/sessions/runtime/deliver.sh"))
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/src/sessions/runtime/observe.sh"))
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/src/sessions/runtime/stop.sh"))
            .output()
            .expect("Node.js");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn readiness_requires_a_visible_cursor_on_the_current_line() {
        assert_eq!(
            super::ready_input("1 1 title\nold prompt\ncurrent input\n"),
            Some(("current input", "title"))
        );
        assert_eq!(super::ready_input("0 1 title\nold prompt\ncurrent input\n"), None);
        assert_eq!(super::ready_input("1 8 title\nold prompt\n"), None);
        assert_eq!(super::ready_input("invalid\nold prompt\n"), None);
    }

    /// A launching harness that reported is ready after the grace, as a harness takes input soon
    /// after it starts; one that has not reported is left to its screen, as a harness can report
    /// nothing before its first prompt.
    #[test]
    fn reports_decide_readiness_unless_the_launch_has_not_reported() {
        let now = time::OffsetDateTime::from_unix_timestamp(10_000).expect("timestamp");
        let activity = |phase, reported: Option<i64>| Activity {
            phase,
            last_event_at: reported.map(|seconds| now - time::Duration::seconds(seconds)),
            ..Activity::default()
        };
        let cases = [
            (activity(Phase::Ready, None), Some(true)),
            (activity(Phase::Working, Some(0)), Some(false)),
            (activity(Phase::Working, Some(3)), Some(true)),
            (activity(Phase::Launching, Some(0)), Some(false)),
            (activity(Phase::Launching, Some(3)), Some(true)),
            (activity(Phase::Unknown, Some(3)), Some(true)),
            (activity(Phase::Launching, None), None),
            (activity(Phase::Unknown, None), None),
            (
                Activity {
                    blocked: Some(crate::sessions::Blocker {
                        kind: crate::sessions::BlockerKind::Question,
                        request: None,
                        since: now,
                    }),
                    ..activity(Phase::Working, Some(0))
                },
                Some(true),
            ),
        ];
        for (activity, expected) in cases {
            assert_eq!(
                super::input_ready_from_reports(&activity, now),
                expected,
                "{activity:?}"
            );
        }
    }

    #[test]
    fn input_waits_out_the_grace_after_a_recent_event_unless_the_harness_is_waiting() {
        let now = time::OffsetDateTime::from_unix_timestamp(10_000).expect("timestamp");
        let just_started = Activity {
            phase: Phase::Working,
            last_event_at: Some(now - time::Duration::milliseconds(500)),
            ..Activity::default()
        };
        assert_eq!(
            input_ready_in(&just_started, now),
            Some(std::time::Duration::from_millis(1_500))
        );
        let quiet = Activity {
            phase: Phase::Working,
            last_event_at: Some(now - time::Duration::seconds(30)),
            ..Activity::default()
        };
        assert_eq!(input_ready_in(&quiet, now), None);
        let waiting = Activity {
            phase: Phase::Ready,
            ..just_started.clone()
        };
        assert_eq!(
            input_ready_in(&waiting, now),
            None,
            "a completed turn means the input loop is up"
        );
        let blocked = Activity {
            blocked: Some(crate::sessions::Blocker {
                kind: crate::sessions::BlockerKind::Permission,
                request: None,
                since: now,
            }),
            ..just_started
        };
        assert_eq!(
            input_ready_in(&blocked, now),
            None,
            "a blocked harness waits for the operator"
        );
        assert_eq!(
            input_ready_in(&Activity::default(), now),
            None,
            "nothing reported yet imposes no grace"
        );
        let after_a_clock_step = Activity {
            phase: Phase::Working,
            last_event_at: Some(now + time::Duration::seconds(60)),
            ..Activity::default()
        };
        assert_eq!(
            input_ready_in(&after_a_clock_step, now),
            Some(INPUT_READY_GRACE),
            "a clock that stepped back holds input for the grace, not for the step"
        );
    }

    #[test]
    fn parses_guest_calculated_idle_age() {
        let Observation::Alive { attached, idle_seconds } =
            super::parse_observation("0 301\n").expect("valid observation")
        else {
            panic!("expected a live session");
        };
        assert!(!attached);
        assert_eq!(idle_seconds, 301);
    }

    #[test]
    fn observes_a_session_with_several_clients_as_attached() {
        let Observation::Alive { attached, .. } = super::parse_observation("2 0\n").expect("valid observation") else {
            panic!("expected a live session");
        };
        assert!(attached);
        assert!(super::parse_observation("x 0\n").is_err());
    }

    #[test]
    fn distinguishes_a_missing_session_from_an_observation_failure() {
        assert!(matches!(
            super::classify_observation(ExitStatus { code: 10 }, &[]).expect("missing observation"),
            Observation::Missing
        ));

        let Err(error) = super::classify_observation(ExitStatus { code: 2 }, &[]) else {
            panic!("tmux failure must not look like a missing session");
        };
        assert!(error.to_string().contains("exit code 2"));
    }

    /// Real tmux and terminal clients, driven by Node.js through `script`, which is Linux-only here.
    #[cfg(target_os = "linux")]
    mod real_terminal {
        use time::OffsetDateTime;

        use crate::sessions::{Lifecycle, Reported, Session, Status};

        use super::super::{attach_spec, session_name, terminal_options};

        fn test_session(model_selection: crate::ModelSelection) -> Session {
            Session {
                id: "dd4cdbaf-9ea0-477e-96dd-bbd6b1e4f7dc".parse().expect("Session ID"),
                agent_id: "38f41de4-6ff7-4679-ae46-678bc61e4dcb".parse().expect("Agent ID"),
                agent: "worker".into(),
                name: "s1".to_string().try_into().expect("Session name"),
                harness: crate::harness::test_harness(),
                model_selection,
                created_at: OffsetDateTime::UNIX_EPOCH,
                deletion_timestamp: None,
                archived_at: None,
                status: Status::new(Lifecycle::running(), Reported::default()),
                activation_generation: 0,
                observed_activation_generation: 0,
            }
        }

        /// The arguments and environment the runtime attaches a terminal with, for a driver to attach a real
        /// client exactly as the runtime does.
        fn attachment(session: &Session) -> String {
            let spec = attach_spec(session);
            let sandbox::execution::Program::Command { args, .. } = spec.program() else {
                panic!("tmux attaches by command");
            };
            serde_json::json!({
                "arguments": args,
                "environment": spec.environment(),
            })
            .to_string()
        }

        #[test]
        #[ignore = "requires Node.js, tmux and script; exercises scrollback, UTF-8, detaching and SIGTERM in an isolated terminal server"]
        fn scrollback_in_a_real_terminal() {
            let session = test_session(crate::ModelSelection::default());
            let output = std::process::Command::new("node")
                .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/tmux_scrollback.mjs"))
                .arg(serde_json::to_string(&terminal_options()).expect("options"))
                .arg(attachment(&session))
                .arg(session_name(&session))
                .output()
                .expect("Node.js");
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        #[test]
        #[ignore = "requires Node.js, tmux and script; exercises the host terminal's title in an isolated terminal server"]
        fn title_names_the_agent_and_session_in_a_real_terminal() {
            let session = test_session(crate::ModelSelection::default());
            let output = std::process::Command::new("node")
                .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/tmux_title.mjs"))
                .arg(serde_json::to_string(&terminal_options()).expect("options"))
                .arg(attachment(&session))
                .arg(session_name(&session))
                .arg(&session.agent)
                .output()
                .expect("Node.js");
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        #[test]
        #[ignore = "requires Node.js, tmux and script; exercises Ctrl-Z in an isolated terminal server"]
        fn suspend_is_refused_in_a_real_terminal() {
            let session = test_session(crate::ModelSelection::default());
            let output = std::process::Command::new("node")
                .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/tmux_suspend.mjs"))
                .arg(serde_json::to_string(&terminal_options()).expect("options"))
                .arg(attachment(&session))
                .arg(session_name(&session))
                .output()
                .expect("Node.js");
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
