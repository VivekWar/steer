# steer

You make the decisions. Claude Code does the typing.

steer is a Claude Code plugin and a small localhost dashboard. When Claude reaches a choice it would usually make for you (a library, a data model, a file layout, a name, an error-handling strategy), it asks you in the dashboard instead, with real options and their trade-offs, and waits. Before it touches files, it shows you every file it plans to create, change or delete, what each file is for, and what will change. You approve, exclude files, or send the plan back.

Your answers are written to `.decisions/log.md` in the project, so you can look back on why things are the way they are, and Claude reads that log before asking anything new. A file map on the right shows what every file in the project is for.

- **One binary, about 1 MB.** Written in Rust, one dependency (`serde_json`). About 3 MB of RAM per process and no CPU while idle.
- **Runs everywhere.** Prebuilt for macOS (Apple Silicon and Intel), Linux (x64 and arm64) and Windows (x64).
- **Local only.** It listens on `127.0.0.1`, rejects requests from other sites, and has no accounts, telemetry or network calls. The only exception is downloading its own binary once.

## How it works

```
 Claude Code ──(MCP, stdio)──▶ steer mcp ──┐
      │                                    │  HTTP on 127.0.0.1:4777
      └──(hooks, every event)──▶ steer hook ┼──────────▶ steer serve ◀──── your browser
                                           │            (dashboard)
                                           └─ waits for your answer, returns it to Claude
```

- `steer mcp` gives Claude four tools: `ask_decision`, `propose_changes`, `describe_files` and `open_dashboard`. The first two block until you answer in the browser.
- `steer hook` runs on Claude Code hook events. It streams prompts, edits, commands and notifications to the Activity tab. It never blocks Claude, and it fails silently if the dashboard is down.
- `steer serve` is the dashboard. It starts by itself the first time Claude needs it, and stops after an hour with nothing to do.
- At session start, Claude receives a short policy: never silently choose between reasonable options, propose before editing, describe new files, and read the decision log first. If Claude tries the built-in terminal question tool, it is redirected to the dashboard.

steer does **not** gate file edits or shell commands. Those still go through Claude Code's normal permission prompts in the terminal. When Claude Code is waiting on one, the dashboard tells you.

## Install

In Claude Code:

```
/plugin marketplace add VivekWar/steer
```

```
/plugin install steer@steer
```

Restart Claude Code. On the first session, the plugin downloads the right binary for your machine (about 1 MB) into `~/.steer/bin/`. Your browser opens on `http://127.0.0.1:4777` the first time Claude asks you something. Open it any time with `/steer:open`.

Needs `curl` or `wget` for that one download. On Windows, Claude Code's usual Git for Windows install provides `sh` and `curl`.

## Use

| You type | What happens |
| --- | --- |
| `/steer:plan add login with sessions` | Claude explores, asks you every open design decision one at a time, then proposes the file plan. Nothing is written until you approve. |
| `/steer:map` | Claude drafts a one-line purpose for every undescribed file. You can correct any of them in the Files pane. |
| `/steer:open` | Opens the dashboard. |
| anything else | Works as normal. Claude still asks when it reaches a real choice. |

Keyboard in the dashboard: `1`–`6` pick an option, `⌘/Ctrl+Enter` submits, `i` `a` `d` switch tabs, `[` `]` switch projects, `/` filters files, `?` lists all shortcuts.

On each question you can:

- pick one or more options, or answer in your own words;
- add a **Why**, which goes into the log;
- reveal Claude's own pick. It stays hidden until you ask, so you think first, and the log records whether you looked.

## What it writes

In each project, in `.decisions/` (commit it if you like):

| File | Contents |
| --- | --- |
| `log.md` | Every decision and plan, readable. Claude reads it before asking. Edit it freely. |
| `decisions.jsonl` | The same records as JSON, used by the Decisions tab. |
| `filemap.json` | One-line purpose per file, and whether you or Claude wrote it. Claude never overwrites yours. |

In `~/.steer/`: the downloaded binary, the list of projects the dashboard has seen, and `server.log`.

The activity feed lives only in memory.

## Settings

Set these as environment variables before starting Claude Code:

| Variable | Default | Effect |
| --- | --- | --- |
| `STEER_PORT` | `4777` | Dashboard port. |
| `STEER_NO_BROWSER` | off | `1` stops steer from opening the browser by itself. |
| `STEER_IDLE_MINUTES` | `60` | Stop the dashboard after this long unused. `0` keeps it running. |
| `STEER_TERMINAL_QUESTIONS` | off | `1` lets Claude's built-in terminal questions through instead of redirecting them. |
| `STEER_HOME` | `~/.steer` | Where steer keeps its own files. |
| `STEER_BIN` | | Path to a steer binary to use instead of downloading one. |

If Claude Code ever gives up waiting on a question you left open for a very long time, raise its MCP tool timeout, for example `MCP_TOOL_TIMEOUT=86400000` (24 h).

## Limits, honestly

- The "ask, don't assume" behaviour is an instruction Claude follows, not a hard lock. It is good at it, but it can still make a small call on its own. If it does, tell it. The policy text is in `src/util.rs` (`POLICY`).
- The Files pane lists files tracked or untracked-but-not-ignored by git. In projects without git, it walks the folder and skips the usual build and dependency folders. It shows at most 20,000 files.
- Windows builds compile and type-check in CI, but have had less real-world use than macOS and Linux.

## Build from source

```bash
cargo build --release
```

Then point the plugin at your build:

```bash
export STEER_BIN="$PWD/target/release/steer"
```

You can also install the plugin from your local clone: `/plugin marketplace add /path/to/steer`.

To publish a release, set the same version in `Cargo.toml`, `plugin/VERSION`, `plugin/.claude-plugin/plugin.json` and `.claude-plugin/marketplace.json`, then push a tag `vX.Y.Z`. The release workflow builds all five platforms.

## Project layout

| Path | What it is for |
| --- | --- |
| `src/main.rs` | Command-line entry point; routes `serve`, `mcp`, `hook`, `open`, `status`, `stop`. |
| `src/server.rs` | The dashboard server: HTTP routes, live updates (SSE), pending questions, activity feed, file listing. |
| `src/mcp.rs` | MCP server over stdio; defines Claude's tools and waits for your answers. |
| `src/hook.rs` | Hook handler; forwards Claude Code events and injects the policy at session start. |
| `src/store.rs` | Reads and writes `.decisions/` files and the project registry. |
| `src/http.rs` | Minimal HTTP/1.1 server parsing and client, on the standard library. |
| `src/util.rs` | Policy text, config, paths, time formatting, starting the server, opening the browser. |
| `ui/` | The dashboard: `index.html`, `app.css`, `app.js` (no framework), embedded into the binary. |
| `plugin/` | The Claude Code plugin: manifest, MCP config, hooks, slash commands, launcher script. |
| `plugin/bin/steer` | Launcher; picks or downloads the binary for this OS and CPU. |
| `.claude-plugin/marketplace.json` | Lets `/plugin marketplace add` install the plugin from this repo. |
| `.github/workflows/` | CI on three OSes, and the release build for five platforms. |

## License

MIT
