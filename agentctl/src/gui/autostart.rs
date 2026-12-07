//! Starting the GUI when the person logs in.
//!
//! Each desktop does it its own way for a program of the person's own: a `LaunchAgent` on macOS, a value under `Run`
//! in the registry on Windows, and an XDG autostart entry on Linux.
//!
//! Each names the program by a path and the home by its absolute path, since a login runs it from another folder and
//! without the person's environment. An update replaces the release the GUI runs from, and a managed installation's
//! `bin/agent-gui` follows the current release on macOS and Linux, so it names that. On Windows that is a launcher
//! script, which would open a console window at login, so [`follow_release`] points the registration at the release an
//! update switches to.

use std::path::{Path, PathBuf};

use crate::upgrade::InstallPaths;

/// What runs at login: the program, with its arguments.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Command {
    /// The program.
    pub program: PathBuf,
    /// Its arguments.
    pub arguments: Vec<String>,
}

/// Whether the GUI starts at login.
#[must_use]
pub fn enabled() -> bool {
    platform::enabled()
}

/// Turns starting at login on, with `command`, or off.
///
/// # Errors
///
/// Returns why the desktop's setting could not be changed.
pub fn set(command: Option<&Command>) -> Result<(), String> {
    platform::set(command)
}

/// Points a registration at the GUI of `release`, which an update switched to.
///
/// Only a registration that names a GUI in a release beside it changes. One that names another program stays.
///
/// # Errors
///
/// Returns why the desktop's setting could not be changed.
pub fn follow_release(release: &Path) -> Result<(), String> {
    let Some(current) = platform::registered() else {
        return Ok(());
    };
    let program = release.join(format!("agent-gui{}", std::env::consts::EXE_SUFFIX));
    if !program.is_file() || !in_releases_of(&current.program, release) {
        return Ok(());
    }
    set(Some(&Command {
        program,
        arguments: current.arguments,
    }))
}

/// Whether `program` is a GUI in a release beside `release`.
fn in_releases_of(program: &Path, release: &Path) -> bool {
    program.file_stem().is_some_and(|stem| stem == "agent-gui")
        && program.parent().and_then(Path::parent) == release.parent()
}

/// The command that starts this GUI at login for `home`, without opening the browser.
///
/// # Errors
///
/// Returns an error when this program cannot be found, or its path or `home` is not Unicode, which a desktop's
/// registration cannot hold.
pub fn this_program(home: &Path) -> Result<Command, String> {
    let program = std::env::current_exe().map_err(|error| format!("cannot find this program: {error}"))?;
    let home = home
        .to_str()
        .ok_or_else(|| format!("{} is not Unicode", home.display()))?;
    Ok(Command {
        program: stable(program),
        arguments: vec!["--background".to_owned(), "--home".to_owned(), home.to_owned()],
    })
}

/// `program`, or the link to it that follows updates when it runs from a managed installation that has one.
fn stable(program: PathBuf) -> PathBuf {
    let link = InstallPaths::resolve().ok().and_then(|paths| {
        let releases = common::fs::canonicalize(paths.releases()).ok()?;
        let runs = common::fs::canonicalize(&program).ok()?;
        let link = paths.bin().join(runs.file_name()?);
        // On Windows it is a launcher script, which would open a console window.
        (cfg!(unix) && runs.starts_with(releases) && common::fs::canonicalize(&link).ok()? == runs).then_some(link)
    });
    link.unwrap_or(program)
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{Command, PathBuf};

    const LABEL: &str = "no.digdir.agentctl";

    fn plist() -> Option<PathBuf> {
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join("Library/LaunchAgents")
                .join(format!("{LABEL}.plist"))
        })
    }

    /// The registration names the link that follows updates, so an update need not read it.
    pub(super) const fn registered() -> Option<Command> {
        None
    }

    pub(super) fn enabled() -> bool {
        plist().is_some_and(|path| path.is_file())
    }

    pub(super) fn set(command: Option<&Command>) -> Result<(), String> {
        let path = plist().ok_or("HOME is not set")?;
        let Some(command) = command else {
            return match std::fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    Err(format!("could not remove {}: {error}", path.display()))
                }
                _ => Ok(()),
            };
        };
        if let Some(directory) = path.parent() {
            std::fs::create_dir_all(directory)
                .map_err(|error| format!("could not create {}: {error}", directory.display()))?;
        }
        std::fs::write(&path, super::launch_agent(LABEL, command))
            .map_err(|error| format!("could not write {}: {error}", path.display()))
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{Command, PathBuf};

    fn entry() -> Option<PathBuf> {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
        Some(config.join("autostart/agentctl.desktop"))
    }

    /// The registration names the link that follows updates, so an update need not read it.
    pub(super) const fn registered() -> Option<Command> {
        None
    }

    pub(super) fn enabled() -> bool {
        entry().is_some_and(|path| path.is_file())
    }

    pub(super) fn set(command: Option<&Command>) -> Result<(), String> {
        let path = entry().ok_or("neither XDG_CONFIG_HOME nor HOME is set")?;
        let Some(command) = command else {
            return match std::fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    Err(format!("could not remove {}: {error}", path.display()))
                }
                _ => Ok(()),
            };
        };
        if let Some(directory) = path.parent() {
            std::fs::create_dir_all(directory)
                .map_err(|error| format!("could not create {}: {error}", directory.display()))?;
        }
        std::fs::write(&path, super::desktop_entry(command)?)
            .map_err(|error| format!("could not write {}: {error}", path.display()))
    }
}

#[cfg(windows)]
mod platform {
    use super::Command;

    const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE: &str = "agentctl";

    fn reg(arguments: &[&str]) -> std::io::Result<std::process::Output> {
        let mut command = std::process::Command::new("reg.exe");
        command.args(arguments).stdin(std::process::Stdio::null());
        crate::local::process::configure_hidden(&mut command);
        command.output()
    }

    pub(super) fn enabled() -> bool {
        registered().is_some()
    }

    pub(super) fn registered() -> Option<Command> {
        let output = reg(&["query", KEY, "/v", VALUE])
            .ok()
            .filter(|output| output.status.success())?;
        let text = String::from_utf8_lossy(&output.stdout);
        let line = text
            .lines()
            .find_map(|line| line.split_once("REG_SZ").map(|(_, value)| value))?;
        super::quoted_command(line)
    }

    pub(super) fn set(command: Option<&Command>) -> Result<(), String> {
        let output = match command {
            Some(command) => {
                let line = std::iter::once(format!("\"{}\"", command.program.display()))
                    .chain(command.arguments.iter().map(|argument| format!("\"{argument}\"")))
                    .collect::<Vec<_>>()
                    .join(" ");
                reg(&["add", KEY, "/v", VALUE, "/t", "REG_SZ", "/d", &line, "/f"])
            }
            None if !enabled() => return Ok(()),
            None => reg(&["delete", KEY, "/v", VALUE, "/f"]),
        }
        .map_err(|error| format!("could not run reg.exe: {error}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "reg.exe failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }
}

/// The command a line of words in double quotes runs, as Windows' registration holds it.
#[cfg_attr(not(windows), allow(dead_code))]
fn quoted_command(line: &str) -> Option<Command> {
    let mut words = line.split('"').skip(1).step_by(2).map(str::to_owned);
    Some(Command {
        program: PathBuf::from(words.next()?),
        arguments: words.collect(),
    })
}

/// A `LaunchAgent` that runs `command` when the person logs in.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn launch_agent(label: &str, command: &Command) -> String {
    let arguments = std::iter::once(command.program.display().to_string())
        .chain(command.arguments.iter().cloned())
        .fold(String::new(), |mut lines, argument| {
            lines.push_str("    <string>");
            lines.push_str(&xml_text(&argument));
            lines.push_str("</string>\n");
            lines
        });
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \x20 <key>Label</key>\n\
         \x20 <string>{}</string>\n\
         \x20 <key>ProgramArguments</key>\n\
         \x20 <array>\n\
         {arguments}\
         \x20 </array>\n\
         \x20 <key>RunAtLoad</key>\n\
         \x20 <true/>\n\
         \x20 <key>ProcessType</key>\n\
         \x20 <string>Interactive</string>\n\
         </dict>\n\
         </plist>\n",
        xml_text(label)
    )
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn xml_text(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// An XDG autostart entry that runs `command` when the person logs in.
///
/// # Errors
///
/// Returns an error when the program's path is not Unicode, which an entry cannot hold.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn desktop_entry(command: &Command) -> Result<String, String> {
    let program = command
        .program
        .to_str()
        .ok_or_else(|| format!("{} is not Unicode", command.program.display()))?;
    let line = std::iter::once(program)
        .chain(command.arguments.iter().map(String::as_str))
        .map(exec_word)
        .collect::<Vec<_>>()
        .join(" ");
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName=agentctl\nComment=Agents and their sessions\nExec={line}\n\
         Terminal=false\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n"
    ))
}

/// A word of an `Exec` line, quoted as the Desktop Entry Specification says. A reader undoes the escapes of every
/// string value before it reads the quotes, so each backslash of the quoting is escaped once more.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn exec_word(word: &str) -> String {
    let mut quoted = String::from("\"");
    for character in word.chars() {
        if matches!(character, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        // A percent sign starts a field code.
        if character == '%' {
            quoted.push('%');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted.replace('\\', "\\\\")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    fn command() -> Command {
        Command {
            program: PathBuf::from("/Users/kari/.local/bin/agent gui"),
            arguments: vec!["--background".into(), "--home".into(), "/tmp/a&b".into()],
        }
    }

    #[test]
    fn a_launch_agent_runs_the_program_at_login() {
        let plist = launch_agent("no.digdir.agentctl", &command());
        assert!(plist.contains("<string>no.digdir.agentctl</string>"));
        assert!(
            plist
                .contains("    <string>/Users/kari/.local/bin/agent gui</string>\n    <string>--background</string>\n")
        );
        assert!(plist.contains("<string>/tmp/a&amp;b</string>"), "{plist}");
        assert!(plist.contains("<key>RunAtLoad</key>\n  <true/>"), "{plist}");
    }

    #[test]
    fn a_windows_registration_reads_back_as_the_command_it_runs() {
        assert_eq!(
            quoted_command(
                r#"    "C:\Users\kari\AppData\Local\Agent\releases\v1-windows-x86_64\agent-gui.exe" "--background" "--home" "C:\Users\kari\.agent""#
            ),
            Some(Command {
                program: PathBuf::from(r"C:\Users\kari\AppData\Local\Agent\releases\v1-windows-x86_64\agent-gui.exe"),
                arguments: vec!["--background".into(), "--home".into(), r"C:\Users\kari\.agent".into()],
            })
        );
    }

    #[test]
    fn an_update_moves_a_registration_from_one_release_to_the_next() {
        let releases = Path::new("/opt/agent/releases");
        let next = releases.join("v2.0.0-macos-aarch64");
        assert!(in_releases_of(&releases.join("v1.0.0-macos-aarch64/agent-gui"), &next));
        assert!(
            !in_releases_of(Path::new("/opt/agent/bin/agent-gui"), &next),
            "a link that follows updates"
        );
        assert!(
            !in_releases_of(Path::new("/src/target/debug/agent-gui"), &next),
            "a development build"
        );
    }

    #[test]
    fn an_autostart_entry_quotes_each_word() {
        let entry = desktop_entry(&command()).expect("entry");
        assert!(
            entry.contains("Exec=\"/Users/kari/.local/bin/agent gui\" \"--background\" \"--home\" \"/tmp/a&b\"\n"),
            "{entry}"
        );
        assert_eq!(exec_word("50%$x\"y"), "\"50%%\\\\$x\\\\\"y\"");
        assert_eq!(exec_word("a\\b"), "\"a\\\\\\\\b\"", "a backslash takes four");
    }
}
