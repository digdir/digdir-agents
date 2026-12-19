import { cleanup, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";

import { Agents } from "./Agents";
import { api, type Opening } from "./api";
import { AddAgentSoon, LoginsSoon } from "./ComingSoon";
import { attention, empty, returning } from "./fixtures";
import { describe as describeEnded } from "./ended";

const shell = () => ({ go: vi.fn(), notify: vi.fn() });

afterEach(cleanup);

// jsdom draws no dialogs, so a modal one is only marked open.
HTMLDialogElement.prototype.showModal ??= function (this: HTMLDialogElement) {
  this.setAttribute("open", "");
};
HTMLDialogElement.prototype.close ??= function (this: HTMLDialogElement) {
  this.removeAttribute("open");
};

describe("Agents", () => {
  it("shows a returning user's agents with what each can do", async () => {
    const actions = shell();
    render(<Agents state={returning} shell={actions} />);
    expect(screen.getByText("1 of 3 running")).toBeTruthy();
    expect(screen.getByText("Resolve sandbox image: Pull OCI image, 35%")).toBeTruthy();
    expect(screen.getByRole("progressbar").getAttribute("aria-valuenow")).toBe("35");
    expect(screen.getByRole("button", { name: /Start/ })).toBeTruthy();
    expect(screen.getAllByRole("button", { name: /Open/ })).toHaveLength(1);

    await userEvent.click(screen.getByRole("button", { name: "Show details of altinn-studio" }));
    expect(screen.getByText("Disk: 14 GB of 80 GB")).toBeTruthy();
    const session = screen.getByText("fix-flaky-e2e").closest(".sess") as HTMLElement;
    expect(within(session).getByText("Claude Code · Working")).toBeTruthy();
    await userEvent.click(within(session).getByRole("button", { name: "Open here" }));
    expect(actions.go).toHaveBeenCalledWith({ name: "session", agent: "altinn-studio", session: "fix-flaky-e2e" });
  });

  it("offers to start an agent only once its stop is recorded", () => {
    const stopping = { ...returning.agents[2], phase: "stopping" as const, label: "Stopping" };
    render(<Agents state={{ ...returning, agents: [stopping] }} shell={shell()} />);
    expect(screen.getByText("Show log")).toBeTruthy();
    expect(screen.queryByText(/^Start$/)).toBeNull();
  });

  it("offers to restart an agent that is not responding, and not a stopped one", async () => {
    const restart = vi.spyOn(api, "restart").mockResolvedValue(undefined);
    const unresponsive = {
      ...returning.agents[0],
      phase: "unresponsive" as const,
      label: "Not responding",
      tone: "danger" as const,
    };
    render(<Agents state={{ ...returning, agents: [unresponsive] }} shell={shell()} />);
    await userEvent.click(screen.getByText("Restart"));
    expect(restart).toHaveBeenCalledWith("altinn-studio");
    cleanup();

    render(<Agents state={{ ...returning, agents: [returning.agents[2]] }} shell={shell()} />);
    expect(screen.getByText("Show log")).toBeTruthy();
    expect(screen.queryByText("Restart")).toBeNull();
    restart.mockRestore();
  });

  it("offers neither Restart nor Stop for an agent being deleted, which agentd refuses", () => {
    const deleting = { ...returning.agents[0], phase: "terminating" as const, label: "Deleting" };
    render(<Agents state={{ ...returning, agents: [deleting] }} shell={shell()} />);
    expect(screen.getByText("Show log")).toBeTruthy();
    expect(screen.queryByText("Restart")).toBeNull();
    expect(screen.queryByText("Stop")).toBeNull();
  });

  it("says that a stopped agent's sessions start with it, and offers no terminal", async () => {
    render(<Agents state={returning} shell={shell()} />);
    await userEvent.click(screen.getByRole("button", { name: "Show details of notes" }));
    const session = screen.getByText("main").closest(".sess") as HTMLElement;
    expect(within(session).getByText("Pi · Starts with the agent")).toBeTruthy();
    expect(within(session).queryByRole("button", { name: "Open here" })).toBeNull();
  });

  it("opens an agent that needs attention and says why, until closed", async () => {
    render(<Agents state={attention} shell={shell()} />);
    expect(screen.getByText("Needs attention")).toBeTruthy();
    expect(screen.getByText("self-dev can’t run")).toBeTruthy();
    await userEvent.click(screen.getByRole("button", { name: "Hide details of self-dev" }));
    expect(screen.queryByText("self-dev can’t run")).toBeNull();
    expect(screen.getAllByText("spec.secrets[0] asks for the secret aivar-key, which isn't kept").length).toBeGreaterThan(0);
  });

  it("explains agents to someone who has none, and leads to adding one", async () => {
    const actions = shell();
    render(<Agents state={empty} shell={actions} />);
    expect(screen.getByText("Add your first agent")).toBeTruthy();
    await userEvent.click(screen.getByRole("button", { name: "Add agent" }));
    expect(actions.go).toHaveBeenCalledWith({ name: "add-agent" });
  });
});

describe("a terminal that ended", () => {
  it("says how", () => {
    expect(describeEnded({ exited: 0 })).toBe("The terminal closed.");
    expect(describeEnded({ exited: 1 })).toBe("The terminal closed with exit code 1.");
    expect(describeEnded({ detached: true })).toBe("Detached. The session keeps running in the agent.");
    expect(describeEnded({ error: "agentd is stopping" })).toBe("The terminal ended: agentd is stopping");
  });
});

describe("screens later pull requests build", () => {
  it("say they are coming, and how to do the same with agentctl until then", () => {
    render(<LoginsSoon />);
    expect(screen.getByText("Coming soon")).toBeTruthy();
    expect(screen.getByText("agentctl claude login")).toBeTruthy();
    cleanup();
    render(<AddAgentSoon />);
    expect(screen.getByText("agentctl new DIRECTORY")).toBeTruthy();
  });
});

describe("the tray opening the page on an action that failed", () => {
  const opening = (fields: Partial<Opening>): Opening => ({
    screen: "agents",
    agent: "altinn-studio",
    ask: null,
    view: null,
    failed: null,
    ...fields,
  });

  it("offers to set up SSH for the editor it tried", () => {
    const opened = vi.fn();
    render(<Agents state={returning} shell={shell()} opening={opening({ ask: "ssh", view: "vsCode" })} onOpened={opened} />);
    expect(screen.getByText("Set up SSH for editors?")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Set up and open VS Code" })).toBeTruthy();
    expect(opened).toHaveBeenCalled();
  });

  it("offers to start anyway while the disk is low", () => {
    const low = { ...returning, hostDisk: { available: 9e9, total: 494e9, low: "9 GB free" } };
    render(<Agents state={low} shell={shell()} opening={opening({ agent: "notes", ask: "start-anyway" })} />);
    expect(screen.getByText("Start notes with little disk left?")).toBeTruthy();
  });

  it("offers to start anyway when agentd refused before the page heard how full the disk is", () => {
    const unknown = { ...returning, hostDisk: null };
    render(<Agents state={unknown} shell={shell()} opening={opening({ agent: "notes", ask: "start-anyway" })} />);
    expect(screen.getByText("Start notes with little disk left?")).toBeTruthy();
    expect(screen.getByText(/The disk that holds agents is low on space./)).toBeTruthy();
  });

  it("says why anything else failed", () => {
    const actions = shell();
    render(<Agents state={returning} shell={actions} opening={opening({ failed: "agentd is stopping" })} />);
    expect(actions.notify).toHaveBeenCalledWith({ text: "altinn-studio: agentd is stopping", failed: true });
  });
});
