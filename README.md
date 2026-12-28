<div align="center">

# 💤 mcp-nap

**MCP servers that sleep until a tool is really called**

[![CI](https://github.com/ursaloper/mcp-nap/actions/workflows/ci.yml/badge.svg)](https://github.com/ursaloper/mcp-nap/actions/workflows/ci.yml)
[![Rust](https://img.shields.io/badge/Rust-1.85%2B-CE422B?logo=rust&logoColor=white)](https://www.rust-lang.org)
[![MCP](https://img.shields.io/badge/MCP-stdio-1f6feb)](https://modelcontextprotocol.io)
[![Platform](https://img.shields.io/badge/platform-Linux-FCC624?logo=linux&logoColor=black)](#limits)
[![License: MIT](https://img.shields.io/badge/license-MIT-2ea44f)](LICENSE)

[Install](#install) · [Usage](#usage) · [How it works](#how-it-works) · [Limits](#limits)

</div>

Claude Code starts every stdio MCP server in every session, even when the session never calls it. Ten sessions with five servers keep fifty servers in memory.

`mcp-nap` is a small program that stands in front of a server. It answers the opening questions of a session from a saved copy, so Claude sees all the tools at once. The server itself starts on the first real call and stops when it has nothing to do.

| Server | Tools | Memory, direct | Memory, asleep | Tool list, direct | Tool list, asleep |
| :-- | --: | --: | --: | --: | --: |
| Reaper MCP | 181 | 118 MB | **1.5 MB** | 978 ms | **6 ms** |
| [colab-mcp](https://github.com/googlecolab/colab-mcp) | 1 | 87 MB | **0.7 MB** | 1772 ms | **1 ms** |

<sub>Memory of one session (PSS) and the time until the client has the tool list. Ubuntu 26.04, December 2026.</sub>

## Install

With Rust 1.85 or newer:

```bash
cargo install --locked --git https://github.com/ursaloper/mcp-nap --tag v0.1.3
```

With Docker and no Rust, as one static file of 0.7 MB:

```bash
git clone https://github.com/ursaloper/mcp-nap
cd mcp-nap
./build.sh
install -D bin/mcp-nap ~/.local/bin/mcp-nap
```

## Usage

Put `mcp-nap <idle minutes>` before the command of the server:

```bash
claude mcp add my-server -- mcp-nap 15 npx -y my-mcp-server
```

The same in `.mcp.json`:

```diff
 {
   "mcpServers": {
     "my-server": {
-      "command": "npx",
-      "args": ["-y", "my-mcp-server"]
+      "command": "mcp-nap",
+      "args": ["15", "npx", "-y", "my-mcp-server"]
     }
   }
 }
```

Run `claude mcp list` to check that the server is connected. Sessions that are already open keep the old command until a restart.

### Which idle time to choose

| Server | Idle minutes |
| :-- | :-- |
| Every call stands alone: search, issue trackers, HTTP APIs | `15` |
| It remembers something between calls: a browser, a login, an open connection | `0`, once started it runs until the session ends |

Fractions work too: `0.5` is 30 seconds.

## How it works

```mermaid
sequenceDiagram
    participant C as Claude Code
    participant N as mcp-nap
    participant S as MCP server
    C->>N: initialize, tools/list
    N-->>C: saved answers
    Note over S: not running
    C->>N: tools/call
    N->>S: start, refresh the saved answers
    N->>S: tools/call
    S-->>C: result
    Note over S: no work for 15 minutes
    N->>S: stop
    C->>N: tools/call
    N->>S: start again
```

- **First session.** The server starts once, `mcp-nap` saves its greeting and its lists of tools, prompts and resources, then stops it.
- **Working server.** Messages pass in both directions unchanged, only `ping` is answered by `mcp-nap` itself. A server with an unanswered request is never stopped for being idle.
- **Crash.** Every open request gets an error with the exit status, the next call starts the server again.
- **Stop.** The whole process group gets SIGTERM, then SIGKILL, so the real server behind `npx` or `uvx` goes too.

The saved answers live in `~/.cache/mcp-nap`, or in `$XDG_CACHE_HOME/mcp-nap`. Each start of the server refreshes them. Delete the folder to begin from zero.

## Limits

- Linux only, stdio servers only. Tested with Claude Code 2.1.358, other MCP clients have not been tested.
- After an update of a server, new tools appear in the session after its next start.
- Saved answers belong to a command. If the command names a file in the current folder, like `node server.js`, each folder has its own copy.
- Two entries with the same command and different environment variables share one copy. If their tools differ, make the commands differ: `mcp-nap 15 env PROFILE=work npx -y my-mcp-server`.
- A server that returns no tools is not saved and starts at the beginning of every session.

## Development

```bash
cargo build --release
pip install pytest
MCP_NAP_BINARY="$PWD/target/release/mcp-nap" pytest tests
```

The tests run the real binary against a small fake server.

## License

[MIT](LICENSE)
