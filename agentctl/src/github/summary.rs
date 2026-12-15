//! What a person is shown about a GitHub token before it is kept, by agentctl or by a sign-in agentd runs.

use std::fmt::Write as _;

use time::OffsetDateTime;

use super::{Account, EXPIRY_WARNING, Login};

/// How close to its expiry a token's expiry is shown with its time of day. A GitHub App's token lives 8 hours, so its
/// date alone says little.
const SHOWN_WITH_TIME: time::Duration = time::Duration::DAY;

impl Login {
    /// What to warn of about the token: that it expires within [`EXPIRY_WARNING`], counted in hours within a day,
    /// reaches every repository of its account, or lacks recommended scopes.
    #[must_use]
    pub fn warnings(&self, now: OffsetDateTime) -> Vec<String> {
        let account = &self.account;
        let mut warnings = Vec::new();
        if let Some(expires_at) = account
            .expires_at
            .filter(|expires_at| *expires_at <= now + EXPIRY_WARNING)
        {
            let left = expires_at - now;
            warnings.push(if left > SHOWN_WITH_TIME {
                format!("the token expires on {}, within a week", expires_at.date())
            } else if left > time::Duration::HOUR {
                // Rounded up, so a token GitHub just issued for 8 hours says 8, not 7, and never as few as 1.
                let hours = (left - time::Duration::NANOSECOND).whole_hours() + 1;
                format!("the token expires in {hours} hours, and nothing here refreshes it")
            } else {
                "the token expires within an hour, and nothing here refreshes it".into()
            });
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
    /// The token's expiry date, with its time in UTC within a day of `now`, and marked when it has passed. GitHub
    /// states none for tokens without one.
    #[must_use]
    pub fn expiry(&self, now: OffsetDateTime) -> String {
        let Some(expires_at) = self.expires_at else {
            return "none stated".into();
        };
        let expires_at = expires_at.to_offset(time::UtcOffset::UTC);
        let mut text = expires_at.date().to_string();
        if (expires_at - now).abs() <= SHOWN_WITH_TIME {
            let _ = write!(text, " {:02}:{:02} UTC", expires_at.hour(), expires_at.minute());
        }
        if self.expired(now) {
            text.push_str(" (expired)");
        }
        text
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

        let app = checked(TokenKind::AppUser, Some(january()), &[]);
        assert_eq!(
            app.warnings(january() - time::Duration::minutes(479))[0],
            "the token expires in 8 hours, and nothing here refreshes it"
        );
        assert_eq!(
            app.warnings(january() - time::Duration::HOUR - time::Duration::MILLISECOND)[0],
            "the token expires in 2 hours, and nothing here refreshes it"
        );
        assert_eq!(
            app.warnings(january() - time::Duration::HOUR * 8)[0],
            "the token expires in 8 hours, and nothing here refreshes it"
        );
        assert_eq!(
            app.warnings(january() - time::Duration::minutes(30))[0],
            "the token expires within an hour, and nothing here refreshes it"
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

    #[test]
    fn the_expiry_shows_its_time_within_a_day() {
        let account = checked(TokenKind::AppUser, Some(january()), &[]).account;
        assert_eq!(account.expiry(january() - time::Duration::days(2)), "2027-01-13");
        assert_eq!(
            account.expiry(january() - time::Duration::HOUR * 8),
            "2027-01-13 10:00 UTC"
        );
        assert_eq!(
            account.expiry(january() + time::Duration::HOUR),
            "2027-01-13 10:00 UTC (expired)"
        );
        assert_eq!(
            account.expiry(january() + time::Duration::days(3)),
            "2027-01-13 (expired)"
        );
    }
}
