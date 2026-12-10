import { Alert, Button, Heading, Paragraph } from "@digdir/designsystemet-react";
import { ExternalLinkIcon } from "@navikt/aksel-icons";
import { useState } from "react";

import { api } from "./api";
import type { Shell } from "./App";
import type { AgentView } from "./generated/AgentView";
import { describe, type Ended } from "./ended";
import { SessionTerminal } from "./Terminal";

/// A session in the page's own terminal. Leaving detaches, and the session keeps running.
export function Session(props: { agent: AgentView | null; agentName: string; session: string; shell: Shell }) {
  const { agent, agentName, session, shell } = props;
  const [attempt, setAttempt] = useState(0);
  const [ended, setEnded] = useState<Ended | null>(null);
  const harness = agent?.sessions.find((found) => found.name === session)?.harness;
  const again = () => {
    setEnded(null);
    setAttempt((count) => count + 1);
  };
  return (
    <div className="stack session">
      <div className="page-head">
        <div>
          <Heading level={1} data-size="md">
            {session}
          </Heading>
          <Paragraph className="muted small">
            Session on {agentName}
            {harness === undefined ? null : ` · ${harness}`}
          </Paragraph>
        </div>
        <div className="row">
          <Button
            data-size="sm"
            variant="secondary"
            onClick={() =>
              api.openInTerminal(agentName, session).then(
                () => shell.notify({ text: `A Terminal window opened, attached to ${session}. This one stays open too.` }),
                (error: unknown) => shell.notify({ text: String(error instanceof Error ? error.message : error), failed: true }),
              )
            }
          >
            <ExternalLinkIcon aria-hidden /> Open in Terminal
          </Button>
          <Button data-size="sm" onClick={() => shell.go({ name: "agents" })}>
            Leave session
          </Button>
        </div>
      </div>
      {ended === null ? null : (
        <Alert data-color={"error" in ended ? "danger" : "info"}>
          <Paragraph>{describe(ended)}</Paragraph>
          <div className="row">
            <Button data-size="sm" variant="secondary" onClick={again}>
              Open again
            </Button>
          </div>
        </Alert>
      )}
      <SessionTerminal agent={agentName} session={session} attempt={attempt} onEnded={setEnded} />
      <Paragraph className="muted small">
        Leaving keeps the session running in the agent. Open it again from Agents, here or in your own terminal.
      </Paragraph>
    </div>
  );
}
