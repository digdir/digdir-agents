//! What a person is shown about a GitHub token before it is kept, by agentctl or by a sign-in agentd runs.

use std::fmt::Write as _;

use time::OffsetDateTime;

use super::{Account, EXPIRY_WARNING, Login};

impl Login {
    /// What to warn of about the token: that it expires within [`EXPIRY_WARNING`], reaches every repository of its
    /// account, or lacks recommended scopes.
    #[must_use]
    pub fn warnings(&self, now: OffsetDateTime) -> Vec<String> {
        let account = &self.account;
        let mut warnings = Vec::new();
        if let Some(expires_at) = account
            .expires_at
            .filter(|expires_at| *expires_at <= now + EXPIRY_WARNING)
        {
            warnings.push(format!("the token expires on {}, within a week", expires_at.date()));
        }
        warnings.extend(account.kind.reach_warning(&account.identity.login));
        if !self.missing_scopes.is_empty() {
            warnings.push(format!(
                "the token lacks {}, so some `gh` and Git commands will fail",
                self.missing_scopes.join(", ")
            ));
        }
        warnings
    }

    /// What GitHub said about the token: its name, whom it acts as, its kind and expiry, then its
    /// [`Self::warnings`], each on a line of its own.
    #[must_use]
    pub fn summary(&self, now: OffsetDateTime) -> String {
        let account = &self.account;
        let identity = &account.identity;
        let mut text = format!(
            "\n  Login:    {}\n  Acts as:  {} ({} <{}>)\n  Kind:     {}\n  Expires:  {}\n",
            account.name,
            identity.login,
            identity.name,
            identity.email,
            account.kind.label(),
            account.expiry(now)
        );
        for warning in self.warnings(now) {
            let _ = writeln!(text, "  Warning:  {warning}");
        }
        text
    }
}

impl Account {
    /// The token's expiry date, marked when it has passed. GitHub states none for tokens without one.
    #[must_use]
    pub fn expiry(&self, now: OffsetDateTime) -> String {
        match self.expires_at {
            None => "none stated".into(),
            Some(expires_at) if self.expired(now) => format!("{} (expired)", expires_at.date()),
            Some(expires_at) => expires_at.date().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use crate::github::{Identity, TokenKind};

    /// 2027-01-13 10:00 UTC.
    fn january() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_799_834_400).expect("timestamp")
    }

    fn checked(kind: TokenKind, expires_at: Option<OffsetDateTime>, missing: &[&str]) -> Login {
        Login {
            account: Account {
                name: "digdir".into(),
                identity: Identity {
                    login: "digdir-bot".into(),
                    name: "digdir bot".into(),
                    email: "1+digdir-bot@users.noreply.github.com".into(),
                },
                kind,
                expires_at,
            },
            missing_scopes: missing.iter().map(|scope| (*scope).to_owned()).collect(),
        }
    }

    #[test]
    fn the_summary_names_the_account_and_lists_the_warnings() {
        let narrow = checked(TokenKind::FineGrained, Some(january()), &[]);
        assert_eq!(
            narrow.summary(january() - time::Duration::days(30)),
            "\n  Login:    digdir\n  Acts as:  digdir-bot (digdir bot <1+digdir-bot@users.noreply.github.com>)\n  Kind:     fine-grained\n  Expires:  2027-01-13\n"
        );
        let text = checked(TokenKind::Classic, None, &["workflow"]).summary(january());
        assert!(text.contains("  Expires:  none stated\n"), "{text}");
        assert!(
            text.ends_with(
                "  Warning:  this classic token reaches every repository digdir-bot can\n\
                 \x20 Warning:  the token lacks workflow, so some `gh` and Git commands will fail\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn each_warning_is_raised_by_its_own_condition() {
        let fine = checked(TokenKind::FineGrained, Some(january()), &[]);
        assert_eq!(fine.warnings(january() - time::Duration::days(8)), Vec::<String>::new());
        assert_eq!(
            fine.warnings(january() - time::Duration::days(6)),
            ["the token expires on 2027-01-13, within a week"]
        );

        let classic = checked(TokenKind::Classic, None, &["read:org"]);
        assert_eq!(
            classic.warnings(january()),
            [
                "this classic token reaches every repository digdir-bot can",
                "the token lacks read:org, so some `gh` and Git commands will fail",
            ]
        );
    }
}
