# agent-gui

agentctl's GUI, for people who would rather not use a terminal. `agent-gui` serves a page on `127.0.0.1` and keeps an
icon in the menu bar or the tray that opens it in the default browser. One `agent-gui` serves each agentd home, and
starting another opens the first one's page.

The page is React in `web/`. A release build carries it, and a debug build reads it from `web/dist`, so `cargo build`
never needs npm. Without a built page, the server says how to build it.

[`src/security.rs`](src/security.rs) explains why the page needs a secret, why the GUI opens it with a handoff the
page trades for that secret, and why the secret travels in a header rather than a cookie.

## Running it from a checkout

Build `agentd` and `agentctl` beside it, and the page:

```sh
cargo build -p agent --bins -p agent-gui
(cd gui/web && npm ci && npm run build)
./target/debug/agent-gui --home /tmp/agui
```

`--home` keeps it apart from your own agents. Keep the path short, since agentd's socket lives in it and macOS limits a
socket's path to 104 bytes.

To change the page with hot reload, start the server on a fixed port that trusts Vite's origin, run Vite, and open the
second address the server prints within a minute. Running the same `agent-gui` command again prints another address,
since each one opens the page once:

```sh
./target/debug/agent-gui --home /tmp/agui --port 7878 --dev-origin http://localhost:5173
(cd gui/web && npm run dev)
```

## The page's types

The page's types for what the server sends are generated from the server's Rust with `ts-rs` into
`web/src/generated/`, whenever `cargo test -p agent-gui` runs. Commit them with the Rust change. `make test` type-checks
the page against them and runs its tests.
