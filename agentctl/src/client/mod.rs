//! What a client of agentd does with the streams it opens, whatever it shows them in.
//!
//! The CLI, the TUI and the GUI each show a terminal, progress and links their own way, so they pass that in. What
//! to do when a stream ends, and the steps a sign-in takes, are the same for all of them, so they behave alike.

mod attach;
mod sign_in;

pub use attach::{AttachFrontend, attach_session};
pub use sign_in::{Issued, SignInFailure, SignInFrontend, device_sign_in, sign_in};

/// Why a program's stream failed that agentd ended as only a sign-in's ends.
pub const AS_A_SIGN_IN: &str = "agentd ended the program as a sign-in";

/// Why waiting for the agent `name` to become Ready timed out, with `ready`, its Ready condition, when it has one.
#[must_use]
pub fn ready_timeout(name: &str, ready: Option<&crate::Condition>) -> String {
    let Some(ready) = ready else {
        return format!("timed out waiting for agent {name:?} to become Ready; no Ready condition was reported");
    };
    format!(
        "timed out waiting for agent {name:?} to become Ready: {}",
        ready.summary()
    )
}

#[cfg(test)]
mod tests {
    use super::ready_timeout;

    #[test]
    fn a_ready_timeout_reports_the_last_ready_diagnostic() {
        let condition = crate::Condition {
            kind: "Ready".into(),
            status: crate::ConditionStatus::False,
            reason: "SecretMissing".into(),
            message: ".env does not define required variable \"GITHUB_TOKEN\"".into(),
            last_transition_time: None,
        };

        let message = ready_timeout("worker", Some(&condition));
        assert!(
            message.contains("\"worker\"") && message.contains("SecretMissing") && message.contains(&condition.message),
            "{message}"
        );
    }
}
