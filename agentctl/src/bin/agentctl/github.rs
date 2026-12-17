//! `agentctl github`: the GitHub accounts agents use, through logins kept under names manifests
//! ask for.

use std::fmt::Write as _;

use agent::{
    Agent, Error,
    accounts::{self, AccountType},
    client::Issued,
    control_api::Client,
    github::{Account, Login, TokenKind},
    names,
};
use time::OffsetDateTime;
use zeroize::Zeroizing;

use crate::{CommandError, CommandResult, prompt};

/// How the token for a login is had.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Way {
    /// Signing in through the browser with the GitHub CLI, in a short-lived agent.
    Web,
    /// Creating a fine-grained token in GitHub's pre-filled form and pasting it.
    FineGrained,
    /// Signing in through the browser to a GitHub App, with its device flow, which agentd runs.
    App,
    /// Pasting a token the person has.
    Paste,
    /// Reading a token from standard input.
    Stdin,
}

/// The ways the picker offers, the first the default, with what each is for.
const PICKED: [(Way, &str); 3] = [
    (
        Way::Web,
        "Sign in through the browser as a GitHub user made for agents, such as a bot.\n     \
         Agents reach what that user has been given.",
    ),
    (
        Way::FineGrained,
        "Create a fine-grained token, limited to the repositories you select.",
    ),
    (
        Way::Paste,
        "Paste a token you have: fine-grained, classic, a GitHub App user's, or from `gh auth token`.",
    ),
];

/// Has agentd keep a GitHub login as `name`, with the token had the `way` given, or at a terminal
/// the way the person picks. [`Way::App`] signs in to the app with the client ID `client_id`. A
/// token of another GitHub user than `user` is refused. A person at a
/// terminal sees whom the token acts as and confirms before it is kept, unless `user` is given.
///
/// # Errors
///
/// Returns an error when the name or user is invalid, there is no terminal for a way that needs
/// one, no token is had, GitHub rejects it or it belongs to another user, the person declines, or
/// agentd cannot keep it.
pub(crate) async fn login(
    client: &Client,
    name: &str,
    way: Option<Way>,
    client_id: Option<&str>,
    user: Option<&str>,
) -> CommandResult<()> {
    let name = token_name(name)?;
    let user = user.map(user_login).transpose()?;
    let way = match way {
        Some(Way::Stdin) => Way::Stdin,
        _ if !prompt::interactive() => {
            return Err(Error::Invalid(
                "no terminal to sign in or paste the token at; pipe a token to \
                 `agentctl github login NAME --from-stdin`"
                    .into(),
            )
            .into());
        }
        Some(way) => way,
        None => pick(&name)?,
    };
    let token = match way {
        Way::Stdin => crate::read_token_from_stdin()?,
        Way::Web => return sign_in(client, &name, None, user.as_deref()).await,
        Way::App => {
            let client_id = client_id
                .map(str::trim)
                .filter(|client_id| !client_id.is_empty())
                .ok_or_else(|| Error::Invalid("--app needs the app's client ID in --client-id".into()))?;
            return sign_in(client, &name, Some(client_id), user.as_deref()).await;
        }
        Way::FineGrained => {
            let owner = ask_owner()?;
            paste_from_form(&owner, &name).await?
        }
        Way::Paste => prompt::secret(&format!("Paste the GitHub token for {name} (it is not shown)"))?,
    };
    keep(client, &name, &token, way, user.as_deref()).await
}

/// Checks `token` with GitHub and has agentd keep it as `name`, once it acts as `user`, or, at a
/// terminal, once the person confirms whom it acts as.
pub(crate) async fn keep(client: &Client, name: &str, token: &str, way: Way, user: Option<&str>) -> CommandResult<()> {
    eprintln!("Checking the token with GitHub...");
    // Ctrl-C would otherwise end agentctl before it says what becomes of the token.
    let checked = tokio::select! {
        checked = agent::github::check(token, name) => checked?,
        _ = tokio::signal::ctrl_c() => return Err(Error::Invalid("cancelled".into()).into()),
    };
    let acts_as = &checked.account.identity.login;
    if let Some(user) = user
        && !acts_as.eq_ignore_ascii_case(user)
    {
        return Err(CommandError::Message(format!(
            "the token acts as {acts_as}, not {user}, so it was not kept"
        )));
    }
    eprint!("{}", checked.summary(OffsetDateTime::now_utc()));
    if user.is_none()
        && way != Way::Stdin
        && !prompt::confirm_lines(&[&format!("Keep it as the login {name}, for agents to act as {acts_as}?")])?
    {
        return Err(CommandError::Message("the token was not kept".into()));
    }
    let accounts::Login::Github(login) = client.account_login(AccountType::Github, name, token).await?;
    println!("{}", stored_line(&login));
    println!("{}", manifest_line(&login.account.name));
    Ok(())
}

/// What became of a browser sign-in's token that was not kept, unless GitHub surely `issued` none:
/// it is stored nowhere, but works on GitHub until it is revoked. Unless GitHub surely issued one,
/// it says that one may exist. A sign-in to an `app` is revoked with the app's authorization, the
/// GitHub CLI's otherwise.
fn unkept_sign_in(issued: Issued, app: bool) -> Option<String> {
    let what = match issued {
        Issued::No => return None,
        Issued::Yes => "The token from the browser sign-in is stored nowhere, but works on GitHub",
        Issued::Maybe => {
            "GitHub may have issued a token for the browser sign-in. It is stored nowhere, but would work on GitHub"
        }
    };
    let revoke = if app {
        format!(
            "revokes the app at {}, which also revokes that account's other tokens from the app",
            TokenKind::AppUser.revoke_page()
        )
    } else {
        format!(
            "revokes the GitHub CLI at {}, which also signs out that account's other `gh` logins",
            agent::github::SIGN_IN_REVOKE_PAGE
        )
    };
    Some(format!("{what} until the account that approved it {revoke}"))
}

/// The way the person picks at the terminal to get the token for `name`.
fn pick(name: &str) -> Result<Way, Error> {
    let choices = PICKED.map(|(_, text)| text);
    let index = prompt::choose(
        &[&format!("How should agents get into GitHub with the login {name}?")],
        &choices,
        0,
    )?;
    Ok(PICKED[index].0)
}

/// `value` as a GitHub user's login. It is not repeated when refused, as it may be a token.
fn user_login(value: &str) -> Result<String, Error> {
    if agent::github::valid_owner(value) {
        Ok(value.to_owned())
    } else {
        Err(Error::Invalid(
            "--user takes a GitHub user's login: letters, digits and inner hyphens".into(),
        ))
    }
}

/// Signs in through the browser, as `user` when given, and has agentd keep the token as the login
/// `name`. Without a `user`, the person confirms in the sign-in whom the token acts as. With an
/// `app`'s client ID, agentd signs in to that app with its device flow. Without one, the GitHub
/// CLI signs in in a short-lived agent.
async fn sign_in(client: &Client, name: &str, app: Option<&str>, user: Option<&str>) -> CommandResult<()> {
    let who = user.map_or_else(
        || "the GitHub user agents should act as, such as a bot".to_owned(),
        str::to_owned,
    );
    eprintln!(
        "\nApprove the sign-in as {who}. GitHub approves it as whoever the browser is signed in as, \
         so if that is you, sign out first or open the link in a private window.\n"
    );
    let signed_in = if let Some(client_id) = app {
        crate::sandbox_sign_in::device_sign_in(client, name, user, client_id).await?
    } else {
        let keep = agent::sign_in::Keep::Github {
            login: name.to_owned(),
            user: user.map(str::to_owned),
        };
        crate::sandbox_sign_in::sign_in(client, "GitHub", keep).await?
    };
    match signed_in {
        Ok(agent::sign_in::Kept::Account(accounts::Login::Github(login))) => {
            // A sign-in to an app showed the token's details before asking to keep it. Others, and one given a
            // `user`, which asks nothing, have not shown them yet.
            if app.is_none() || user.is_some() {
                eprint!("{}", login.summary(OffsetDateTime::now_utc()));
            }
            println!("{}", stored_line(&login));
            println!("{}", manifest_line(&login.account.name));
            Ok(())
        }
        Ok(agent::sign_in::Kept::Harness(_)) => Err(Error::Invalid(
            "agentd kept something other than a GitHub login; is agentctl the same build as agentd?".into(),
        )
        .into()),
        // GitHub may have issued a token that nobody holds.
        Err(failure) => Err(CommandError::Message(
            match unkept_sign_in(failure.issued, app.is_some()) {
                Some(unkept) => format!("{}. {unkept}", failure.error),
                None => failure.error.to_string(),
            },
        )),
    }
}

fn stored_line(login: &Login) -> String {
    format!(
        "Agents asking for the login {} now use GitHub as {}.",
        login.account.name, login.account.identity.login
    )
}

/// What a manifest names to use the login kept as `name`.
fn manifest_line(name: &str) -> String {
    format!("Agents use it with `accounts: [{{type: github, login: {name}}}]` in their manifest.")
}

/// The user or organization the person names as the owner of the repositories the token reaches.
fn ask_owner() -> Result<String, Error> {
    let mut answer = prompt::ask(
        &[
            "Which GitHub user or organization's repositories will the token reach?",
            "Owner",
        ],
        None,
    )?;
    loop {
        // Never repeated: the answer may be a token pasted in the wrong place.
        if agent::github::valid_owner(&answer) {
            return Ok(answer.to_ascii_lowercase());
        }
        if !answer.is_empty() {
            eprintln!("That is not a GitHub user or organization name: letters, digits and inner hyphens.");
        }
        answer = prompt::ask(&["Owner"], None)?;
    }
}

/// Shows the steps to create a fine-grained token for `owner`, opens GitHub's pre-filled form,
/// and reads the token the person pastes.
async fn paste_from_form(owner: &str, name: &str) -> Result<Zeroizing<String>, Error> {
    let host = whoami::hostname().unwrap_or_else(|_| "this host".into());
    // The token's name on GitHub is short, so it takes the host's first label; the description has all of it.
    let short_host = host.split('.').next().unwrap_or(&host);
    let url = agent::github::token_form_url(
        owner,
        &format!("agentctl {name} on {short_host}"),
        &format!("Agents asking for {name} on {host}, kept by agentctl"),
    );
    eprint!(
        "\nCreate a fine-grained GitHub token for {owner}:\n\n  \
         1. Sign in to github.com as the account the agents should act as, such as a bot account.\n  \
         2. In the form below, the name, owner, a {days}-day lifetime and the permissions are filled in.\n  \
         3. Under Repository access, choose \"Only select repositories\" and pick the repositories the agents need.\n     \
         The form cannot be given the repositories.\n  \
         4. Generate the token, copy it and paste it here.\n\n  {url}\n",
        days = agent::github::TOKEN_LIFETIME_DAYS,
    );
    if crate::launch::launch_blocked(|name| std::env::var_os(name)).is_none()
        && let Err(error) = crate::launch::open_url(&url).await
    {
        eprintln!("Could not open the browser ({error}); open the address above instead.");
    }
    prompt::secret(&format!("Paste the GitHub token for {name} (it is not shown)"))
}

/// Lists the kept logins: name, account, kind and expiry, then the logins agents ask for that
/// are not kept.
///
/// # Errors
///
/// Returns an error when agentd cannot be reached.
pub(crate) async fn list(client: &Client) -> CommandResult<()> {
    let kept = github_accounts(client.accounts().await?);
    let agents = client.list_agents(true).await?;
    print!("{}{}", table(&kept, OffsetDateTime::now_utc()), unkept(&kept, &agents));
    Ok(())
}

/// The GitHub accounts among `accounts`.
fn github_accounts(accounts: Vec<accounts::Account>) -> Vec<Account> {
    accounts
        .into_iter()
        .map(|account| match account {
            accounts::Account::Github(account) => account,
        })
        .collect()
}

/// The names `agents` ask for that no token in `kept` has, each with the agents asking, which run
/// without GitHub access until it is kept.
fn unkept(kept: &[Account], agents: &[Agent]) -> String {
    let mut wanted = std::collections::BTreeMap::<String, Vec<&str>>::new();
    for agent in agents {
        if let Some(name) = agent.spec.account(AccountType::Github).map(str::to_ascii_lowercase)
            && !kept.iter().any(|account| account.name == name)
        {
            wanted.entry(name).or_default().push(&agent.metadata.name);
        }
    }
    let mut text = String::new();
    for (name, agents) in wanted {
        let _ = writeln!(
            text,
            "\nNo login named {name} is kept, so the agents asking for it run without GitHub access: {}. \
             Keep one with `agentctl github login {name}`.",
            agents.join(", ")
        );
    }
    text
}

/// Forgets the login named `name`, and says where to revoke its token on GitHub.
///
/// # Errors
///
/// Returns an error when agentd cannot be reached or cannot update its database.
pub(crate) async fn logout(client: &Client, name: &str) -> CommandResult<()> {
    let name = &token_name(name)?;
    match client.account_logout(AccountType::Github, name).await? {
        Some(accounts::Account::Github(account)) => print!("{}", forgotten(&account)),
        None => println!("No GitHub login named {name} is kept; nothing changed."),
    }
    Ok(())
}

/// `value` as a token's name, lowercased. Clap would repeat a rejected value, which may be a
/// token pasted in the wrong place, so names are checked here instead.
fn token_name(value: &str) -> Result<String, Error> {
    if names::valid(value) {
        Ok(value.to_ascii_lowercase())
    } else {
        Err(Error::Invalid(names::RULE.into()))
    }
}

fn table(accounts: &[Account], now: OffsetDateTime) -> String {
    if accounts.is_empty() {
        return "No GitHub logins are kept. Keep one with `agentctl github login NAME`.\n".into();
    }
    let rows: Vec<[String; 4]> = accounts
        .iter()
        .map(|account| {
            [
                account.name.clone(),
                account.identity.login.clone(),
                account.kind.label().to_owned(),
                account.expiry(now),
            ]
        })
        .collect();
    let width = |column: usize, title: &str| {
        rows.iter()
            .map(|row| row[column].len())
            .chain([title.len()])
            .max()
            .unwrap_or_default()
    };
    let (name, account, kind) = (width(0, "LOGIN"), width(1, "ACCOUNT"), width(2, "KIND"));
    let mut text = format!(
        "{:<name$}  {:<account$}  {:<kind$}  EXPIRES\n",
        "LOGIN", "ACCOUNT", "KIND"
    );
    for [n, a, k, e] in &rows {
        let _ = writeln!(text, "{n:<name$}  {a:<account$}  {k:<kind$}  {e}");
    }
    text
}

fn forgotten(account: &Account) -> String {
    format!(
        "Forgot the GitHub login {name}; agents asking for it lose GitHub access at once, and nothing else.\n\
         Its token works on GitHub until it expires or is revoked: sign in as {login} at {page}\n",
        name = account.name,
        login = account.identity.login,
        page = account.kind.revoke_page()
    )
}

#[cfg(test)]
mod tests {
    use agent::github::Identity;

    use super::*;

    /// 2027-01-13 10:00 UTC.
    fn january() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_799_834_400).expect("timestamp")
    }

    fn token(name: &str, kind: TokenKind, expires_at: Option<OffsetDateTime>) -> Account {
        Account {
            name: name.into(),
            identity: Identity {
                login: format!("{name}-bot"),
                name: format!("{name} bot"),
                email: format!("1+{name}-bot@users.noreply.github.com"),
            },
            kind,
            expires_at,
        }
    }

    #[test]
    fn the_browser_sign_in_is_the_default_and_an_unkept_token_from_it_is_explained() {
        assert_eq!(PICKED[0].0, Way::Web);
        let unkept = |issued, app| unkept_sign_in(issued, app).expect("a token may exist");
        for issued in [Issued::Maybe, Issued::Yes] {
            assert!(
                unkept(issued, false).contains("https://github.com/settings/applications"),
                "{issued:?}"
            );
            let app = unkept(issued, true);
            assert!(app.contains("https://github.com/settings/apps/authorizations"), "{app}");
            assert!(app.contains("other tokens from the app"), "{app}");
        }
        assert!(unkept(Issued::Maybe, false).starts_with("GitHub may have issued a token"));
        assert!(unkept(Issued::Yes, false).starts_with("The token from the browser sign-in is stored nowhere"));
        // A device sign-in that GitHub refused, such as with Device Flow turned off, has nothing to revoke.
        assert_eq!(unkept_sign_in(Issued::No, true), None);
    }

    #[test]
    fn a_user_is_a_github_login_and_is_not_repeated_when_refused() {
        assert_eq!(user_login("altinn-bot").expect("login"), "altinn-bot");
        let message = user_login("ghp_FAKE_canary").expect_err("not a login").to_string();
        assert!(!message.contains("FAKE_canary"), "{message}");
    }

    #[test]
    fn the_manifest_line_names_the_account() {
        assert_eq!(
            manifest_line("digdir-agent"),
            "Agents use it with `accounts: [{type: github, login: digdir-agent}]` in their manifest."
        );
    }

    fn agent_asking_for(name: &str, account: Option<&str>) -> Agent {
        let accounts = account.map_or_else(String::new, |account| {
            format!("  accounts: [{{type: github, login: {account}}}]\n")
        });
        let manifest = format!(
            "apiVersion: agents.platform/v1alpha1
kind: Agent
metadata:
  name: {name}
spec:
  sandbox:
    image:
      type: reference
      reference: example.com/agent:latest
    platform:
      os: linux
    resources:
      cpu: \"1\"
      memory: \"1Gi\"
      rootFilesystem:
        capacity: \"8Gi\"
        mode: layered
  harnesses: [{{type: pi}}]
{accounts}"
        );
        agent::manifest::decode(manifest.as_bytes()).expect("manifest")
    }

    #[test]
    fn the_list_names_each_token_agents_ask_for_that_is_not_kept() {
        let agents = [
            agent_asking_for("web", Some("Case-Web")),
            agent_asking_for("api", Some("case-web")),
            agent_asking_for("docs", Some("digdir")),
            agent_asking_for("plain", None),
        ];
        let kept = [token("digdir", TokenKind::FineGrained, None)];
        assert_eq!(
            unkept(&kept, &agents),
            "\nNo login named case-web is kept, so the agents asking for it run without GitHub access: web, api. \
             Keep one with `agentctl github login case-web`.\n"
        );
        assert_eq!(unkept(&kept, &agents[2..]), "");
    }

    #[test]
    fn the_list_has_name_account_kind_and_expiry() {
        let tokens = [
            token("digdir", TokenKind::FineGrained, Some(january())),
            token("altinn", TokenKind::Classic, None),
        ];
        let text = table(&tokens, january());
        assert_eq!(
            text,
            "\
LOGIN   ACCOUNT     KIND          EXPIRES
digdir  digdir-bot  fine-grained  2027-01-13 10:00 UTC (expired)
altinn  altinn-bot  classic       none stated
"
        );
        assert!(table(&[], january()).starts_with("No GitHub logins are kept."));
    }

    #[test]
    fn logging_out_says_it_is_immediate_and_where_to_revoke_the_token() {
        let text = forgotten(&token("digdir", TokenKind::FineGrained, None));
        assert_eq!(
            text,
            "Forgot the GitHub login digdir; agents asking for it lose GitHub access at once, and nothing else.\n\
             Its token works on GitHub until it expires or is revoked: sign in as digdir-bot at https://github.com/settings/personal-access-tokens\n"
        );
        assert!(forgotten(&token("digdir", TokenKind::Classic, None)).contains("https://github.com/settings/tokens\n"));
    }

    #[tokio::test(flavor = "local")]
    async fn a_token_given_as_the_name_is_refused_without_being_repeated() {
        let client = Client::for_path("/nonexistent/agentctl.sock".into());
        for result in [
            login(&client, "ghp_FAKE_canary", Some(Way::Stdin), None, None).await,
            logout(&client, "ghp_FAKE_canary").await,
        ] {
            let Err(error) = result else {
                panic!("not a name");
            };
            let message = error.to_string();
            assert!(
                message.contains("the name must be letters, digits and inner hyphens"),
                "{message}"
            );
            assert!(!message.contains("FAKE_canary"), "{message}");
        }
        assert_eq!(token_name("Altinn-Studio").expect("name"), "altinn-studio");
    }

    #[tokio::test(flavor = "local")]
    async fn without_a_terminal_a_login_needs_the_token_on_standard_input() {
        assert!(!prompt::interactive(), "tests run without a terminal");
        let client = Client::for_path("/nonexistent/agentctl.sock".into());
        for way in [
            None,
            Some(Way::Web),
            Some(Way::FineGrained),
            Some(Way::App),
            Some(Way::Paste),
        ] {
            let Err(crate::CommandError::Agent(Error::Invalid(message))) =
                login(&client, "digdir", way, Some("Iv23liFAKE"), None).await
            else {
                panic!("refused before reaching agentd");
            };
            assert!(message.contains("--from-stdin"), "{message}");
        }
    }
}
