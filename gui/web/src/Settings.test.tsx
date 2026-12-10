import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { SettingsView } from "./generated/SettingsView";
import { Settings } from "./Settings";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

// jsdom has no Web Animations, which Designsystemet's elements ask for.
if (!("getAnimations" in document)) {
  Object.defineProperty(document, "getAnimations", { value: () => [] });
}

const offering = (version: string): SettingsView => ({
  version: "v1.0.0",
  home: "/home/someone/.agent",
  startAtLogin: false,
  update: { state: "available", version, failed: null },
});

describe("Settings", () => {
  it("shows the offer there is now when the GUI refuses one another tab replaced", async () => {
    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === "/api/v1/update") {
        expect(JSON.parse(String(init?.body))).toEqual({ version: "v2.0.0" });
        return Response.json({ error: "agentctl v3.0.0 is available now.", code: null }, { status: 422 });
      }
      if (path === "/api/v1/settings") return Response.json(offering("v3.0.0"));
      return new Response("", { status: 404 });
    });
    vi.stubGlobal("fetch", fetch);
    const onChange = vi.fn();
    const shell = { go: vi.fn(), notify: vi.fn() };

    render(<Settings settings={offering("v2.0.0")} onChange={onChange} shell={shell} />);
    fireEvent.click(screen.getByRole("button", { name: "Update now" }));

    await waitFor(() => expect(onChange).toHaveBeenCalledWith(offering("v3.0.0")));
    expect(shell.notify).toHaveBeenCalledWith({ text: "agentctl v3.0.0 is available now.", failed: true });
  });
});
