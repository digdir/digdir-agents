//! Sign-ins that run in a short-lived sandbox, so the host needs none of the programs they run.
//!
//! A sign-in's program talks to the person through a terminal that the host relays, and the person
//! signs in with a browser on the host, at the pages the program links to. What it signs in to is
//! the sign-in's own business: each one names its program, the pages it may open and where its
//! credential is left.

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{Error, harness::Harness};

/// What a sign-in signs in to, and the login agentd keeps it as. agentd keeps it itself, so the credential never
/// leaves agentd and the sign-in's sandbox.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Keep {
    /// A harness's login, for the agents that run the harness.
    Harness {
        harness: Harness,
        login: crate::harness::LoginName,
    },
    /// A GitHub login, for the agents that act on GitHub. With a `user`, a token that acts as anyone else is refused.
    /// Without one, the person confirms in the sign-in whom it acts as, as nobody else can tell.
    Github {
        login: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
    },
}

impl Keep {
    /// The sign-in that signs in to it.
    ///
    /// # Errors
    ///
    /// Returns an error for a harness that has no login to sign in to.
    pub fn sign_in(&self) -> Result<SandboxSignIn, Error> {
        match self {
            Self::Harness { harness, .. } => crate::harness::sandbox_sign_in(*harness)
                .ok_or_else(|| Error::Invalid(format!("{} has no login to sign in to", harness.display_name()))),
            Self::Github { login, user } => Ok(crate::github::sandbox_sign_in(user.is_none().then_some(login))),
        }
    }
}

/// What agentd kept from a sign-in, without its credential.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Kept {
    /// A harness's login.
    Harness(crate::harness::ImportedAuthentication),
    /// The login of an account agents act as.
    Account(crate::accounts::Login),
}

/// A sign-in that runs in a short-lived sandbox.
///
/// Once its program has exited successfully, [`Self::credential`] takes the credential from its
/// output and artifact.
#[derive(Clone, Debug)]
pub struct SandboxSignIn {
    /// The internal definition of the agent it runs in, whose image has its program.
    pub definition: &'static str,
    /// The program to start in a terminal Execution.
    pub execution: sandbox::execution::ExecutionSpec,
    /// The file that holds the credential once the sign-in has exited, for the host to read back.
    pub artifact: Option<sandbox::SandboxPath>,
    opens: OpensLink,
    credential: ReadCredential,
}

/// The most of what a sign-in shows that is kept to read its credential from. A program prints its
/// credential last, so its end is enough, and a sign-in left open while its terminal redraws costs
/// no more.
const MAX_SHOWN: usize = 1024 * 1024;

/// The last of what a terminal showed, at most a limit, from the start of a line. It may hold a
/// credential, so its memory is allocated once, never moved, and zeroed when dropped.
pub struct Shown {
    bytes: Zeroizing<Vec<u8>>,
    limit: usize,
}

impl Shown {
    /// Keeps at most `limit` bytes. With 0 it keeps nothing.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            bytes: Zeroizing::new(Vec::with_capacity(limit)),
            limit,
        }
    }

    /// Adds what the terminal showed next. Beyond the limit, it drops what came first until no
    /// more than half the limit is left, so it moves what it keeps only once in a while. What is
    /// kept starts at a line where it can, so neither a link nor a credential is cut short at its
    /// start.
    pub fn push(&mut self, more: &[u8]) {
        let kept = self.bytes.len();
        let total = kept + more.len();
        let excess = if total > self.limit { total - self.limit / 2 } else { 0 };
        if excess == 0 {
            // Within the capacity, so the bytes are never copied to memory that is freed unzeroed.
            self.bytes.extend_from_slice(more);
            return;
        }
        let at = |index: usize| {
            if index < kept {
                self.bytes[index]
            } else {
                more[index - kept]
            }
        };
        let start = (excess..total)
            .find(|&index| at(index) == b'\n')
            .map_or(excess, |newline| newline + 1);
        if start <= kept {
            self.bytes.drain(..start);
            self.bytes.extend_from_slice(more);
        } else {
            self.bytes.clear();
            self.bytes.extend_from_slice(&more[start - kept..]);
        }
    }

    /// What is kept.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Whether a link the sign-in printed, as a terminal `hyperlinked` one or not, is one of its own
/// sign-in pages.
pub type OpensLink = fn(&reqwest::Url, bool) -> bool;

/// Reads a finished sign-in's credential from its terminal output and its artifact.
type ReadCredential = fn(&[u8], Option<&[u8]>) -> Result<Zeroizing<String>, Error>;

impl SandboxSignIn {
    pub(crate) const fn new(
        definition: &'static str,
        execution: sandbox::execution::ExecutionSpec,
        artifact: Option<sandbox::SandboxPath>,
        opens: OpensLink,
        credential: ReadCredential,
    ) -> Self {
        Self {
            definition,
            execution,
            artifact,
            opens,
            credential,
        }
    }

    /// The credential the finished sign-in produced: from the contents of its [`Self::artifact`]
    /// when it has one, else from its terminal `output`, as [`Self::shown`] keeps it.
    ///
    /// # Errors
    ///
    /// Returns an error when the sign-in left no credential.
    pub fn credential(&self, output: &[u8], artifact: Option<&[u8]>) -> Result<Zeroizing<String>, Error> {
        let output = if self.artifact.is_some() { &[][..] } else { output };
        (self.credential)(output, artifact)
    }

    /// Where to keep what the sign-in shows, for [`Self::credential`]. A sign-in with an
    /// [`Self::artifact`] reads its credential from that, so nothing it shows is kept.
    #[must_use]
    pub fn shown(&self) -> Shown {
        Shown::new(if self.artifact.is_some() { 0 } else { MAX_SHOWN })
    }

    /// The sign-in pages that the sign-in's terminal `output` links to, for the host to open in a
    /// browser, as [`links`] finds them among those the sign-in names as its own.
    #[must_use]
    pub fn links(&self, output: &[u8]) -> Vec<reqwest::Url> {
        links(output, self.opens)
    }
}

/// The sign-in pages that a sign-in's terminal `output` links to, for the host to open in a browser.
///
/// Only the pages `opens` names as the sign-in's own count, so a sign-in cannot send the person's browser to another
/// site. What a page is asked for, in its query, is the sign-in's.
///
/// Call it again as output arrives: it returns every link so far, so the caller remembers which it has opened, and
/// leaves out a link until the output shows where it ends.
#[must_use]
pub fn links(output: &[u8], opens: OpensLink) -> Vec<reqwest::Url> {
    let (text, hyperlinks) = terminal_text(output);
    let mut candidates = Vec::<&str>::new();
    for (start, _) in text.windows(8).enumerate().filter(|(_, window)| *window == b"https://") {
        let rest = &text[start..];
        let Some(end) = rest.iter().position(|&byte| !url_byte(byte)) else {
            continue;
        };
        let link = std::str::from_utf8(&rest[..end])
            .unwrap_or_default()
            .trim_end_matches(['.', ',', ':', ';', '!', '?']);
        if !candidates.contains(&link) {
            candidates.push(link);
        }
    }
    // A terminal wraps a long link over lines, which cuts its text short. Its hyperlink, when the
    // program prints one, holds all of it, so a link that another one starts with is cut short.
    candidates
        .iter()
        .filter(|link| {
            !candidates
                .iter()
                .any(|other| other.len() > link.len() && other.starts_with(**link))
        })
        .filter_map(|link| {
            let url = reqwest::Url::parse(link).ok()?;
            let hyperlinked = hyperlinks.contains(&link.as_bytes());
            opens(&url, hyperlinked).then_some(url)
        })
        .collect()
}

/// The text of the artifact a sign-in of `service` leaves its credential in.
pub(crate) fn artifact_text(service: &str, artifact: Option<&[u8]>) -> Result<Zeroizing<String>, Error> {
    artifact
        .and_then(|artifact| std::str::from_utf8(artifact).ok())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| Zeroizing::new(text.to_owned()))
        .ok_or_else(|| Error::Invalid(format!("the {service} sign-in left no credential")))
}

fn url_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~:/?#@!$&*+,;=%".contains(&byte)
}

/// The text a terminal shows for `output`, without its escape sequences.
///
/// A colour change is dropped, so that it cannot split a word. Any other sequence becomes a
/// space, because it may stand for one, as a cursor movement does, or end a line before a redraw.
/// A hyperlink's target becomes text of its own, and is also returned on its own. A sequence that
/// `output` ends in the middle of is dropped with the rest, so that text still arriving never looks
/// finished.
fn terminal_text(output: &[u8]) -> (Vec<u8>, Vec<&[u8]>) {
    const ESCAPE: u8 = 0x1b;
    const BELL: u8 = 0x07;
    let mut text = Vec::with_capacity(output.len());
    let mut hyperlinks = Vec::new();
    let mut rest = output;
    while let Some((&byte, after)) = rest.split_first() {
        if byte != ESCAPE {
            text.push(byte);
            rest = after;
            continue;
        }
        match after.first() {
            Some(b'[') => {
                let Some(end) = after.iter().skip(1).position(|byte| (0x40..=0x7e).contains(byte)) else {
                    break;
                };
                if after[end + 1] != b'm' {
                    text.push(b' ');
                }
                rest = &after[end + 2..];
            }
            Some(&kind @ (b']' | b'P' | b'X' | b'^' | b'_')) => {
                let body = &after[1..];
                let Some(end) = body.iter().position(|&byte| byte == BELL || byte == ESCAPE) else {
                    break;
                };
                let terminator = if body[end] == BELL { 1 } else { 2 };
                if body.len() < end + terminator {
                    break;
                }
                text.push(b' ');
                if kind == b']'
                    && let Some(target) = hyperlink_target(&body[..end])
                {
                    text.extend_from_slice(target);
                    text.push(b' ');
                    hyperlinks.push(target);
                }
                rest = &body[end + terminator..];
            }
            Some(_) => {
                let Some(end) = after.iter().position(|byte| (0x30..=0x7e).contains(byte)) else {
                    break;
                };
                text.push(b' ');
                rest = &after[end + 1..];
            }
            None => break,
        }
    }
    (text, hyperlinks)
}

/// The target of an OSC 8 hyperlink sequence, `8;parameters;target`, unless it ends one.
fn hyperlink_target(sequence: &[u8]) -> Option<&[u8]> {
    let rest = sequence.strip_prefix(b"8;")?;
    let parameters = rest.iter().position(|&byte| byte == b';')?;
    Some(&rest[parameters + 1..]).filter(|target| !target.is_empty())
}

#[cfg(test)]
mod tests {
    use super::Shown;

    #[test]
    fn what_was_shown_keeps_its_last_lines_up_to_its_limit() {
        let mut shown = Shown::new(16);
        shown.push(b"first line\nsecond");
        shown.push(b" line\nthird\n");

        assert_eq!(shown.as_bytes(), b"third\n");
        shown.push(&[b'x'; 40]);
        assert_eq!(shown.as_bytes(), &[b'x'; 8]);

        let mut nothing = Shown::new(0);
        nothing.push(b"a token\n");
        assert_eq!(nothing.as_bytes(), b"");
    }
}
