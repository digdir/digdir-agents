# Streams through agentd

`agentd` runs everything a client opens in an agent and relays it over the Control API. That covers terminals, such
as `agentctl attach`, `agentctl exec -it`, the TUI's attach and shell, and sign-ins. It covers commands without a
terminal, as `agentctl exec` runs them. And it covers connections to ports in the agent's guest, which `agentctl
port-forward`, SSH and VNC use. A client needs nothing but the Control API socket.

## Why

- **A client should not need to know the sandbox.** Reaching into Microsandbox takes the sandbox's Provider
  assignment, the path of `agentd`'s home and the Provider linked into the client, and opens `agentd`'s Microsandbox
  state from a second process. The Control API is meant to be the whole contract between a client and `agentd`, and
  for a client on another machine ([#278](https://github.com/digdir/digdir-agents/issues/278)) it is the only one.
- **A Provider is supported once.** `agentd` already opens sandboxes for everything else, so a second Provider needs no
  change in any client, the web GUI's server among them.
- **Leaving needs no keys.** A browser tab that closes, a process that gets killed, or a TUI that wants its screen
  back has no keys to send. With `agentd` running the program or holding the connection, closing the client's
  connection is enough.
- **A credential stays in agentd.** A sign-in's credential goes from the sign-in's sandbox to `agentd`, which keeps it,
  without passing through the client.

## How a stream crosses the Control API

The Control API is JSON-RPC, one JSON object per line, and a client opens a connection per call. A call that opens a
stream turns its own connection into that stream, of a kind its method decides. `agentd` starts what the call asks for
and answers with an ordinary JSON-RPC response. From then on the connection carries the stream both ways until it
closes. A refusal, such as a session that is archived or a port nothing listens on, is an ordinary JSON-RPC error, and
the connection stays JSON.

This fits how the Control API already works. A client keeps a connection open for as long as what it asked for lives,
as `Client::run` does for an ephemeral agent with its `AgentLease`. The server serves each connection in its own loop,
so handing it to a relay after one response changes nothing else. And closing the connection is the one thing every
client does, however it ends.

Two alternatives were weighed. JSON-RPC notifications would grow every byte by a third in base64 and need the server
to send messages it never sends today. A second connection, redeemed with a ticket from a first call, would add a round
trip and a ticket store. With the call's own connection, the stream is allowed by whatever allowed the call, and there
is no ticket to hold or leak.

Each stream takes a connection of its own, and nothing carries several over one. Locally a connection is cheap, and
the budgets below keep their number under what `agentd` accepts. For a client on another machine each would cost its
own setup and handshake over the network, and a browser opens half a dozen through one forward. Carrying several
streams over one connection is the transport's job, below JSON-RPC, as HTTP/2 and QUIC do it, so it can come with such
a transport without changing the methods or the frames.

Both ends read past the response line: the stream can follow it at once, so neither drops what its buffered reader
holds.

| Method | Opens | Kind |
| --- | --- | --- |
| `sessions.v1.attach` | A tmux client of a session, at the client's size. The result is the `Session`, so a client can title its window | terminal |
| `agents.v1.terminal` | A command of its own in a terminal, such as a shell | terminal |
| `agents.v1.exec` | A command without a terminal, with standard input when the client asks for it | execution |
| `authentication.v1.signIn` | A sign-in's program in a terminal, which ends with what `agentd` kept | terminal |
| `authentication.v1.deviceSignIn` | A sign-in to a GitHub App that `agentd` runs itself, in a terminal, which ends with what `agentd` kept | terminal |
| `agents.v1.dial` | A connection to a port on the guest's loopback interface | bytes |

### Frames

A terminal and an execution are both a program, and carry frames. Each frame is one type byte, a 32-bit big-endian
payload length, and the payload. Output is arbitrary bytes that can end in the middle of a UTF-8 character, so it
travels as it is, unencoded. A frame's payload is at most 64 KiB, and `agentd` splits larger output. `agentd` never
interprets the output, which comes from the untrusted sandbox. It only cuts it into frames.

| Type | From | Payload | Taken by | Meaning |
| --- | --- | --- | --- | --- |
| `input` | client | bytes | a terminal, an execution with input | Bytes typed or pasted, or read from standard input |
| `resize` | client | rows and columns, each a big-endian `u16` | a terminal | The client's terminal changed size |
| `detach` | client | none | a terminal | The client is leaving and wants the terminal reset first |
| `end of input` | client | none | an execution with input | Standard input ended |
| `output` | `agentd` | bytes | | What the program drew, or wrote to standard output. An empty one shows nothing, as below |
| `error output` | `agentd` | bytes | | What an execution wrote to standard error. A terminal mixes it into its output |
| `ended` | `agentd` | JSON with one field: `exited`, `detached`, `error`, `signedIn` or `notKept` | | The last frame `agentd` sends |

After `ended`, `agentd` reads and drops what the client still sends until the client closes, for at most two seconds,
so a client closes once it has read `ended`. A command can exit with its input still on the way, and a connection
closed with input unread is reset, which on Windows drops what the client has not read yet, `ended` included.

A frame the program does not take ends the stream with an `error` that names the frame, since what the client meant by
it cannot be done. A plain byte stream, as `docker attach` uses with a TTY, would need side channels for the size, the
end of input, standard error and the exit status. Framing keeps everything on the one connection.

### Bytes

A connection to a port carries no frames. After the response, the client's bytes go to the guest's port and the
port's bytes come back, as they are. When one side stops sending, the other sees the end of its input, as TCP passes
it on, and the stream ends once both have. Closing the client's connection closes the guest's.

`agentctl port-forward` keeps its local listener and makes one call per connection it accepts, so a browser's many
connections each get their own. `agentctl ssh-proxy` and `vnc-proxy` make one call each.

## Terminals

`sessions.v1.attach` starts a tmux client in the sandbox as a terminal Execution at the client's size. Attaching never
creates a session. That stays with `sessions.v1.ensure`, which takes the harness, model and initial prompt, so a
client that may create one calls it first, and a client that only shows sessions needs none of that. Attaching does
resume an Idle session and wait for a Resuming one, as `sessions.v1.prompt` does, so a session that went Idle between
the two calls is no error.

`agents.v1.terminal` takes a command, which gets the environment and folder every command in the sandbox gets, with
the request's own over them.

Each attachment has its own tmux client, so tmux does what it does for several clients: it redraws the whole screen
for a new one and keeps each client's size.

| | How it travels |
| --- | --- |
| Input | An `input` frame is written to the Execution. Microsandbox applies backpressure there, so a fast paste waits rather than piles up. Input and output each wait on their own, so a program that takes no input while it draws still draws. A program that leaves 64 KiB of input untaken for five seconds loses the input that follows, as with a terminal whose input buffer is full, so a client behind that input can still detach. |
| Resize | A `resize` frame resizes the Execution's terminal. The size in the request is the Execution's initial size, so the first screen is drawn at the right size. |
| Output | The Execution's output becomes `output` frames. `agentd` stops reading it while a write to a slow client waits, which pushes back on the Execution. A client that stops reading still gets detached when `agentd` stops. |
| Exit | The Execution's exit becomes `ended` with the exit code. A tmux client exits when someone detaches it with `Ctrl-b d` or when the session ends. |

### Detaching

A client detaches by sending `detach` or by closing the connection. Either way `agentd` asks the Execution to
terminate, which sends `SIGTERM`, and kills it if it is still running two seconds later. A sandbox that does not answer
either request holds up neither, so the stream still ends and frees its place under the budgets.

For a session that is enough, because of how tmux handles signals. tmux's client answers `SIGTERM` while attached by
telling the server it is leaving and exiting. The server drops that client and keeps the session. It is the same as
`Ctrl-b d`, except that it needs no keys. tmux's client exits with code 1 after `SIGTERM`, and `agentd` reports that
as detached, since it asked for it. The real-tmux test in `tests/tmux_scrollback.mjs` checks this.

`detach` exists alongside closing because a client that keeps its terminal wants it put back. When tmux exits on
`SIGTERM` it writes the sequences that leave the alternate screen and turn off the modes it set. A client that sends
`detach` gets those as `output`, then `ended` with `{"detached": true}`. A client that just closes, such as a closed
browser tab or a killed `agentctl`, needs none of that.

For a terminal that is not a session's there is nothing to keep. An interactive shell ignores `SIGTERM`, so the kill
is what ends it.

### Several clients on one session

Each client has its own tmux client, so they see the same session at their own sizes. tmux's `window-size` option,
`latest` by default, sizes the window for the client that typed last. tmux's `session_attached` counts `agentd`'s
tmux clients like any other, so the idle timeout and the upgrade check work from it unchanged, and still see a person
who runs `tmux attach` over SSH.

## Commands without a terminal

`agents.v1.exec` runs a command as an Execution without a terminal, so its standard output and error stay apart, as
`output` and `error output`. With `input` in the request, the command reads standard input from the client's `input`
frames until `end of input`. Without it, the command reads none, so it never waits for input nobody gives.

Input to a command is a file or a pipe, of which no byte may go missing, so it only ever pushes back on the client,
however long the command leaves it untaken. Closing the connection ends the command, as detaching ends a terminal's
program. While the command leaves its input untaken, `agentd` reads none of the client's frames, and the client's
close waits behind the input it sent. So after five seconds of that, and every five seconds after, `agentd` sends an
empty `output` frame, which fails once the client has gone.

## Sign-ins

A sign-in runs a program that signs in to a service, such as `claude setup-token` or `gh auth login`, in a short-lived
agent whose image has it, so the host needs none of these programs. `agentd` keeps the credential it signs in to.
`agent::client::sign_in` takes the client's side of the steps below, and leaves the client to show the terminal and
open the pages.

1. The client runs the sign-in's agent with `authentication.v1.signInAgent` and waits until it is ready. The agent is
   ephemeral, so it is deleted with everything in it once the client's connection for it closes. A sign-in in it holds
   it until `agentd` has kept the credential, so a client that leaves once the program has signed in loses nothing.
2. The client calls `authentication.v1.signIn` with that agent and what to keep: a harness's login, or a GitHub login.
   What to keep decides the sign-in, and `agentd` refuses an agent that was not run from that sign-in's definition.
3. The program runs in a terminal relayed to the client, which opens each sign-in page it shows in the person's
   browser. Only the pages the sign-in names as its own open.
4. When the program exits signed in, `agentd` reads the credential from a file it left or, for a sign-in that leaves
   none, from the end of what it showed. That is the only time it keeps what a sign-in shows, and it keeps only the
   last megabyte, so a sign-in left open while it redraws costs no more. `agentd` keeps the credential as the login,
   and wakes the agents that use it. The stream ends with `signedIn` and what `agentd` kept, without
   the credential. When `agentd` cannot keep it, the stream ends with `notKept` and why, so the client can say that the
   service may have issued a credential that nobody holds.

A sign-in to a GitHub App runs in `agentd` itself, with `authentication.v1.deviceSignIn`, and needs no agent. The
app's device flow is two plain HTTP calls with no client secret, so there is no program to keep off the host. `agentd`
shows the one-time code and GitHub's device page in the terminal, the client opens only that page, and the token goes
from GitHub to `agentd`. The stream ends as above. It ends with `notKept` once `agentd` has a token to keep, and with an
`error` before that, which says itself where to revoke a token GitHub may have issued. `agentd` limits how many run at
once, since each polls GitHub until the person approves it or its code expires.

The client never needs the credential, so a person confirms in the sign-in itself whatever only they can tell, such
as whom a GitHub token acts as. A program that prints its credential on screen, as `claude setup-token` does, still
shows it to the person at the terminal. The client keeps only the end of what the sign-in showed, to find its links in,
and both ends keep it in memory they zero once done.

## Connections to ports

`agentctl port-forward` resolves its agent once, when it starts, and its calls name that agent's sandbox, which
`agentd` checks. An agent deleted and made again under the same name is another sandbox, so a forward never reaches
it.

A call names what it connects to by its kind, as `{"tcp":{"port":22}}`, rather than by a bare port. Peers on other
machines need the same protocol version to talk, and they don't upgrade together, so a kind added later, such as a
Unix socket in the guest, should not need a new version. An `agentd` that doesn't know a kind refuses the call and
names it.

`agentd` keeps one guest dialer per sandbox, whose one connection to the sandbox carries every connection to its ports.
A sandbox whose runtime restarted no longer answers its old dialer, so a connection that fails through the kept dialer
is tried once more through a new one, which replaces it once it connects.

## Limits and where relays run

Streams share two limits with everything else. `agentd` serves at most 128 connections and stops accepting more, so a
GUI or a browser with many connections open could keep `agentctl` from reaching it at all. Microsandbox admits at most
128 Executions per sandbox by default and refuses the next one, and `agentd`'s own Executions, which observe sessions
and deliver prompts, count against that too.

So `agentd` gives each kind a budget of its own, per agent and in all, and refuses the next stream with an error that
names it. Terminals and commands hold an Execution each. Connections to ports hold none, and a browser keeps up to six
open to each port it loads a page from, even while idle, so their budget leaves room for a few such ports beside SSH
and VNC. Together the budgets leave room under the 128 connections for the CLI and the reconcilers. The numbers are in
`control_api/streams.rs`.

Every byte of a stream passes through `agentd`, which runs on one thread with the reconcilers. Relays stay on that
thread: port forwards through `agentd` move about as much as the client's own connection into the sandbox did, and
other calls stay responsive while they run. That holds because `agentd`'s Unix socket buffers are larger than macOS's
8 KiB default, which otherwise halves what a client sends.

## When agentd stops

A stream lives in `agentd`, so it ends when `agentd` does.

An upgrade refuses to start while a stream is open whose program would end with `agentd` and that nothing starts
again: a terminal of its own, a command or a sign-in. The person would lose it, and a sign-in the credential it is
signing in to. A sign-in holds it back until `agentd` has kept its credential, even when its client has left. A session's terminal holds no upgrade back by itself, since the session's attached client does: after
an upgrade `agentd` relaunches every quiescent session so that its harness runs with the new hooks, which would restart
the harness under the person using it. A connection to a port holds none back either. The server in the guest
outlives `agentd`, and `agentctl port-forward`, `ssh` and VNC clients connect again. `agentd` also refuses new streams
while it prepares for an upgrade, as it refuses other changes.

When `agentd` shuts down for another reason, it detaches every terminal so the sessions stay, and sends `ended` with
an error saying it is stopping. When it crashes, Microsandbox ends its Executions for it: the guest kills the process
group of every Execution whose host connection closed. tmux drops those clients, so no tmux client outlives `agentd`
to keep a session from idling. The tmux server runs in a session of its own, so the kill does not reach it.

A program that is not a session's ends with `agentd`, since it is the Execution, and so does a connection to a port.
`agentctl port-forward` keeps listening, and the next connection it accepts makes its call once `agentd` is back.

A client that attaches with `agent::client::attach_session`, as `agentctl attach` and the TUI do, attaches again when
an attachment ends because `agentd` stopped, once `agentd` answers again. It waits 30 seconds for it, and then starts
it. tmux redraws the screen, so the person sees a flicker rather
than losing the session. Against an `agentd` from another build they say why instead.

## A client from another build

The Control API takes only a client of the same protocol and build (`DaemonInfo::require_compatible`), and the frames
are part of the protocol. Nothing negotiates frame types, because a change to them is a change to the protocol, and
gets a new protocol version. A client still running from before an upgrade finds the new `agentd` incompatible when
it tries to attach again, and asks the person to start it again.

## On Windows

The relay passes the local terminal's input to the program as it is, so mouse reports, keys with modifiers and pastes
arrive as the terminal sent them, with nothing in between that knows only some keys. A Windows console sends such
bytes only in its virtual terminal input mode, so the relay turns that on while it runs. It reads the console's input
records rather than its bytes, because a size change reaches it only as a record. It leaves Quick Edit as it was: the
console sends the mouse to a program that asks for it either way, and otherwise keeps selecting and pasting with it.
The relay puts the console's mode back as it found it when it ends.

The Sandbox SDK keeps its own terminal attach, since a program that embeds the SDK and owns its terminal still needs
it.
