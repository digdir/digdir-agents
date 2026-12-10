// The server's API. Its types are generated from the server's Rust in `generated/`.

import type { SettingsView } from "./generated/SettingsView";
import type { State } from "./generated/State";
import type { ViewKind } from "./generated/ViewKind";

const SECRET = "agentctl-secret";

/// What the GUI opened the page for: a screen, and for the tray, an agent and what to ask or say about it.
export interface Opening {
  screen: string;
  agent: string | null;
  /// `ssh` to offer setting up SSH for `view`, or `start-anyway` to offer starting despite a low disk.
  ask: string | null;
  view: string | null;
  /// Why an action the tray took failed.
  failed: string | null;
}

/// Opens the page with the handoff in the URL's fragment, where the GUI puts it, and returns what it was opened for,
/// or null when the fragment has no handoff. The fragment leaves the address bar and history at once. The handoff is
/// traded for the secret, which this tab keeps in its session storage, where no other origin can read it.
export async function openWithHandoff(): Promise<Opening | null> {
  const fragment = new URLSearchParams(location.hash.slice(1));
  const handoff = fragment.get("handoff");
  if (handoff === null) return null;
  const opening: Opening = {
    screen: fragment.get("screen") ?? "agents",
    agent: fragment.get("agent"),
    ask: fragment.get("ask"),
    view: fragment.get("view"),
    failed: fragment.get("failed"),
  };
  history.replaceState(null, "", `${location.pathname}${location.search}#${opening.screen}`);
  const response = await fetch("/api/v1/handoff", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ handoff }),
  });
  if (!response.ok) throw new ApiError(await response.text(), response.status);
  const { secret: received } = (await response.json()) as { secret: string };
  try {
    sessionStorage.setItem(SECRET, received);
  } catch {
    // Storage is off. The page keeps the secret for as long as it is open.
  }
  memory = received;
  return opening;
}

let memory: string | null = null;

export function secret(): string | null {
  try {
    return sessionStorage.getItem(SECRET) ?? memory;
  } catch {
    return memory;
  }
}

/// A refusal from the server, with its code when the page can offer a way out.
export class ApiError extends Error {
  constructor(
    message: string,
    readonly status: number,
    readonly code: string | null = null,
  ) {
    super(message);
  }
}

function headers(body: boolean): Record<string, string> {
  const result: Record<string, string> = { Authorization: `Bearer ${secret() ?? ""}` };
  if (body) result["Content-Type"] = "application/json";
  return result;
}

/// Calls the API, throwing the server's reason when it refuses.
export async function call<T = void>(method: string, path: string, body?: unknown): Promise<T> {
  const response = await fetch(path, {
    method,
    headers: headers(body !== undefined),
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  if (!response.ok) {
    const text = await response.text();
    try {
      const refusal = JSON.parse(text) as { error: string; code: string | null };
      throw new ApiError(refusal.error, response.status, refusal.code);
    } catch (error) {
      if (error instanceof ApiError) throw error;
      throw new ApiError(text || response.statusText, response.status);
    }
  }
  return (response.status === 204 ? undefined : await response.json()) as T;
}

/// Follows the server's state until `stop` is called, connecting again after a second whenever the stream ends, as
/// it does while the GUI restarts for an update. `EventSource` cannot send the secret's header, so this reads the
/// stream with `fetch`.
export function followState(onState: (state: State) => void, onLost: (reason: string | null) => void): () => void {
  let stopped = false;
  const controller = new AbortController();
  const follow = async () => {
    while (!stopped) {
      try {
        const response = await fetch("/api/v1/events", { headers: headers(false), signal: controller.signal });
        if (response.status === 401 || response.status === 403) {
          // Each start of agentctl makes a secret of its own.
          onLost(
            response.status === 401
              ? "agentctl has restarted since this page opened. Open it again from its icon in the menu bar or the tray."
              : await response.text(),
          );
          return;
        }
        if (!response.ok || response.body === null) throw new Error(response.statusText);
        const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
        let buffer = "";
        for (;;) {
          const { value, done } = await reader.read();
          if (done) break;
          buffer += value;
          let end;
          while ((end = buffer.indexOf("\n\n")) >= 0) {
            const event = buffer.slice(0, end);
            buffer = buffer.slice(end + 2);
            const data = event
              .split("\n")
              .filter((line) => line.startsWith("data:"))
              .map((line) => line.slice(5).replace(/^ /, ""))
              .join("\n");
            if (data !== "") onState(JSON.parse(data) as State);
          }
        }
      } catch {
        if (stopped) return;
      }
      onLost(null);
      await new Promise((resolve) => setTimeout(resolve, 1000));
    }
  };
  void follow();
  return () => {
    stopped = true;
    controller.abort();
  };
}

const segment = encodeURIComponent;
const agentPath = (agent: string) => `/api/v1/agents/${segment(agent)}`;
const sessionPath = (agent: string, session: string) => `${agentPath(agent)}/sessions/${segment(session)}`;

export interface Log {
  problem: string | null;
  failure: string | null;
  output: string[];
}

export const api = {
  start: (agent: string, allowLowDisk = false) => call("POST", `${agentPath(agent)}/start`, { allowLowDisk }),
  stop: (agent: string) => call("POST", `${agentPath(agent)}/stop`),
  restart: (agent: string) => call("POST", `${agentPath(agent)}/restart`),
  deleteAgent: (agent: string) => call("DELETE", agentPath(agent)),
  log: (agent: string) => call<Log>("GET", `${agentPath(agent)}/log`),
  open: (agent: string, view: ViewKind) =>
    call<{ opened: string }>("POST", `${agentPath(agent)}/open`, { view }),
  createSession: (agent: string, name: string, harness: string | null, prompt: string) =>
    call("POST", `${agentPath(agent)}/sessions`, { name, harness, prompt }),
  deleteSession: (agent: string, session: string) => call("DELETE", sessionPath(agent, session)),
  archiveSession: (agent: string, session: string, archived: boolean) =>
    call("POST", `${sessionPath(agent, session)}/archive`, { archived }),
  openInTerminal: (agent: string, session: string) => call("POST", `${sessionPath(agent, session)}/open-in-terminal`),
  ticket: (agent: string, session: string) =>
    call<{ ticket: string }>("POST", `${sessionPath(agent, session)}/ticket`),
  closeForward: (url: string) => call("POST", "/api/v1/forwards/close", { url }),
  setUpSsh: () => call("POST", "/api/v1/ssh-setup"),
  settings: () => call<SettingsView>("GET", "/api/v1/settings"),
  setStartAtLogin: (enabled: boolean) => call("PUT", "/api/v1/settings/start-at-login", { enabled }),
  update: (version: string) => call("POST", "/api/v1/update", { version }),
};

/// The WebSocket address of a session's terminal, opened with a ticket, since a browser cannot send the secret's
/// header on a WebSocket.
export async function terminalAddress(agent: string, session: string, cols: number, rows: number): Promise<string> {
  const { ticket } = await api.ticket(agent, session);
  const scheme = location.protocol === "https:" ? "wss:" : "ws:";
  return `${scheme}//${location.host}/api/v1/terminal?ticket=${ticket}&cols=${cols}&rows=${rows}`;
}
