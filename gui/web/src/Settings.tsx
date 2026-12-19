import { Alert, Button, Heading, Link, Paragraph, Spinner, Switch } from "@digdir/designsystemet-react";
import { CheckmarkCircleIcon } from "@navikt/aksel-icons";
import { useEffect } from "react";

import { api } from "./api";
import type { Shell } from "./App";
import type { SettingsView } from "./generated/SettingsView";

const RELEASES = "https://github.com/digdir/digdir-agents/releases";

export function Settings(props: {
  settings: SettingsView | null;
  onChange: (settings: SettingsView) => void;
  shell: Shell;
}) {
  const { settings, onChange, shell } = props;
  const running = settings?.update.state === "running";

  // While an update runs, ask how it goes. It ends with this GUI stopped and the new one opening a page of its own.
  useEffect(() => {
    if (!running) return;
    const timer = window.setInterval(() => api.settings().then(onChange, () => undefined), 2000);
    return () => window.clearInterval(timer);
  }, [running, onChange]);

  if (settings === null) return <Spinner aria-label="Loading" data-size="sm" />;
  const { update } = settings;
  const failed = (error: unknown) => shell.notify({ text: error instanceof Error ? error.message : String(error), failed: true });
  const refresh = () => api.settings().then(onChange, failed);

  return (
    <div className="stack narrow settings">
      <Heading level={1} data-size="lg">
        Settings
      </Heading>
      <section className="stack">
        <Heading level={2} data-size="xs">
          Starting
        </Heading>
        <Switch
          label="Start agentctl when I log in"
          description="It stays in the menu bar or the tray, so your agents and their sessions are a click away."
          checked={settings.startAtLogin}
          onChange={(event) => {
            const enabled = event.target.checked;
            api.setStartAtLogin(enabled).then(() => {
              shell.notify({
                text: enabled ? "agentctl starts when you log in." : "agentctl no longer starts when you log in.",
              });
              return refresh();
            }, failed);
          }}
        />
      </section>
      <section className="stack">
        <Heading level={2} data-size="xs">
          Updates
        </Heading>
        {update.state === "available" ? (
          <Alert data-color="info">
            <Heading level={3} data-size="2xs">
              agentctl {update.version} is available
            </Heading>
            {update.failed === null ? null : (
              <Paragraph data-size="sm">The last attempt failed: {update.failed}</Paragraph>
            )}
            <Paragraph data-size="sm">
              You have {settings.version}. While it updates, running agents stop for a moment, and their sessions
              start again afterwards.
            </Paragraph>
            <div className="row">
              <Button data-size="sm" onClick={() =>
                  // A refusal may be for an offer another tab has since replaced, so show the one there is now.
                  api.update(update.version).then(refresh, (error: unknown) => {
                    failed(error);
                    return refresh();
                  })
                }>
                Update now
              </Button>
              <Link href={RELEASES} target="_blank" rel="noreferrer">
                What’s new
              </Link>
            </div>
          </Alert>
        ) : null}
        {update.state === "running" ? (
          <p className="row">
            <Spinner aria-label="Updating" data-size="sm" /> Updating to {update.version}. agentctl opens again in a new
            tab when it’s done.
          </p>
        ) : null}
        {update.state === "upToDate" ? (
          <p className="row">
            <CheckmarkCircleIcon aria-hidden className="ok" /> agentctl is up to date: {settings.version}
          </p>
        ) : null}
        {update.state === "failed" ? <Alert data-color="warning">{update.reason}</Alert> : null}
        {update.state === "unsupported" ? <Paragraph className="muted">{update.reason}</Paragraph> : null}
      </section>
      <section className="stack">
        <Heading level={2} data-size="xs">
          About
        </Heading>
        <dl className="facts-list">
          <dt>Version</dt>
          <dd>{settings.version}</dd>
          <dt>Data</dt>
          <dd className="mono">{settings.home}</dd>
          <dt>Command line</dt>
          <dd>
            <span className="mono">agentctl</span>, for scripts and the terminal
          </dd>
        </dl>
      </section>
    </div>
  );
}
