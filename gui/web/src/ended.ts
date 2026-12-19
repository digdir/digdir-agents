/// How a terminal ended, as the server says.
export type Ended = { exited: number } | { detached: true } | { error: string };

/// How the terminal ended, as a person reads it.
export function describe(ended: Ended): string {
  // tmux exits with 0 when someone detaches it or its session ends.
  if ("exited" in ended && ended.exited === 0) return "The terminal closed.";
  if ("exited" in ended) return `The terminal closed with exit code ${ended.exited}.`;
  if ("detached" in ended) return "Detached. The session keeps running in the agent.";
  return `The terminal ended: ${ended.error}`;
}
