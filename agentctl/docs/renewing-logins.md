# Renewing logins and secrets

The logins and secrets agents use are stored on this machine under a name, and some of them expire. To renew one,
store it again under the same name. agentctl reads the stored value on every use, so agents that ask for the name use
the new one at once: you do not apply or restart them.

| What expired | Find its name with | Renew it with |
| --- | --- | --- |
| A GitHub login | `agentctl github list` | `agentctl github login NAME` |
| A Claude login | `agentctl claude list` | `agentctl claude login NAME` |
| A Codex login | `agentctl codex list` | `agentctl codex login NAME` |
| A stored secret | `agentctl secret list` | `agentctl secret set NAME` |

## A GitHub login

Only `agentctl github list` shows an expiry. It marks a login whose token has expired:

```text
LOGIN    ACCOUNT     KIND          EXPIRES
default  digdir-bot  fine-grained  2027-01-13 (expired)
```

agentctl renews no GitHub token itself, whatever its kind. Log in again under the name in the `LOGIN` column:

```sh
agentctl github login default
```

At a terminal it asks how to get the token, as it did the first time. To give it a token you already have, such as
one you regenerated on GitHub, pipe it in, and name the account so that agentctl keeps the token only if it acts as
that account:

```sh
gh auth token | agentctl github login default --from-stdin --user digdir-bot
```

On Windows, `Get-Clipboard | agentctl github login default --from-stdin --user digdir-bot` takes it from the
clipboard.

agentctl refuses a token that has already expired, and warns when the one it keeps expires within a week.

## A Claude or Codex login

A Claude login is a token that Claude Code makes valid for one year, and agentctl cannot renew it. `agentd` renews a
Codex login by itself for as long as OpenAI lets it. Neither `list` shows an expiry, so the sign is a harness that
stops answering in every agent that uses the login.

Log in again under the same name. Without a name, both commands use `default`:

```sh
agentctl claude login
agentctl codex login work
```

## A stored secret

agentctl does not know when a secret's value expires, such as an API key with an end date. `agentctl secret list`
shows the day each was last set. Set it again to replace its value. It keeps its hosts:

```sh
agentctl secret set aivar-api-key
```

## An agent that still reads an environment file

A token in an agent's `.env` is not renewed this way. `agentctl describe agent/NAME` shows whether the agent still
reads the file. [Moving off the environment file](moving-off-the-environment-file.md) says how to store its values
under a name instead.
