import { Alert, Button, Card, Dialog, Heading, Paragraph, Select, Spinner, Tag, Textfield } from "@digdir/designsystemet-react";
import {
  ChevronDownIcon,
  ChevronRightIcon,
  CodeIcon,
  GlobeIcon,
  MonitorIcon,
  PlayIcon,
  PlusIcon,
  TerminalIcon,
} from "@navikt/aksel-icons";
import { type ReactNode, useEffect, useState } from "react";

import { ApiError, api, type Log, type Opening } from "./api";
import type { Shell } from "./App";
import { plural, size } from "./format";
import type { AgentView } from "./generated/AgentView";
import type { HostDisk } from "./generated/HostDisk";
import type { SessionView } from "./generated/SessionView";
import type { State } from "./generated/State";
import type { ViewKind } from "./generated/ViewKind";
import { Menu } from "./Menu";

const VIEW_LABEL: Record<ViewKind, string> = { desktop: "Desktop", vsCode: "VS Code", zed: "Zed", terminal: "Terminal" };
const VIEW_ICON: Record<ViewKind, ReactNode> = {
  desktop: <MonitorIcon aria-hidden />,
  vsCode: <CodeIcon aria-hidden />,
  zed: <CodeIcon aria-hidden />,
  terminal: <TerminalIcon aria-hidden />,
};

/// A dialog the Agents screen shows over itself.
type Asking =
  | { kind: "delete"; agent: string }
  | { kind: "delete-session"; agent: string; session: string }
  | { kind: "new-session"; agent: AgentView }
  | { kind: "log"; agent: string }
  | { kind: "start-anyway"; agent: string; disk: HostDisk | null }
  | { kind: "ssh"; agent: string; view: ViewKind };

/// The phases in which an agent is changing, which show progress.
const BUSY = new Set(["starting", "restarting", "stopping", "terminating", "provisioning"]);

export function Agents(props: {
  state: Extract<State, { state: "current" }>;
  shell: Shell;
  /// What the tray opened the page for, which this screen asks or says once.
  opening?: Opening | null;
  onOpened?: () => void;
}) {
  const { state, shell, opening, onOpened } = props;
  /// The agents whose details the person opened, or closed for one that opens by itself.
  const [open, setOpen] = useState<Set<string>>(() => new Set());
  const [asking, setAsking] = useState<Asking | null>(null);
  const close = () => setAsking(null);

  // The tray opens the page on an action that failed, to offer the way out it can't, or to say why.
  useEffect(() => {
    if (opening == null) return;
    onOpened?.();
    const { agent, ask, view, failed } = opening;
    if (agent !== null && ask === "ssh" && view !== null && view in VIEW_LABEL) {
      setAsking({ kind: "ssh", agent, view: view as ViewKind });
    } else if (agent !== null && ask === "start-anyway") {
      setAsking({ kind: "start-anyway", agent, disk: state.hostDisk });
    } else if (failed !== null) {
      shell.notify({ text: agent === null ? failed : `${agent}: ${failed}`, failed: true });
    }
  }, [opening, onOpened, state.hostDisk, shell]);

  /// Runs `action`, and shows its failure.
  const act = (action: () => Promise<unknown>, done?: string) =>
    action().then(
      () => (done === undefined ? undefined : shell.notify({ text: done })),
      (error: unknown) => shell.notify({ text: message(error), failed: true }),
    );

  const start = (agent: string) =>
    api.start(agent).catch((error: unknown) => {
      if (error instanceof ApiError && error.code === "lowDisk")
        setAsking({ kind: "start-anyway", agent, disk: state.hostDisk });
      else shell.notify({ text: message(error), failed: true });
    });

  const openView = (agent: string, view: ViewKind) =>
    api.open(agent, view).then(
      ({ opened }) => shell.notify({ text: `Opened ${opened}.` }),
      (error: unknown) => {
        if (error instanceof ApiError && error.code === "sshNotSetUp")
          setAsking({ kind: "ssh", agent, view });
        else shell.notify({ text: message(error), failed: true });
      },
    );

  if (state.agents.length === 0) {
    return (
      <div className="stack narrow">
        <Heading level={1} data-size="lg">
          Agents
        </Heading>
        <Card data-variant="tinted">
          <Heading level={2} data-size="xs">
            Add your first agent
          </Heading>
          <Paragraph className="muted">
            An agent is a coding agent such as Claude Code in a sandbox of its own, working on the folders you share with
            it.
          </Paragraph>
          <div className="row">
            <Button onClick={() => shell.go({ name: "add-agent" })}>
              <PlusIcon aria-hidden /> Add agent
            </Button>
          </div>
        </Card>
      </div>
    );
  }

  const running = state.agents.filter((agent) => agent.phase === "ready").length;
  return (
    <div>
      <div className="page-head">
        <div>
          <Heading level={1} data-size="lg">
            Agents
          </Heading>
          <Paragraph className="lede">
            {running} of {state.agents.length} running
          </Paragraph>
        </div>
        <Button onClick={() => shell.go({ name: "add-agent" })}>
          <PlusIcon aria-hidden /> Add agent
        </Button>
      </div>
      <div className="list">
        {state.agents.map((agent) => {
          // An agent that needs attention opens to say why, and the button closes it like any other.
          const expanded = open.has(agent.name) !== (agent.tone === "danger");
          const busy = BUSY.has(agent.phase);
          // One being deleted may still be asked to run, but agentd changes nothing about it any more.
          const stoppable = agent.wantsRunning && agent.phase !== "terminating";
          const toggle = () =>
            setOpen((shown) => {
              const next = new Set(shown);
              if (!next.delete(agent.name)) next.add(agent.name);
              return next;
            });
          return (
            <div className="item" key={agent.name}>
              <div className="item-main">
                <button
                  type="button"
                  className="disclose"
                  aria-expanded={expanded}
                  aria-label={`${expanded ? "Hide" : "Show"} details of ${agent.name}`}
                  onClick={toggle}
                >
                  {expanded ? <ChevronDownIcon aria-hidden /> : <ChevronRightIcon aria-hidden />}
                </button>
                <div className="grow">
                  <div className="item-title">{agent.name}</div>
                  <div className="muted small">{summary(agent)}</div>
                </div>
                <Tag data-color={agent.tone}>{agent.label}</Tag>
                {agent.phase === "ready" ? (
                  <Menu
                    label="Open"
                    heading={`Open ${agent.name} in`}
                    items={agent.views.map((view) => ({
                      label: VIEW_LABEL[view],
                      icon: VIEW_ICON[view],
                      onSelect: () => void openView(agent.name, view),
                    }))}
                  />
                ) : null}
                {/* Starting before agentd has recorded a stop would cancel it, so Start waits for the agent to stop. */}
                {!agent.wantsRunning && agent.phase === "stopped" ? (
                  <Button data-size="sm" variant="secondary" onClick={() => void start(agent.name)}>
                    <PlayIcon aria-hidden /> Start
                  </Button>
                ) : null}
                <Menu
                  label={`More actions for ${agent.name}`}
                  icon
                  items={[
                    // An agent that is not responding is the one to restart, so this does not wait for it to be ready.
                    stoppable && {
                      label: "Restart",
                      onSelect: () => void act(() => api.restart(agent.name)),
                    },
                    stoppable && { label: "Stop", onSelect: () => void act(() => api.stop(agent.name)) },
                    { label: "Show log", onSelect: () => setAsking({ kind: "log", agent: agent.name }) },
                    {
                      label: "Delete",
                      danger: true,
                      onSelect: () => setAsking({ kind: "delete", agent: agent.name }),
                    },
                  ]}
                />
              </div>
              {busy && agent.percent !== null ? (
                <div className="bar" role="progressbar" aria-valuenow={agent.percent} aria-label={agent.detail}>
                  <span style={{ width: `${agent.percent}%` }} />
                </div>
              ) : null}
              {expanded ? (
                <Details
                  agent={agent}
                  shell={shell}
                  act={act}
                  ask={setAsking}
                />
              ) : null}
            </div>
          );
        })}
      </div>
      {state.forwards.length === 0 ? null : (
        <section className="stack forwards">
          <Heading level={2} data-size="xs">
            Open forwards
          </Heading>
          <div className="list">
            {state.forwards.map((forward) => (
              <div className="item item-main" key={forward.url}>
                <GlobeIcon aria-hidden />
                <div className="grow">
                  <div>
                    {forward.label} of {forward.agent}
                  </div>
                  <a className="mono small" href={forward.url} target="_blank" rel="noreferrer">
                    {forward.url}
                  </a>
                </div>
                <Button
                  data-size="sm"
                  variant="tertiary"
                  onClick={() => void act(() => api.closeForward(forward.url), `Closed ${forward.url}.`)}
                >
                  Close
                </Button>
              </div>
            ))}
          </div>
        </section>
      )}
      {asking === null ? null : (
        <Asked asking={asking} close={close} shell={shell} act={act} openView={openView} />
      )}
    </div>
  );
}

/// What shows under an agent's name.
function summary(agent: AgentView): string {
  if (agent.detail !== "" && agent.percent !== null) return `${agent.detail}, ${agent.percent}%`;
  if (agent.detail !== "") return agent.detail;
  const harnesses = agent.harnesses.map((harness) => harness.label).join(", ");
  const sessions = agent.sessions.filter((session) => !session.archived).length;
  return [harnesses, plural(sessions, "session", "sessions")].filter(Boolean).join(" · ");
}

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function Details(props: {
  agent: AgentView;
  shell: Shell;
  act: (action: () => Promise<unknown>, done?: string) => Promise<void>;
  ask: (asking: Asking) => void;
}) {
  const { agent, shell, act, ask } = props;
  const ready = agent.phase === "ready";
  const sessions = [...agent.sessions].sort((left, right) => Number(left.archived) - Number(right.archived));
  return (
    <div className="sub">
      {agent.tone === "danger" ? (
        <Alert data-color="danger" className="inline-alert">
          <Heading level={3} data-size="2xs">
            {agent.name} can’t run
          </Heading>
          <Paragraph data-size="sm">{agent.detail}</Paragraph>
          <div className="row">
            <Button data-size="sm" variant="tertiary" onClick={() => ask({ kind: "log", agent: agent.name })}>
              Show log
            </Button>
          </div>
        </Alert>
      ) : null}
      <div className="muted small facts">
        {agent.definition === null ? null : (
          <span>
            From <span className="mono">{agent.definition}</span>
          </span>
        )}
        {agent.disk === null ? null : (
          <span>
            Disk: {size(agent.disk.used)} of {size(agent.disk.capacity)}
          </span>
        )}
      </div>
      {sessions.map((session) => (
        <SessionRow key={session.name} agent={agent} session={session} shell={shell} act={act} ask={ask} />
      ))}
      {ready ? (
        <div className="sess">
          <Button data-size="sm" variant="tertiary" onClick={() => ask({ kind: "new-session", agent })}>
            <PlusIcon aria-hidden /> New session
          </Button>
        </div>
      ) : null}
    </div>
  );
}

function SessionRow(props: {
  agent: AgentView;
  session: SessionView;
  shell: Shell;
  act: (action: () => Promise<unknown>, done?: string) => Promise<void>;
  ask: (asking: Asking) => void;
}) {
  const { agent, session, shell, act, ask } = props;
  const status = session.archived
    ? "Archived"
    : agent.phase === "stopped"
      ? "Starts with the agent"
      : (session.failure ?? session.label);
  const openable = agent.phase === "ready" && !session.archived;
  return (
    <div className="sess">
      <TerminalIcon aria-hidden className={session.archived ? "muted" : undefined} />
      <div className="grow">
        <div className={session.archived ? "muted" : undefined}>{session.name}</div>
        <div className="muted small">
          {session.harness} · {status}
        </div>
      </div>
      {openable ? (
        <>
          <Button
            data-size="sm"
            variant="tertiary"
            onClick={() => shell.go({ name: "session", agent: agent.name, session: session.name })}
          >
            Open here
          </Button>
          <Button
            data-size="sm"
            variant="tertiary"
            onClick={() =>
              void act(
                () => api.openInTerminal(agent.name, session.name),
                `A Terminal window opened, attached to ${session.name}.`,
              )
            }
          >
            Open in Terminal
          </Button>
        </>
      ) : null}
      <Menu
        label={`More actions for session ${session.name}`}
        icon
        variant="tertiary"
        items={[
          session.archived
            ? {
                label: "Unarchive",
                onSelect: () => void act(() => api.archiveSession(agent.name, session.name, false)),
              }
            : {
                label: "Archive",
                onSelect: () =>
                  void act(
                    () => api.archiveSession(agent.name, session.name, true),
                    `Archived ${session.name}. Its conversation is kept.`,
                  ),
              },
          {
            label: "Delete",
            danger: true,
            onSelect: () => ask({ kind: "delete-session", agent: agent.name, session: session.name }),
          },
        ]}
      />
    </div>
  );
}

/// The dialog for `asking`.
function Asked(props: {
  asking: Asking;
  close: () => void;
  shell: Shell;
  act: (action: () => Promise<unknown>, done?: string) => Promise<void>;
  openView: (agent: string, view: ViewKind) => Promise<void>;
}) {
  const { asking, close, shell, act, openView } = props;
  const confirm = (action: () => Promise<unknown>, done?: string) => {
    close();
    void act(action, done);
  };
  switch (asking.kind) {
    case "delete":
      return (
        <Modal label="Delete agent" close={close}>
          <Heading data-size="sm">Delete {asking.agent}?</Heading>
          <Paragraph>
            Its sandbox, its disk and its sessions are deleted, and that can’t be undone. Your folders, its definition
            and your logins stay.
          </Paragraph>
          <Footer>
            <Button variant="secondary" onClick={close}>
              Cancel
            </Button>
            <Button data-color="danger" onClick={() => confirm(() => api.deleteAgent(asking.agent))}>
              Delete agent
            </Button>
          </Footer>
        </Modal>
      );
    case "delete-session":
      return (
        <Modal label="Delete session" close={close}>
          <Heading data-size="sm">Delete {asking.session}?</Heading>
          <Paragraph>The session and its conversation are deleted. Archive it instead to keep the conversation.</Paragraph>
          <Footer>
            <Button variant="secondary" onClick={close}>
              Cancel
            </Button>
            <Button
              data-color="danger"
              onClick={() =>
                confirm(() => api.deleteSession(asking.agent, asking.session), `Deleted ${asking.session}.`)
              }
            >
              Delete session
            </Button>
          </Footer>
        </Modal>
      );
    case "start-anyway":
      return (
        <Modal label="Start anyway" close={close}>
          <Heading data-size="sm">Start {asking.agent} with little disk left?</Heading>
          <Paragraph>
            {asking.disk === null
              ? "The disk that holds agents is low on space."
              : `Only ${size(asking.disk.available)} of ${size(asking.disk.total)} is free on the disk that holds agents.`}{" "}
            An agent that runs out of space fails in ways that are hard to undo. Free some space, or start it anyway.
          </Paragraph>
          <Footer>
            <Button variant="secondary" onClick={close}>
              Cancel
            </Button>
            <Button onClick={() => confirm(() => api.start(asking.agent, true))}>Start anyway</Button>
          </Footer>
        </Modal>
      );
    case "ssh":
      return (
        <Modal label="Set up SSH" close={close}>
          <Heading data-size="sm">Set up SSH for editors?</Heading>
          <Paragraph>
            {VIEW_LABEL[asking.view]} reaches agents over SSH, which isn’t set up on this machine yet. Setting it up adds one line to <span className="mono">~/.ssh/config</span> that includes
            agentctl’s own configuration, and changes nothing else.
          </Paragraph>
          <Footer>
            <Button variant="secondary" onClick={close}>
              Cancel
            </Button>
            <Button
              onClick={() => {
                close();
                api.setUpSsh().then(
                  () => void openView(asking.agent, asking.view),
                  (error: unknown) => shell.notify({ text: message(error), failed: true }),
                );
              }}
            >
              Set up and open {VIEW_LABEL[asking.view]}
            </Button>
          </Footer>
        </Modal>
      );
    case "new-session":
      return <NewSession agent={asking.agent} close={close} shell={shell} />;
    case "log":
      return <LogDialog agent={asking.agent} close={close} />;
  }
}

function Modal(props: { label: string; close: () => void; wide?: boolean; children: ReactNode }) {
  return (
    <Dialog
      open
      modal
      closedby="any"
      aria-label={props.label}
      onClose={props.close}
      className={props.wide ? "wide" : undefined}
    >
      <div className="stack">{props.children}</div>
    </Dialog>
  );
}

function Footer(props: { children: ReactNode }) {
  return <div className="dialog-foot">{props.children}</div>;
}

const SESSION_NAME = /^[A-Za-z0-9_-]{1,64}$/;

function NewSession(props: { agent: AgentView; close: () => void; shell: Shell }) {
  const { agent, close, shell } = props;
  const [name, setName] = useState("");
  const [harness, setHarness] = useState(agent.harnesses[0]?.id ?? "");
  const [prompt, setPrompt] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [starting, setStarting] = useState(false);
  const create = () => {
    if (!SESSION_NAME.test(name)) {
      setError(name === "" ? "Enter a name for the session." : "Use letters, digits, hyphens and underscores.");
      return;
    }
    if (agent.sessions.some((session) => session.name === name)) {
      setError(`${agent.name} already has a session called ${name}.`);
      return;
    }
    setStarting(true);
    api.createSession(agent.name, name, harness === "" ? null : harness, prompt).then(
      () => {
        close();
        shell.go({ name: "session", agent: agent.name, session: name });
      },
      (failure: unknown) => {
        setStarting(false);
        setError(message(failure));
      },
    );
  };
  return (
    <Modal label="New session" close={close}>
      <Heading data-size="sm">New session on {agent.name}</Heading>
      <Textfield
        label="Name"
        description="What the session is for, such as the issue it works on."
        value={name}
        placeholder="fix-login-redirect"
        error={error ?? undefined}
        onChange={(event) => {
          setName(event.target.value.trim());
          setError(null);
        }}
      />
      {agent.harnesses.length > 1 ? (
        <div className="ds-field">
          <label className="ds-label" htmlFor="new-session-harness">
            Coding agent
          </label>
          <Select id="new-session-harness" value={harness} onChange={(event) => setHarness(event.target.value)}>
            {agent.harnesses.map((choice) => (
              <Select.Option key={choice.id} value={choice.id}>
                {choice.label}
              </Select.Option>
            ))}
          </Select>
        </div>
      ) : null}
      <Textfield
        label="First message (optional)"
        multiline
        rows={3}
        value={prompt}
        onChange={(event) => setPrompt(event.target.value)}
      />
      <Footer>
        <Button variant="secondary" onClick={close}>
          Cancel
        </Button>
        <Button onClick={create} loading={starting}>
          Start and open
        </Button>
      </Footer>
    </Modal>
  );
}

function LogDialog(props: { agent: string; close: () => void }) {
  const [log, setLog] = useState<Log | string | null>(null);
  useEffect(() => {
    api.log(props.agent).then(setLog, (error: unknown) => setLog(message(error)));
  }, [props.agent]);
  return (
    <Modal label="Agent log" close={props.close} wide>
      <Heading data-size="sm">Log of {props.agent}</Heading>
      {log === null ? <Spinner aria-label="Loading" data-size="sm" /> : null}
      {typeof log === "string" ? <Alert data-color="danger">{log}</Alert> : null}
      {log !== null && typeof log !== "string" ? (
        <>
          {log.problem === null ? null : <Alert data-color="warning">{log.problem}</Alert>}
          {log.failure === null ? null : <Alert data-color="danger">{log.failure}</Alert>}
          <pre className="log">{log.output.length === 0 ? "Nothing logged since agentd started." : log.output.join("\n")}</pre>
        </>
      ) : null}
      <Footer>
        <Button variant="secondary" onClick={props.close}>
          Close
        </Button>
      </Footer>
    </Modal>
  );
}
