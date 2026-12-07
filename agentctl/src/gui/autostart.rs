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
    //! The registration is a `REG_SZ` value read and written as UTF-16, so a path in any language survives, which
    //! `reg.exe`'s output in the console's code page would not.

    use std::os::windows::ffi::OsStrExt as _;

    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, WIN32_ERROR},
        System::Registry::{
            HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
        },
    };

    use super::Command;

    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE: &str = "agentctl";

    pub(super) fn enabled() -> bool {
        registered().is_some()
    }

    pub(super) fn registered() -> Option<Command> {
        super::quoted_command(&read(KEY, VALUE).ok()??)
    }

    pub(super) fn set(command: Option<&Command>) -> Result<(), String> {
        command
            .map_or_else(|| delete(KEY, VALUE), |command| write(KEY, VALUE, &line(command)))
            .map_err(|error| format!("could not change {VALUE} under HKEY_CURRENT_USER\\{KEY}: {error}"))
    }

    /// The program and each argument in double quotes, which Windows splits back into the same words.
    pub(super) fn line(command: &Command) -> Vec<u16> {
        let quoted = |word: &std::ffi::OsStr| {
            let word = word.encode_wide().collect::<Vec<_>>();
            // Windows reads a backslash before a `"` as escaping it, so the backslashes that end a word, as a home such
            // as `D:\` does, are doubled. A word holds no `"`, since a Windows path cannot.
            let ending = word.iter().rev().take_while(|&&unit| unit == u16::from(b'\\')).count();
            std::iter::once(u16::from(b'"'))
                .chain(word)
                .chain(std::iter::repeat_n(u16::from(b'\\'), ending))
                .chain([u16::from(b'"')])
                .collect::<Vec<_>>()
        };
        let mut line = quoted(command.program.as_os_str());
        for argument in &command.arguments {
            line.push(u16::from(b' '));
            line.extend(quoted(std::ffi::OsStr::new(argument)));
        }
        line
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn checked(status: WIN32_ERROR) -> std::io::Result<()> {
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(std::io::Error::from_raw_os_error(
                i32::try_from(status).unwrap_or(i32::MAX),
            ))
        }
    }

    /// The text of `value` under `key` in `HKEY_CURRENT_USER`, or `None` when there is none.
    #[expect(unsafe_code, reason = "the registry is only reachable through the Windows API")]
    pub(super) fn read(key: &str, value: &str) -> std::io::Result<Option<String>> {
        let (key, value) = (wide(key), wide(value));
        let mut buffer = Vec::<u16>::new();
        loop {
            let mut bytes = u32::try_from(buffer.len() * 2).map_err(std::io::Error::other)?;
            let data = if buffer.is_empty() {
                std::ptr::null_mut()
            } else {
                buffer.as_mut_ptr().cast()
            };
            // SAFETY: `key` and `value` are NUL-terminated UTF-16 that outlive the call. `data` is null, which asks
            // only for the size, or `buffer`, whose size in bytes `bytes` holds for the call to read and update.
            let status = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    value.as_ptr(),
                    RRF_RT_REG_SZ,
                    std::ptr::null_mut(),
                    data,
                    &raw mut bytes,
                )
            };
            match status {
                ERROR_FILE_NOT_FOUND => return Ok(None),
                ERROR_SUCCESS if !buffer.is_empty() => {
                    buffer.truncate(usize::try_from(bytes).map_err(std::io::Error::other)? / 2);
                    while buffer.last() == Some(&0) {
                        buffer.pop();
                    }
                    return String::from_utf16(&buffer)
                        .map(Some)
                        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error));
                }
                // `bytes` is the size the value needs: asked for, or grown since the last call.
                ERROR_SUCCESS | ERROR_MORE_DATA => {
                    buffer = vec![
                        0;
                        usize::try_from(bytes)
                            .map_err(std::io::Error::other)?
                            .div_ceil(2)
                            .max(1)
                    ];
                }
                status => return checked(status).map(|()| None),
            }
        }
    }

    /// Sets `value` under `key` in `HKEY_CURRENT_USER` to the text `line`, making the key if it is missing.
    #[expect(unsafe_code, reason = "the registry is only reachable through the Windows API")]
    pub(super) fn write(key: &str, value: &str, line: &[u16]) -> std::io::Result<()> {
        let (key, value) = (wide(key), wide(value));
        let data = line.iter().copied().chain([0]).collect::<Vec<u16>>();
        let bytes = u32::try_from(data.len() * 2).map_err(std::io::Error::other)?;
        // SAFETY: `key` and `value` are NUL-terminated UTF-16, and `data` is `bytes` long and ends in a NUL, as a
        // `REG_SZ` must. All outlive the call, which only reads them.
        checked(unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                REG_SZ,
                data.as_ptr().cast(),
                bytes,
            )
        })
    }

    /// Removes `value` under `key` in `HKEY_CURRENT_USER`, if it is there.
    #[expect(unsafe_code, reason = "the registry is only reachable through the Windows API")]
    pub(super) fn delete(key: &str, value: &str) -> std::io::Result<()> {
        let (key, value) = (wide(key), wide(value));
        // SAFETY: `key` and `value` are NUL-terminated UTF-16 that outlive the call.
        match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr()) } {
            ERROR_FILE_NOT_FOUND => Ok(()),
            status => checked(status),
        }
    }
}

/// The command a line of words in double quotes runs, as Windows' registration holds it.
#[cfg_attr(not(windows), allow(dead_code))]
fn quoted_command(line: &str) -> Option<Command> {
    let mut words = line.split('"').skip(1).step_by(2).map(unquoted);
    Some(Command {
        program: PathBuf::from(words.next()?),
        arguments: words.collect(),
    })
}

/// A word as Windows reads it from between double quotes, where the backslashes that end it are doubled. One written
/// before they were keeps its single backslash.
#[cfg_attr(not(windows), allow(dead_code))]
fn unquoted(word: &str) -> String {
    let kept = word.trim_end_matches('\\');
    format!("{kept}{}", "\\".repeat((word.len() - kept.len()).div_ceil(2)))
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

    #[cfg(windows)]
    #[test]
    fn a_windows_registration_keeps_paths_that_are_not_ascii() {
        let key = format!(r"Software\digdir-agents-test-{}", std::process::id());
        let command = Command {
            program: PathBuf::from(r"C:\Users\Bjørn Ærlig\AppData\Local\Agent\releases\v1\agent-gui.exe"),
            arguments: vec![
                "--background".into(),
                "--home".into(),
                r"C:\Users\Bjørn Ærlig\.agent 日本\".into(),
            ],
        };
        let written = platform::write(&key, "agentctl", &platform::line(&command));
        let read = platform::read(&key, "agentctl");
        let deleted = platform::delete(&key, "agentctl");
        let gone = platform::read(&key, "agentctl");
        let _ = std::process::Command::new("reg.exe")
            .args(["delete", &format!(r"HKCU\{key}"), "/f"])
            .output();
        written.expect("write");
        let read = read.expect("read").expect("a registration");
        assert!(
            read.ends_with(r#"日本\\""#),
            "Windows reads one backslash before a quote as escaping it: {read}"
        );
        assert_eq!(quoted_command(&read), Some(command));
        deleted.expect("delete");
        assert_eq!(gone.expect("read after delete"), None);
    }

    #[test]
    fn a_windows_registration_reads_a_word_ending_in_a_backslash_however_it_was_written() {
        assert_eq!(unquoted(r"D:\\"), r"D:\");
        assert_eq!(
            unquoted(r"D:\"),
            r"D:\",
            "as written before the backslashes were doubled"
        );
        assert_eq!(unquoted(r"D:\a"), r"D:\a");
    }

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
