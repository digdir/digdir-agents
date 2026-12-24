import { Alert, Badge, Paragraph, Spinner, Tag } from "@digdir/designsystemet-react";
import { CogIcon, ExclamationmarkTriangleIcon, HouseIcon, KeyHorizontalIcon, PackageIcon } from "@navikt/aksel-icons";
import type { ReactNode } from "react";
import { useCallback, useEffect, useState } from "react";

import { Agents } from "./Agents";
import { api, followState, type Opening, openWithHandoff, secret } from "./api";
import { AddAgentSoon, GetStartedSoon, LoginsSoon } from "./ComingSoon";
import { size } from "./format";
import type { SettingsView } from "./generated/SettingsView";
import type { State } from "./generated/State";
import { Session } from "./Session";
import { Settings } from "./Settings";

/// Where the page is, kept in the URL's fragment so that a reload stays there.
export type Screen =
  | { name: "agents" }
  | { name: "settings" }
  | { name: "session"; agent: string; session: string }
  // Screens that later pull requests build, which say so until then.
  | { name: "welcome" }
  | { name: "logins" }
  | { name: "add-agent" };

function parse(hash: string): Screen {
  let words: string[];
  try {
    words = hash.replace(/^#/, "").split("/").map(decodeURIComponent);
  } catch {
    // Not an address the page made.
    return { name: "agents" };
  }
  const [name, agent, session] = words;
  if (name === "settings" || name === "welcome" || name === "logins" || name === "add-agent") return { name };
  if (name === "session" && agent && session) return { name, agent, session };
  return { name: "agents" };
}

export function hashOf(screen: Screen): string {
  return screen.name === "session"
    ? `#session/${encodeURIComponent(screen.agent)}/${encodeURIComponent(screen.session)}`
    : `#${screen.name}`;
}

/// A message at the top of the page: a success that goes away by itself, or a failure that stays until dismissed.
export interface Notice {
  text: string;
  failed?: boolean;
}

/// What every screen can do to the page around it.
export interface Shell {
  go: (screen: Screen) => void;
  notify: (notice: Notice) => void;
}

export function App() {
  const [screen, setScreen] = useState<Screen>(() => parse(location.hash));
  /// Whether the page has the secret, or why it could not get it.
  const [signedIn, setSignedIn] = useState<boolean | string>(() => secret() !== null);
  /// Counts the handoffs the page took, so that following the state starts again with each new secret, as when a tab
  /// left open across a GUI restart is opened again.
  const [signIns, setSignIns] = useState(0);
  /// What the tray opened the page for, until the Agents screen has asked it.
  const [opening, setOpening] = useState<Opening | null>(null);
  const [state, setState] = useState<State>({ state: "connecting" });
  const [lost, setLost] = useState<string | null>(null);
  const [notice, setNotice] = useState<(Notice & { id: number }) | null>(null);
  const [settings, setSettings] = useState<SettingsView | null>(null);

  useEffect(() => {
    // The GUI opens the page with a handoff, also in a tab that shows it already, which changes only the fragment.
    const changed = () => {
      openWithHandoff().then(
        (opened) => {
          if (opened !== null) {
            setSignedIn(true);
            setSignIns((count) => count + 1);
            setOpening(opened.agent === null && opened.failed === null ? null : opened);
          }
          setScreen(parse(location.hash));
        },
        (error: unknown) => setSignedIn(error instanceof Error ? error.message : String(error)),
      );
    };
    changed();
    window.addEventListener("hashchange", changed);
    return () => window.removeEventListener("hashchange", changed);
  }, []);

  useEffect(() => {
    if (signedIn !== true) return;
    setLost(null);
    return followState(
      (next) => {
        setLost(null);
        setState(next);
      },
      (reason) => setLost(reason ?? "agentctl is not answering. Trying again…"),
    );
  }, [signedIn, signIns]);

  useEffect(() => {
    // Again after a new handoff, which may come from a newer GUI, as after an update.
    if (signedIn === true) api.settings().then(setSettings, () => undefined);
  }, [screen.name, signedIn, signIns]);

  useEffect(() => {
    if (notice === null || notice.failed) return;
    const timer = window.setTimeout(() => setNotice((shown) => (shown?.id === notice.id ? null : shown)), 5000);
    return () => window.clearTimeout(timer);
  }, [notice]);

  const go = useCallback((next: Screen) => {
    history.pushState(null, "", hashOf(next));
    setScreen(next);
  }, []);
  const notify = useCallback((next: Notice) => setNotice({ ...next, id: Date.now() }), []);
  const shell: Shell = { go, notify };

  if (signedIn !== true) {
    return (
      <main className="alone">
        <Alert data-color="warning">
          <Paragraph>
            {typeof signedIn === "string"
              ? signedIn
              : "Open agentctl from its icon in the menu bar or the tray. This page needs the link it opens."}
          </Paragraph>
        </Alert>
      </main>
    );
  }

  const agents = state.state === "current" ? state.agents : [];
  const attention = agents.filter((agent) => agent.tone === "danger").length;
  const current = screen.name === "session" || screen.name === "add-agent" ? "agents" : screen.name;
  const nav = (target: Screen["name"] & ("agents" | "settings" | "welcome" | "logins"), icon: ReactNode, label: string, soon?: boolean) => (
    <button
      type="button"
      className="nav"
      aria-current={current === target ? "page" : undefined}
      onClick={() => go({ name: target })}
    >
      {icon}
      {label}
      {soon ? (
        <Tag data-color="neutral" data-size="sm" className="count">
          Soon
        </Tag>
      ) : null}
      {target === "agents" && attention > 0 ? (
        <Badge className="count" data-color="danger" count={attention} aria-label={`${attention} need attention`} />
      ) : null}
    </button>
  );
  const disk = state.state === "current" ? state.hostDisk : null;

  return (
    <div className="shell" data-size="sm">
      <nav className="side" aria-label="agentctl">
        <div className="brand">
          <span className="brand-mark">
            <PackageIcon aria-hidden />
          </span>
          agentctl
        </div>
        {/* As in the prototype, Get started shows until the first agent exists. */}
        {state.state === "current" && agents.length === 0 ? nav("welcome", <HouseIcon aria-hidden />, "Get started", true) : null}
        {nav("agents", <PackageIcon aria-hidden />, "Agents")}
        {nav("logins", <KeyHorizontalIcon aria-hidden />, "Logins and secrets", true)}
        {nav("settings", <CogIcon aria-hidden />, "Settings")}
        <div className="side-foot">
          {settings === null ? null : <div>agentctl {settings.version}</div>}
          {disk === null ? null : disk.low === null ? (
            <div>{size(disk.available)} free on this disk</div>
          ) : (
            <div className="warn" title={disk.low}>
              <ExclamationmarkTriangleIcon aria-hidden /> Disk low: {size(disk.available)} free
            </div>
          )}
        </div>
      </nav>
      <main className="main">
        {notice === null ? null : (
          <Alert
            data-color={notice.failed ? "danger" : "success"}
            role={notice.failed ? "alert" : "status"}
            className="notice"
          >
            <Paragraph>{notice.text}</Paragraph>
            {notice.failed ? (
              <button type="button" className="dismiss" onClick={() => setNotice(null)}>
                Dismiss
              </button>
            ) : null}
          </Alert>
        )}
        {lost === null ? null : (
          <Alert data-color="warning" className="notice">
            <Paragraph>{lost}</Paragraph>
          </Alert>
        )}
        {state.state === "connecting" ? (
          <p className="row">
            <Spinner aria-label="Connecting" data-size="sm" /> Connecting to agentd…
          </p>
        ) : null}
        {state.state === "unavailable" ? (
          <Alert data-color="danger" className="notice">
            <Paragraph>agentd can’t be reached: {state.reason}</Paragraph>
          </Alert>
        ) : null}
        {screen.name === "agents" && state.state === "current" ? (
          <Agents state={state} shell={shell} opening={opening} onOpened={() => setOpening(null)} />
        ) : null}
        {screen.name === "session" ? (
          <Session
            agent={agents.find((agent) => agent.name === screen.agent) ?? null}
            agentName={screen.agent}
            session={screen.session}
            shell={shell}
          />
        ) : null}
        {screen.name === "settings" ? <Settings settings={settings} onChange={setSettings} shell={shell} /> : null}
        {screen.name === "welcome" ? <GetStartedSoon /> : null}
        {screen.name === "logins" ? <LoginsSoon /> : null}
        {screen.name === "add-agent" ? <AddAgentSoon /> : null}
      </main>
    </div>
  );
}
