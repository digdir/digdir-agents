// The prototype's scenarios as the server would send them, for the page's tests.

import type { AgentView } from "./generated/AgentView";
import type { State } from "./generated/State";

const claude = { id: "claudeCode", label: "Claude Code" };

function agent(fields: Partial<AgentView> & Pick<AgentView, "name">): AgentView {
  return {
    phase: "ready",
    label: "Ready",
    tone: "success",
    detail: "",
    percent: null,
    wantsRunning: true,
    definition: null,
    disk: null,
    harnesses: [claude],
    views: ["vsCode", "terminal"],
    sessions: [],
    ...fields,
  };
}

/// A returning user: one agent ready with two sessions, one starting, one stopped.
export const returning: Extract<State, { state: "current" }> = {
  state: "current",
  hostDisk: { available: 212e9, total: 494e9, low: null },
  forwards: [],
  agents: [
    agent({
      name: "altinn-studio",
      definition: "~/repos/altinn-studio/agents/studio/agent.mine.yaml",
      disk: { used: 14e9, capacity: 80e9 },
      views: ["desktop", "vsCode", "zed", "terminal"],
      sessions: [
        { name: "fix-flaky-e2e", harness: "Claude Code", label: "Working", tone: "info", archived: false, failure: null },
        {
          name: "review-pr-1412",
          harness: "Claude Code",
          label: "Waiting for you",
          tone: "success",
          archived: false,
          failure: null,
        },
      ],
    }),
    agent({
      name: "dialogporten",
      phase: "starting",
      label: "Starting",
      tone: "info",
      detail: "Resolve sandbox image: Pull OCI image",
      percent: 35,
    }),
    agent({
      name: "notes",
      phase: "stopped",
      label: "Stopped",
      tone: "neutral",
      wantsRunning: false,
      harnesses: [{ id: "pi", label: "Pi" }],
      sessions: [{ name: "main", harness: "Pi", label: "Idle", tone: "neutral", archived: false, failure: null }],
    }),
  ],
};

/// An agent that needs attention, beside the returning user's.
export const attention: Extract<State, { state: "current" }> = {
  ...returning,
  agents: [
    returning.agents[0],
    agent({
      name: "self-dev",
      phase: "failed",
      label: "Needs attention",
      tone: "danger",
      detail: "spec.secrets[0] asks for the secret aivar-key, which isn't kept",
    }),
    ...returning.agents.slice(1),
  ],
};

/// A new machine: nothing yet.
export const empty: Extract<State, { state: "current" }> = { ...returning, agents: [] };
