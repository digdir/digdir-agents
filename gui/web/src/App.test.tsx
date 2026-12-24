import { cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { App } from "./App";
import { empty } from "./fixtures";

const RESTARTED = "agentctl has restarted since this page opened. Open it again from its icon in the menu bar or the tray.";

/// An event stream that sends `state` and stays open, as the server's does.
function events(state: unknown): Response {
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(new TextEncoder().encode(`data: ${JSON.stringify(state)}\n\n`));
    },
  });
  return new Response(body, { status: 200, headers: { "Content-Type": "text/event-stream" } });
}

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  sessionStorage.clear();
  history.replaceState(null, "", "/");
});

// jsdom has no Web Animations, which Designsystemet's elements ask for.
if (!("getAnimations" in document)) {
  Object.defineProperty(document, "getAnimations", { value: () => [] });
}

describe("App", () => {
  it("follows agentd again with the secret a new handoff brings", async () => {
    // A tab left open across a restart of the GUI, which made a secret of its own.
    sessionStorage.setItem("agentctl-secret", "old");
    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      const sent = new Headers(init?.headers).get("Authorization");
      if (path === "/api/v1/handoff") return Response.json({ secret: "new" });
      if (path === "/api/v1/events" && sent === "Bearer new") return events(empty);
      if (path === "/api/v1/events") return new Response("open agentctl from its tray icon", { status: 401 });
      return new Response("", { status: 404 });
    });
    vi.stubGlobal("fetch", fetch);

    render(<App />);
    expect(await screen.findByText(RESTARTED)).toBeTruthy();

    // The GUI opens the page in the same tab, with a handoff in the fragment.
    history.replaceState(null, "", "/#handoff=fresh");
    window.dispatchEvent(new HashChangeEvent("hashchange"));

    expect(await screen.findByText("Add your first agent")).toBeTruthy();
    await waitFor(() => expect(screen.queryByText(RESTARTED)).toBeNull());
    expect(fetch).toHaveBeenCalledWith("/api/v1/handoff", expect.anything());
  });
});
