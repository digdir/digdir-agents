import { ClipboardAddon, type IClipboardProvider } from "@xterm/addon-clipboard";
import { FitAddon } from "@xterm/addon-fit";
import { Unicode11Addon } from "@xterm/addon-unicode11";
import { WebLinksAddon } from "@xterm/addon-web-links";
import { WebglAddon } from "@xterm/addon-webgl";
import { Terminal } from "@xterm/xterm";
import "@xterm/xterm/css/xterm.css";
import { useEffect, useRef } from "react";

import { terminalAddress } from "./api";
import type { Ended } from "./ended";

/// Opens links in a new tab, but only web links: a program in the session decides what an OSC 8 link points at.
function openLink(_event: MouseEvent, uri: string) {
  try {
    const url = new URL(uri);
    if (url.protocol === "http:" || url.protocol === "https:") window.open(url.href, "_blank", "noopener,noreferrer");
  } catch {
    // Not a URL.
  }
}

/// Puts what a program copies with OSC 52 on the clipboard, whichever selection it names: tmux names none. It never
/// tells a program what the clipboard holds, since the program runs in a sandbox the clipboard should not reach.
const clipboard: IClipboardProvider = {
  readText: () => "",
  writeText: (_selection, text) => navigator.clipboard.writeText(text),
};

/// A session's terminal, attached while the component is mounted. Unmounting closes the connection, which detaches,
/// and the session keeps running. `attempt` attaches again when it changes.
export function SessionTerminal(props: { agent: string; session: string; attempt: number; onEnded: (ended: Ended) => void }) {
  const { agent, session, attempt, onEnded } = props;
  const element = useRef<HTMLDivElement>(null);
  const ended = useRef(onEnded);
  ended.current = onEnded;

  useEffect(() => {
    const container = element.current;
    if (container === null) return;
    const term = new Terminal({
      allowProposedApi: true,
      cursorBlink: true,
      fontFamily: 'ui-monospace, "SF Mono", Menlo, Consolas, "DejaVu Sans Mono", monospace',
      fontSize: 13,
      // Option types characters such as @ and { on many keyboards, so it stays Option. Option-click selects text even
      // while the program in the terminal takes the mouse.
      macOptionClickForcesSelection: true,
      linkHandler: { activate: openLink, allowNonHttpProtocols: false },
      scrollback: 5000,
      theme: { background: "#15181d", foreground: "#d7dde5", cursor: "#d7dde5", selectionBackground: "#3d5a80" },
    });
    const fitter = new FitAddon();
    term.loadAddon(fitter);
    term.loadAddon(new WebLinksAddon(openLink));
    term.loadAddon(new Unicode11Addon());
    term.unicode.activeVersion = "11";
    term.loadAddon(new ClipboardAddon(undefined, clipboard));
    term.open(container);
    try {
      const webgl = new WebglAddon();
      webgl.onContextLoss(() => webgl.dispose());
      term.loadAddon(webgl);
    } catch {
      // The DOM renderer draws instead.
    }
    if (container.clientWidth > 0) fitter.fit();
    term.focus();

    // Resuming an idle session takes a moment. tmux clears this when it draws.
    term.write("\x1b[2mAttaching…\x1b[0m");
    let socket: WebSocket | null = null;
    let closed = false;
    let over = false;
    const finish = (reason: Ended) => {
      if (over) return;
      over = true;
      ended.current(reason);
    };
    // Connecting on the next tick lets React's development double mount close the first terminal before it attaches.
    const connect = window.setTimeout(() => {
      terminalAddress(agent, session, term.cols, term.rows).then(
        (address) => {
          if (closed) return;
          const opened = new WebSocket(address);
          socket = opened;
          socket.binaryType = "arraybuffer";
          // The address carries the size from before it was asked for, and a resize meanwhile had nowhere to go.
          socket.onopen = () => opened.send(JSON.stringify({ cols: term.cols, rows: term.rows }));
          socket.onmessage = (event: MessageEvent<ArrayBuffer | string>) => {
            if (typeof event.data === "string") {
              const message = JSON.parse(event.data) as { ended?: Ended };
              if (message.ended !== undefined) finish(message.ended);
            } else {
              term.write(new Uint8Array(event.data));
            }
          };
          socket.onclose = () => {
            if (!closed) finish({ error: "The connection to agentctl closed." });
          };
        },
        (error: unknown) => finish({ error: error instanceof Error ? error.message : String(error) }),
      );
    }, 0);
    const send = (data: Uint8Array<ArrayBuffer> | string) => {
      if (socket?.readyState === WebSocket.OPEN) socket.send(data);
    };
    const encoder = new TextEncoder();
    const typed = term.onData((data) => send(encoder.encode(data)));
    // Older mouse reports are bytes that are not UTF-8.
    const binary = term.onBinary((data) => send(Uint8Array.from(data, (char) => char.charCodeAt(0))));
    const resized = term.onResize(({ cols, rows }) => send(JSON.stringify({ cols, rows })));

    let frame = 0;
    const observer = new ResizeObserver(() => {
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(() => {
        if (container.clientWidth > 0 && container.clientHeight > 0) fitter.fit();
      });
    });
    observer.observe(container);

    return () => {
      closed = true;
      observer.disconnect();
      cancelAnimationFrame(frame);
      typed.dispose();
      binary.dispose();
      resized.dispose();
      window.clearTimeout(connect);
      socket?.close();
      term.dispose();
    };
  }, [agent, session, attempt]);

  return <div className="terminal" ref={element} aria-label={`Terminal of ${session}`} />;
}
