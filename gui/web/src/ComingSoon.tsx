import { Card, Heading, Paragraph, Tag } from "@digdir/designsystemet-react";
import type { ReactNode } from "react";

/// A screen that is planned but not built yet: what it will do, and how to do the same with `agentctl` until then.
function ComingSoon(props: { title: string; children: ReactNode; commands: [command: string, what: string][] }) {
  return (
    <div className="stack narrow">
      <div className="row">
        <Heading level={1} data-size="lg">
          {props.title}
        </Heading>
        <Tag data-color="neutral">Coming soon</Tag>
      </div>
      <Paragraph className="lede">{props.children}</Paragraph>
      <Card data-variant="tinted">
        <Heading level={2} data-size="xs">
          Until then, in a terminal
        </Heading>
        <dl className="commands">
          {props.commands.map(([command, what]) => (
            <div key={command}>
              <dt className="mono">{command}</dt>
              <dd className="muted small">{what}</dd>
            </div>
          ))}
        </dl>
      </Card>
    </div>
  );
}

export function GetStartedSoon() {
  return (
    <ComingSoon
      title="Get started"
      commands={[
        ["agentctl claude login", "Signs in to Claude Code for your agents."],
        ["agentctl new DIRECTORY", "Makes an agent for a repository with the agent builder."],
      ]}
    >
      Here agentctl will check that this computer can run sandboxes and say how to fix what stops it, download what
      agents need while you sign in, and help you add your first agent.
    </ComingSoon>
  );
}

export function LoginsSoon() {
  return (
    <ComingSoon
      title="Logins and secrets"
      commands={[
        ["agentctl claude login", "Signs in to Claude Code."],
        ["agentctl codex login", "Signs in to Codex."],
        ["agentctl github login", "Keeps a GitHub account for agents that push and open pull requests."],
        ["agentctl secret set NAME --hosts HOST", "Keeps an API key or token, sent only to the hosts you list."],
      ]}
    >
      Here you’ll sign in to Claude Code and Codex, add GitHub accounts and keep secrets, see which agents use each,
      and keep what an agent asks for that’s missing.
    </ComingSoon>
  );
}

export function AddAgentSoon() {
  return (
    <ComingSoon
      title="Add agent"
      commands={[
        ["agentctl new DIRECTORY", "Makes an agent for a repository with the agent builder."],
        ["agentctl apply", "Adds the agent defined in the current folder’s agent.yaml."],
      ]}
    >
      Here you’ll add an agent from a repository on this computer, from a team’s agent on GitHub, or as a new one made
      with the agent builder, and choose its size, logins, secrets and shared folders on one page. Changing an agent’s
      settings, and fixing one that needs attention, come with it.
    </ComingSoon>
  );
}
