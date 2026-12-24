# bevy-fairy-genesia — a fork of bevy_fairy 0.12.0

A copy of the published `bevy_fairy` 0.12.0 source (from
`~/.cargo/registry/src/index.crates.io-*/bevy_fairy-0.12.0`), with two tools added so an agent
can start and stop the game it debugs instead of typing a launch command into a shell.

Nothing else was changed, and nothing here is part of the Genesia repository.

## What was added

- `launch` (`src/server/tools/launch.rs`, wired in `src/server/mcp_tools.rs`)
  - `exe`, `cwd` (default: the binary's folder), `args` (the game's own arguments, passed
    untouched), `env` (on top of the server's environment), `wait_ms` (default 2000, max 60000),
    `port` (default: this server's BRP port).
  - Starts the process **detached**: `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP`, stdin null,
    stdout/stderr to `%LOCALAPPDATA%\bevy-fairy-genesia\launch-logs\launch-<unix_ms>-<exe>.log`.
    The game keeps running after the call and after the MCP server exits.
  - Polls `bevy_fairy/status` on the port and answers `{pid, port, ready, frame, instance, alive,
    waited_ms, exe, cwd, args, env, log, message}` as soon as the game is ready.
  - A port that already answers (or has a listener, via `netstat -ano`) is **never** launched
    over: the reply is a refusal carrying the pid already listening there.
  - A missing `exe` or `cwd` is a refusal with the reason and nothing started.
- `kill`
  - `pid`, `force` (default false), `quit_first` (default true), `port`.
  - Only closes a pid this server started; another session's pid is refused with the pids it did
    start, unless `force: true`. Never closes the MCP server itself.
  - Asks the game to `bevy_fairy/quit` first (clean shutdown, saves kept), then terminates, and
    reports `{pid, name, killed, exited, how, message}`.

Supporting change: `BrpClient::port()` in `src/server/brp_client.rs`, so `launch` defaults to the
port this server talks to.

## Build and install

```
cargo build --release --no-default-features --features server
cargo install --path . --root D:/Projet/outils/bevy-fairy-genesia/install \
    --target-dir target --no-default-features --features server
```

`--no-default-features --features server` is deliberate: the MCP server does not link the Bevy
plugin, so this skips the ~700-crate Bevy build entirely (about 4 minutes cold, 35 s once the
dependencies are warm). `--target-dir target` makes `cargo install` reuse the build instead of
starting from scratch in its own temporary target directory.

Result: `D:\Projet\outils\bevy-fairy-genesia\install\bin\bevy-fairy.exe` (the original
`~/.cargo/bin/bevy-fairy.exe` is untouched).

## Testing it by hand

An MCP client is required, or a stdio script. The shortest check is the tool list:

```
printf '%s\n' \
 '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"probe","version":"1"}}}' \
 '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
 '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
 | D:/Projet/outils/bevy-fairy-genesia/install/bin/bevy-fairy.exe --stdio
```

The list must include `launch` and `kill`. Then a real launch, in an MCP client:

```json
{"name": "launch", "arguments": {
  "exe": "D:/Projet/CODE/Projet_Jeux/Projet_Procedural/Genesia2/target/debug/genesia.exe",
  "args": ["--sujet", "wt-exemple", "--test", "..."],
  "env": {"GENESIA_AGENT": "1", "GENESIA_BRP_PORT": "15702"},
  "wait_ms": 5000
}}
```

and `{"name": "kill", "arguments": {"pid": <the pid launch returned>}}`.
