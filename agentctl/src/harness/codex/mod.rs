//! `OpenAI` Codex CLI harness adapter.

use std::{fmt::Write as _, io::Read as _};

use base64::Engine as _;
use sandbox::secret_store::SecretReference;

use crate::{
    Error,
    harness::{LaunchRequest, LoginName, MediatedSecret, ProcessLaunch, login::LoginStore, shell_single_quoted},
    persistence,
    sign_in::{SandboxSignIn, artifact_text},
};

pub(super) mod authentication;
mod bootstrap;
mod hooks;

pub(super) use hooks::evidence;
pub(super) mod transcript;

const PROVIDER: &str = "codex";
/// Codex keeps its settings in `~/.codex` and reads skills from the Agent Skills directory.
pub(super) const FOOTPRINT: super::Footprint = super::Footprint {
    executable: "codex",
    directory: ".codex",
    skills_directory: ".agents/skills",
};
const ACCESS_SECRET: &str = "codex-access-token";
const REFRESH_SECRET: &str = "codex-refresh-token";
const ACCOUNT_SECRET: &str = "codex-account-id";
pub(super) const LOGINS: LoginStore = LoginStore::new(PROVIDER, &[ACCESS_SECRET, REFRESH_SECRET, ACCOUNT_SECRET]);
pub(super) const ACCESS_ENVIRONMENT: &str = "AGENT_CODEX_ACCESS_TOKEN";
const ACCOUNT_ENVIRONMENT: &str = "AGENT_CODEX_ACCOUNT_ID";
const ACCESS_PLACEHOLDER: &str = concat!(
    "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.",
    "eyJleHAiOjQxMDI0NDQ4MDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X2FjY291bnRfaWQiOiJhZ2VudC1tZWRpYXRlZC1jb2RleC1hY2NvdW50LXBsYWNlaG9sZGVyIn19.",
    "agent"
);
const ACCOUNT_PLACEHOLDER: &str = "agent-mediated-codex-account-placeholder";
const REFRESH_PLACEHOLDER: &str = "agent-mediated-codex-refresh-placeholder-not-a-real-token";
const CHATGPT_HOST: &str = "chatgpt.com";
/// Keeps a login's grant in its own `auth.json` file, minted by signing in to `ChatGPT`.
const LOGIN_CONFIGURATION: [&str; 4] = [
    "-c",
    "cli_auth_credentials_store=\"file\"",
    "-c",
    "forced_login_method=\"chatgpt\"",
];

/// The login whose access token `reference` names. That token is refreshed before it is resolved.
pub(super) fn access_login(reference: &SecretReference) -> Option<LoginName> {
    LOGINS.login_of(ACCESS_SECRET, reference)
}

/// Codex's global instruction file, which holds the agent's instructions.
pub(super) fn instructions_path(home: &str) -> String {
    format!("{home}/.codex/AGENTS.md")
}

/// The stored Codex logins whose grant is complete.
pub(super) async fn usable_logins(database: &persistence::Database) -> Result<Vec<LoginName>, Error> {
    let mut usable = Vec::new();
    for login in LOGINS.logins(database).await? {
        if authentication::is_ready(database, &login).await? {
            usable.push(login);
        }
    }
    Ok(usable)
}

pub(super) async fn prepare(database: &persistence::Database, login: &LoginName) -> Result<Vec<MediatedSecret>, Error> {
    if !authentication::is_ready(database, login).await? {
        return Err(super::login_missing(super::Harness::Codex, login));
    }
    Ok(vec![
        MediatedSecret {
            environment: ACCESS_ENVIRONMENT,
            placeholder: ACCESS_PLACEHOLDER.into(),
            reference: LOGINS.secret(ACCESS_SECRET, login),
            allowed_hosts: vec![CHATGPT_HOST.into()],
        },
        MediatedSecret {
            environment: ACCOUNT_ENVIRONMENT,
            // The account ID is visible in authenticated workspace discovery. Codex 0.156
            // needs the selected ID locally to match that response before it can start.
            placeholder: authentication::selected_account_id(database, login).await?,
            reference: LOGINS.secret(ACCOUNT_SECRET, login),
            allowed_hosts: vec![CHATGPT_HOST.into()],
        },
    ])
}

/// The placeholder credential file agent setup gives Codex, in an agent with Codex.
///
/// The account variable is bound only while the agent has Codex, and survives Codex's default
/// shell environment policy, so it tells a current file from one an earlier Codex left behind.
pub(super) fn agent_credential(
    environment: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<zeroize::Zeroizing<String>, Error> {
    let missing = |reason: String| super::no_agent_login(super::Harness::Codex, &reason);
    if environment(ACCOUNT_ENVIRONMENT).is_none() {
        return Err(missing(format!("`{ACCOUNT_ENVIRONMENT}` is not set here")));
    }
    let home = environment("CODEX_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| environment("HOME").map(|home| std::path::Path::new(&home).join(".codex")))
        .ok_or_else(|| Error::Invalid("neither CODEX_HOME nor HOME is set".into()))?;
    let path = home.join("auth.json");
    let mut file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(missing(format!("{} does not exist", path.display())));
        }
        Err(error) => {
            return Err(Error::Invalid(format!(
                "could not read this agent's Codex credential file {}: {error}",
                path.display()
            )));
        }
    };
    let mut credential = zeroize::Zeroizing::new(String::new());
    file.read_to_string(&mut credential)?;
    Ok(credential)
}

pub(super) fn conflicts_with_managed_secret(name: &str, placeholder: Option<&str>) -> bool {
    matches!(name, ACCESS_ENVIRONMENT | ACCOUNT_ENVIRONMENT)
        || matches!(placeholder, Some(ACCESS_PLACEHOLDER | ACCOUNT_PLACEHOLDER))
}

pub(super) fn manages_environment(name: &str) -> bool {
    matches!(
        name,
        ACCESS_ENVIRONMENT | ACCOUNT_ENVIRONMENT | "CODEX_HOME" | "CODEX_CA_CERTIFICATE"
    )
}

/// Creates a separate `ChatGPT` login grant without reading the user's Codex home.
pub(super) fn acquire_host_credential(
    control_plane_home: &std::path::Path,
) -> Result<zeroize::Zeroizing<String>, Error> {
    let temporary_root = control_plane_home.join("tmp");
    std::fs::create_dir_all(&temporary_root)?;
    crate::local::home::secure_directory(&temporary_root)?;
    remove_stale_login_homes(&temporary_root);
    let home = tempfile::Builder::new()
        .prefix("codex-login-")
        .tempdir_in(temporary_root)?;
    let status = std::process::Command::new("codex")
        .env("CODEX_HOME", home.path())
        .env_remove("CODEX_ACCESS_TOKEN")
        .env_remove("CODEX_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .args(LOGIN_CONFIGURATION)
        .arg("login")
        .status()
        .map_err(|error| Error::Invalid(format!("could not start `codex login`: {error}")))?;
    if !status.success() {
        return Err(Error::Invalid(format!("`codex login` exited with {status}")));
    }

    let path = home.path().join("auth.json");
    if !std::fs::symlink_metadata(&path)?.file_type().is_file() {
        return Err(Error::Invalid(
            "`codex login` did not create a regular auth.json file".into(),
        ));
    }
    let mut credential = zeroize::Zeroizing::new(String::new());
    std::fs::File::open(path)?.read_to_string(&mut credential)?;
    if credential.trim().is_empty() {
        return Err(Error::Invalid("`codex login` created an empty auth.json file".into()));
    }
    Ok(credential)
}

/// The internal definition [`sandbox_sign_in`] runs in, whose image has Codex.
pub(super) const SIGN_IN_DEFINITION: &str = "sign-in-codex";

/// Creates a separate `ChatGPT` login grant with `codex login --device-auth` in a sandbox.
///
/// The device sign-in shows a link and a one-time code to enter there, so the
/// person signs in with a browser anywhere. Codex leaves the grant in the
/// `auth.json` of its usual home: the sign-in agent is deleted with everything
/// in it, so the sign-in needs no home of its own.
pub(super) fn sandbox_sign_in() -> SandboxSignIn {
    let arguments = std::iter::once("codex")
        .chain(LOGIN_CONFIGURATION)
        .chain(["login", "--device-auth"])
        .map(str::to_owned);
    SandboxSignIn::new(
        SIGN_IN_DEFINITION,
        sandbox::execution::ExecutionSpec::command(sandbox::SandboxPath::new("/usr/bin/env"), arguments),
        Some(sandbox::SandboxPath::new(format!(
            "{}/.codex/auth.json",
            crate::sandbox::platform::HOME
        ))),
        |url, _hyperlinked| is_sign_in_link(url),
        |_output, artifact| artifact_text("Codex", artifact),
    )
}

/// Whether `url` is the page where a Codex device sign-in takes its one-time code.
fn is_sign_in_link(url: &reqwest::Url) -> bool {
    url.host_str() == Some("auth.openai.com") && url.path().starts_with("/codex/device")
}

fn remove_stale_login_homes(temporary_root: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(temporary_root) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("codex-login-"))
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            let _ignored = std::fs::remove_dir_all(entry.path());
        }
    }
}

pub(super) async fn bootstrap_linux(
    sandbox: &sandbox::SandboxHandle,
    home: &str,
    instructions: &[u8],
    skills: &[crate::harness::Skill],
) -> Result<(), Error> {
    bootstrap::configure_linux(sandbox, home, instructions, skills).await
}

pub(super) async fn verify_linux(
    sandbox: &sandbox::SandboxHandle,
    expected_version: Option<&str>,
) -> Result<(), Error> {
    let output = super::version_output(sandbox, "codex").await?;
    if !output.status.success() {
        let message = format!("`codex --version` exited with code {}", output.status.code);
        // 126/127 mean the image does not provide the harness; retrying cannot change that.
        // Any other failure this early in the guest's life may be transient.
        return Err(if matches!(output.status.code, 126 | 127) {
            Error::Invalid(format!("Codex is missing: {message}"))
        } else {
            Error::SandboxSetup(message)
        });
    }
    let stdout = std::str::from_utf8(&output.stdout)
        .map_err(|_| Error::SandboxSetup("`codex --version` returned non-UTF-8 output".into()))?;
    let installed = stdout
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| Error::SandboxSetup("`codex --version` returned no version".into()))?;
    if let Some(expected) = expected_version.filter(|expected| *expected != installed) {
        return Err(Error::Invalid(format!(
            "declared Codex version {expected:?} does not match installed version {installed:?}"
        )));
    }
    Ok(())
}

/// Codex's provisional composer accepts pastes but drops submission keys. The
/// launch-owned session-ID title appears only after `SessionConfigured`, and
/// survives the header scrolling offscreen during resume. The pinned TUI
/// truncates UUIDs to 29 ASCII characters plus three dots.
pub(super) fn input_ready_without_report(cursor_line: &str, title: &str) -> bool {
    cursor_line.trim_start().starts_with("› ")
        && title.strip_suffix("...").is_some_and(|prefix| {
            prefix.len() == 29
                && prefix.bytes().enumerate().all(|(index, byte)| {
                    if matches!(index, 8 | 13 | 18 | 23) {
                        byte == b'-'
                    } else {
                        byte.is_ascii_hexdigit()
                    }
                })
        })
}

pub(super) fn launch_linux(request: &LaunchRequest<'_>) -> ProcessLaunch {
    let config = format!("{}/.codex", request.home);
    // Run Codex inside the session's pane rather than on the shared background server
    // Codex starts by default; launch overrides would otherwise fall back to embedded
    // mode with a startup warning.
    let flags = "--dangerously-bypass-approvals-and-sandbox --dangerously-bypass-hook-trust --no-daemon";
    // Launch-only overrides keep adapter-owned authentication and the fixed
    // session root non-interactive without overwriting builder config.toml.
    // Inline rendering lets tmux retain conversation output in pane history.
    // https://developers.openai.com/codex/config-reference
    let mut configuration = format!(
        "-c 'cli_auth_credentials_store=\"file\"' -c 'tui.alternate_screen=\"never\"' -c 'check_for_update_on_startup=false' -c 'tui.terminal_title=[\"session-id\"]' \
         -c 'tui.status_line=[\"model-with-reasoning\",\"current-dir\",\"git-branch\",\"context-used\",\"weekly-limit\",\"codex-version\",\"fast-mode\"]' \
         -c 'projects.{}.trust_level=\"trusted\"'",
        crate::sandbox::platform::WORKING_DIRECTORY
    );
    // Codex trusts a project by its own folder, so one a session starts in elsewhere, such as a
    // bind-mounted checkout, is trusted too. Its key is a dotted path, written unquoted, so only a
    // folder whose name needs no quoting is; Codex asks once about any other.
    let plain = |path: &str| {
        path.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'_' | b'-'))
    };
    if request.working_directory != crate::sandbox::platform::WORKING_DIRECTORY && plain(request.working_directory) {
        let _infallible = write!(
            configuration,
            " -c 'projects.{}.trust_level=\"trusted\"'",
            request.working_directory
        );
    }
    if let Some(model) = &request.model_selection.model {
        let _infallible = write!(configuration, " -m {}", shell_single_quoted(model.as_str()));
    }
    // Codex deprecated -c for effort. A profile overlays the builder's config.toml for this
    // launch. Encode the opaque effort as a valid profile name and publish the file atomically
    // so simultaneous launches can share it without ever reading a partial profile.
    let mut setup = String::new();
    if let Some(effort) = &request.model_selection.effort {
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(effort.as_str());
        let profile = format!("agentctl-effort-{encoded}");
        setup = format!(
            r#"profile_path="$CODEX_HOME/{profile}.config.toml"
               [ ! -d "$profile_path" ] &&
               tmp=$(mktemp "$CODEX_HOME/.agentctl-XXXXXX") &&
               printf '%s\n' 'model_reasoning_effort = "{effort}"' > "$tmp" &&
               mv -f "$tmp" "$profile_path" || exit 1;
            "#
        );
        let _infallible = write!(configuration, " --profile {profile}");
    }
    let base = format!("codex {flags} {configuration}");
    // A fresh conversation may start on a positional prompt; `--` keeps a prompt
    // that begins with `-` or names a subcommand (`resume`) positional.
    let fresh = request.initial_prompt.map_or_else(
        || base.clone(),
        |message| format!("{base} -- {}", shell_single_quoted(message)),
    );
    let resume = request.resume.and_then(|native| native.parse::<uuid::Uuid>().ok());
    let command = match resume {
        Some(native) => format!(
            "if /usr/bin/find {config}/sessions -type f \\( \
             -name 'rollout-*-{native}.jsonl' -o -name 'rollout-*-{native}.jsonl.zst' \\) \
             -print -quit 2>/dev/null | /usr/bin/grep -q .; \
             then exec codex resume {flags} {configuration} {native}; else exec {fresh}; fi"
        ),
        None => fresh,
    };
    ProcessLaunch {
        command: format!("{setup}{command}"),
        environment: vec![
            ("CODEX_HOME".into(), config),
            (
                "CODEX_CA_CERTIFICATE".into(),
                "/etc/ssl/certs/ca-certificates.crt".into(),
            ),
        ],
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    /// What `codex login --device-auth` prints.
    const SIGN_IN_OUTPUT: &str = "\nWelcome to Codex [v\x1b[90m0.130.0\x1b[0m]\n\x1b[90mOpenAI's command-line coding agent\x1b[0m\n\n\
        Follow these steps to sign in with ChatGPT using device code authorization:\n\n\
        1. Open this link in your browser and sign in to your account\n   \x1b[94mhttps://auth.openai.com/codex/device\x1b[0m\n\n\
        2. Enter this one-time code \x1b[90m(expires in 15 minutes)\x1b[0m\n   \x1b[94mBQ3T-XRW7K\x1b[0m\n";

    #[test]
    fn a_sandbox_sign_in_links_to_the_device_page_and_leaves_its_grant_in_a_file() {
        let links = super::sandbox_sign_in().links(SIGN_IN_OUTPUT.as_bytes());
        assert_eq!(
            links.iter().map(reqwest::Url::as_str).collect::<Vec<_>>(),
            ["https://auth.openai.com/codex/device"]
        );
        let sign_in = super::sandbox_sign_in();
        let mut shown = sign_in.shown();
        shown.push(SIGN_IN_OUTPUT.as_bytes());
        assert_eq!(
            shown.as_bytes(),
            b"",
            "a sign-in that leaves a file keeps nothing it showed"
        );
        let credential = sign_in
            .credential(SIGN_IN_OUTPUT.as_bytes(), Some(b"{\"auth_mode\":\"chatgpt\"}\n"))
            .expect("credential");
        assert_eq!(credential.as_str(), "{\"auth_mode\":\"chatgpt\"}");
        for artifact in [None, Some(b"\n".as_slice())] {
            sign_in
                .credential(SIGN_IN_OUTPUT.as_bytes(), artifact)
                .expect_err("a sign-in that left no file has no credential");
        }
    }

    #[test]
    fn inside_an_agent_a_login_takes_its_credential_file() {
        let directory = TempDir::new().expect("temporary directory");
        std::fs::create_dir(directory.path().join(".codex")).expect("Codex home");
        std::fs::write(directory.path().join(".codex/auth.json"), "placeholder file").expect("auth.json");
        let home = directory.path().as_os_str().to_owned();
        // The account variable, unlike the token's, survives Codex's default shell environment policy.
        let with_codex = |name: &str| match name {
            super::ACCOUNT_ENVIRONMENT => Some("account".into()),
            "HOME" => Some(home.clone()),
            _ => None,
        };
        let credential = super::agent_credential(with_codex).expect("credential");
        assert_eq!(credential.as_str(), "placeholder file");

        // A file an earlier Codex left behind, in an agent that no longer has it, is not a login to reuse.
        let without_codex = |name: &str| (name == "HOME").then(|| home.clone());
        let error = super::agent_credential(without_codex).expect_err("Agent without Codex");
        assert!(
            error.to_string().contains("`AGENT_CODEX_ACCOUNT_ID` is not set"),
            "{error}"
        );

        std::fs::remove_file(directory.path().join(".codex/auth.json")).expect("remove auth.json");
        let error = super::agent_credential(with_codex).expect_err("no file");
        assert!(error.to_string().contains("auth.json does not exist"), "{error}");
    }

    #[test]
    fn input_readiness_waits_for_the_initialized_composer() {
        let title = "01234567-1234-1234-1234-12345...";
        assert!(super::input_ready_without_report("› Ask Codex to do anything", title));
        assert!(super::input_ready_without_report("  › Find a bug", title));
        for title in ["", "agent-dev", "model: loading", "01234567-1234-1234-1234-1234g..."] {
            assert!(!super::input_ready_without_report("› Ask Codex to do anything", title));
        }
        for cursor in ["Starting Codex...", "Select a model", ""] {
            assert!(!super::input_ready_without_report(cursor, title));
        }
    }

    #[test]
    fn stale_private_login_homes_are_removed_without_touching_other_files() {
        let root = TempDir::new().expect("temporary directory");
        let stale = root.path().join("codex-login-stale");
        std::fs::create_dir(&stale).expect("stale login home");
        std::fs::write(stale.join("auth.json"), "refresh-canary").expect("stale credential");
        let unrelated = root.path().join("other-state");
        std::fs::create_dir(&unrelated).expect("unrelated state");

        super::remove_stale_login_homes(root.path());

        assert!(!stale.exists());
        assert!(unrelated.exists());
    }
}

/// Launches run under `sh` with a stub `codex` that records its arguments, in a temporary home
/// standing in for the guest's.
#[cfg(test)]
#[cfg(unix)]
mod launch_tests {
    use tempfile::TempDir;

    use crate::harness::{Effort, LaunchRequest, Model, ModelSelection, has_pair, test_launch_request};

    const NATIVE: &str = "160cdb4b-5997-464c-9d22-602786eb45d4";

    /// A Codex home whose `sessions` directory holds a rollout named `rollout`, if any.
    fn home_with_rollout(rollout: Option<&str>) -> TempDir {
        let home = TempDir::new().expect("temporary home");
        let day = home.path().join(".codex/sessions/2026/10/09");
        std::fs::create_dir_all(&day).expect("sessions directory");
        if let Some(rollout) = rollout {
            std::fs::write(day.join(rollout), "{}\n").expect("rollout");
        }
        home
    }

    /// The arguments Codex starts with when `request` launches it in `home`.
    fn launched(home: &TempDir, request: &LaunchRequest<'_>) -> Vec<String> {
        let home = home.path().to_str().expect("UTF-8 home");
        let launch = super::launch_linux(&LaunchRequest { home, ..*request });
        crate::harness::run_launch("codex", &launch).expect("Codex started")
    }

    fn count(arguments: &[String], value: &str) -> usize {
        arguments.iter().filter(|argument| *argument == value).count()
    }

    #[test]
    fn every_launch_renders_inline_without_the_shared_server_and_trusts_the_session_root() {
        let rollout = format!("rollout-2026-10-09T00-00-00-{NATIVE}.jsonl");
        for (rollout, resume) in [
            (None, None),
            (None, Some(NATIVE)),
            (Some(rollout.as_str()), Some(NATIVE)),
        ] {
            let arguments = launched(&home_with_rollout(rollout), &test_launch_request(resume, None));
            assert_eq!(count(&arguments, "tui.alternate_screen=\"never\""), 1, "{arguments:?}");
            assert_eq!(count(&arguments, "--no-daemon"), 1, "{arguments:?}");
            assert!(has_pair(&arguments, "-c", "cli_auth_credentials_store=\"file\""));
            assert!(has_pair(
                &arguments,
                "-c",
                "projects./home/agent/code.trust_level=\"trusted\""
            ));
            assert!(!arguments.iter().any(|argument| argument.contains("raw_output_mode")));
        }
    }

    #[test]
    fn resume_launch_requires_a_native_rollout() {
        for rollout in [
            format!("rollout-2026-10-09T00-00-00-{NATIVE}.jsonl"),
            format!("rollout-2026-10-09T00-00-00-{NATIVE}.jsonl.zst"),
        ] {
            let arguments = launched(
                &home_with_rollout(Some(&rollout)),
                &test_launch_request(Some(NATIVE), None),
            );
            assert_eq!(arguments.first().map(String::as_str), Some("resume"), "{rollout}");
            assert_eq!(arguments.last().map(String::as_str), Some(NATIVE), "{rollout}");
        }
        for rollout in [
            None,
            Some(format!("rollout-2026-10-09T00-00-00-{NATIVE}_old.jsonl")),
            Some(format!("rollout-2026-10-09T00-00-00-{NATIVE}.jsonl.bak")),
        ] {
            let arguments = launched(
                &home_with_rollout(rollout.as_deref()),
                &test_launch_request(Some(NATIVE), None),
            );
            assert!(!arguments.contains(&"resume".to_owned()), "{rollout:?}: {arguments:?}");
            assert!(!arguments.contains(&NATIVE.to_owned()), "{rollout:?}: {arguments:?}");
        }
    }

    #[test]
    fn non_uuid_native_id_is_not_a_codex_resume_target() {
        let home = home_with_rollout(Some("rollout-2026-10-09T00-00-00-opaque-harness-id.jsonl"));
        let arguments = launched(&home, &test_launch_request(Some("opaque-harness-id"), None));

        assert!(!arguments.contains(&"resume".to_owned()), "{arguments:?}");
    }

    #[test]
    fn a_fresh_launch_passes_the_first_prompt_as_one_argument() {
        // `--` keeps a prompt that starts with `-` or names a subcommand positional.
        let arguments = launched(
            &home_with_rollout(None),
            &test_launch_request(None, Some("fix it's\nbroken")),
        );

        assert!(
            arguments.ends_with(&["--".to_owned(), "fix it's\nbroken".to_owned()]),
            "{arguments:?}"
        );
        assert!(!arguments.contains(&"resume".to_owned()));
    }

    #[test]
    fn launches_select_no_model_or_effort_unless_the_session_carries_them() {
        let arguments = launched(&home_with_rollout(None), &test_launch_request(None, None));

        assert!(!arguments.contains(&"-m".to_owned()), "{arguments:?}");
        assert!(!arguments.contains(&"--profile".to_owned()), "{arguments:?}");
        assert!(
            !arguments
                .iter()
                .any(|argument| argument.contains("model_reasoning_effort"))
        );
    }

    #[test]
    fn model_and_effort_apply_to_fresh_and_resumed_conversations() {
        let selection = ModelSelection {
            model: Some(Model::new("gpt-5.4-codex").expect("model")),
            effort: Some(Effort::new("high").expect("effort")),
        };
        let selected = LaunchRequest {
            model_selection: &selection,
            ..test_launch_request(Some(NATIVE), Some("go"))
        };
        let rollout = format!("rollout-2026-10-09T00-00-00-{NATIVE}.jsonl");

        let defaults = "model_reasoning_effort = \"low\"\n";
        for (rollout, resume) in [(None, false), (Some(rollout.as_str()), true)] {
            let home = home_with_rollout(rollout);
            let config = home.path().join(".codex");
            std::fs::write(config.join("config.toml"), defaults).expect("builder config");
            let arguments = launched(&home, &selected);
            assert!(has_pair(&arguments, "-m", "gpt-5.4-codex"), "{arguments:?}");
            let profile = arguments
                .windows(2)
                .find(|pair| pair[0] == "--profile")
                .expect("profile");
            let path = config.join(format!("{}.config.toml", profile[1]));
            assert_eq!(
                std::fs::read_to_string(path).expect("effort profile").trim(),
                "model_reasoning_effort = \"high\""
            );
            assert_eq!(
                std::fs::read_to_string(config.join("config.toml")).expect("builder config"),
                defaults
            );
            if resume {
                assert_eq!(arguments.last().map(String::as_str), Some(NATIVE));
            } else {
                assert!(
                    arguments.ends_with(&["--".to_owned(), "go".to_owned()]),
                    "{arguments:?}"
                );
            }
        }
    }
}
