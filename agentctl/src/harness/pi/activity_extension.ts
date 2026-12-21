import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import http from "node:http";
import https from "node:https";

__REPORTER__
// Pi does not wait for every handler, so reports queue to reach the platform in the order they
// were made, retries included. They are best effort: a failure must never disturb the conversation.
let reports: Promise<void> = Promise.resolve();
function send(hook: Record<string, unknown>, retry: boolean, fields: Record<string, string> = {}): Promise<void> {
  reports = reports.then(() => report({ hook, ...fields }, retry)).catch(() => {});
  return reports;
}

// Reports name the Pi event they come from, and agentd decides what each means. Those a caller waits
// for (start, readiness, a turn's end and a dialog) are retried.
export default function (pi: any): void {
  // Whether a user turn started and the run has not settled yet. Only then does settling report a
  // turn end, so a run an extension started cannot advance the session's turns.
  let running = false;

  pi.on("session_start", async (event: any, ctx: any) => {
    const nativeSessionId = ctx.sessionManager.getSessionId();
    if (typeof nativeSessionId !== "string" || nativeSessionId === "") return;
    const fields: Record<string, string> = { nativeSessionId };
    const transcriptPath = ctx.sessionManager.getSessionFile();
    if (typeof transcriptPath === "string" && transcriptPath !== "") fields.transcriptPath = transcriptPath;
    const started = send({ name: "session_start", source: String(event.reason ?? "") }, true, fields);
    // Pi now waits for input unless a first prompt starts a run, which reports after this.
    await (running ? started : send({ name: "input_ready" }, true));
  });

  pi.on("before_agent_start", async (event: any) => {
    // Runs that custom extension messages start are not operator turns.
    if (event.messageType !== "user") return;
    running = true;
    await send({ name: "before_agent_start" }, false);
  });

  // Fires once Pi will not continue by itself: after retries, compaction and queued follow-ups.
  // Escape lands here too, with `aborted` set.
  pi.on("agent_settled", async (event: any) => {
    if (!running) return;
    running = false;
    await send({ name: "agent_settled", aborted: event.aborted === true }, true);
  });

  // Pi asks for no approvals itself; an extension dialog is the only way it blocks on the operator.
  pi.on("ui_prompt_start", async () => {
    await send({ name: "ui_prompt_start" }, true);
  });
  pi.on("ui_prompt_end", async () => {
    await send({ name: "ui_prompt_end" }, false);
  });
}
