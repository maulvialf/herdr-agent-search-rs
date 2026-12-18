# herdr agent-search (Rust port)

A Herdr mod: press Ctrl+K to see your agents (the ones waiting on you first), filter them by name,
and search what every Claude Code, Codex and OpenCode agent said, on this machine and on every
machine connected to Herdr. Enter jumps to the agent. Closed Claude Code sessions on the Mac that
runs Herdr are searched too, and Enter resumes one in a new space.

This is a port of **[rozium/herdr-agent-search](https://github.com/rozium/herdr-agent-search)**
(MIT, by rozium, based on commit `6343814`). The UI (`mod/main.js`, `mod/mod.json`) is the
original, plus the History section. The transcript search, which was `search.py` (Python plus ripgrep), is now one native
binary, `agent-search`, written in Rust.

![search](docs/search.png)

### History: closed Claude Code sessions

Below the live agents, the popup lists **History**: closed Claude Code sessions on the Mac that
runs the Herdr app whose transcript holds the query. Each row shows the project folder, the session
title, the hit count, how long ago the session was last written, and the newest matching message.
Enter (or a click) opens a **new space** named after the project folder, in the session's original
folder, running `claude --resume <session-id>`. The command is the `run` argv that Herdr's
`knownAgents()` reports for Claude Code (falls back to `claude`), plus `--resume <id>`. Claude finds
a session by the folder it was started in, so a session whose folder was deleted shows
"folder no longer exists" and is not started.

- Only top-level transcripts count: `~/.claude/projects/<project>/<session>.jsonl`. Sub-agent
  transcripts (`<session>/subagents/...`) and other nested files are skipped.
- Sessions that are still running are left out: those of live Herdr agents, and those listed in
  `~/.claude/sessions/<pid>.json` with a live pid.
- Matching is the same as for live Claude agents (same prefilter, same record fields, same counts
  and snippets).
- Title: the newest `custom-title` record, else the newest `ai-title`, else an old-style `summary`,
  else the first message the person typed (80 characters), else the start of the session id. Title
  records are read from at most the last 2 MiB and the first 1 MiB of the transcript.
- Guardrails: transcripts are read newest first, in 1 MiB chunks, on their own thread pool, at the
  same time as the live search. The search stops when the newest 50 matching sessions are known,
  or after 1.5 s from start. If time runs out, the output has the sessions found so far (the newest
  ones) and `"history_partial": true`, and the popup says so.
- Codex, OpenCode and other machines have no history search.

History items in the JSON output:

```json
"history": [{"session_id": "…", "cwd": "/Users/me/work/app", "project": "app",
             "title": "Fix login bug", "mtime_ms": 1766000000000, "count": 3,
             "snippets": [{"role": "you", "text": "…", "ts": "2026-12-18T01:02:03.000Z"}],
             "folder_exists": true}],
"history_partial": false
```

Real data (Apple M5 Pro, 939 sessions, 2.0 GB, `--history-only`, warm cache): rare word 0.19 to
0.34 s with no match (every transcript read); common word 0.08 s and a 2-character query 0.12 s
(50 newest found early); peak RSS 54 to 90 MB. With a cold cache the 1.5 s budget ends the rare-word
scan with `history_partial: true`.

## Layout

| Path | What it is |
|---|---|
| `Cargo.toml`, `Cargo.lock`, `src/main.rs` | the `agent-search` crate (exact version pins) |
| `mod/` | the Herdr mod: `mod.json` (unchanged) and `main.js` (runs the binary) |
| `install.py` | builds and installs (Python 3 standard library only) |
| `docs/` | screenshots from the original project |

## Install

You need Rust (`cargo`, from <https://rustup.rs>) and Python 3 on each machine.

**Machine with the Herdr app (GUI):**

```sh
python3 -I install.py
```

This runs `cargo build --release --locked`, copies `mod/*` and the binary into
`~/.config/herdr-app/mods/agent-search/`, and copies the binary to `~/.local/bin/agent-search`.
Open the Herdr command palette and run **Search agents**, or bind a key in
`~/.config/herdr-app/keys.json`, under `"global"`:

```json
"ctrl-k": "mod.open:agent-search"
```

`ctrl-k` takes the key away from terminal programs (shells and Claude Code use it to delete to the
end of the line). Pick another key if you use that.

**Headless machine (runs agents, connected to the GUI machine through Herdr):**

```sh
python3 -I install.py --bin-only
```

This installs only `~/.local/bin/agent-search`. The GUI machine runs it there when it searches.
If `~/.config/herdr-app` does not exist, the installer skips the mod part by itself.

Options: `--bin-only` (same as `--no-mod`) skips the mod; `--dry-run` prints the steps and changes
nothing. The installer never uses sudo or a shell. Its only network access is cargo fetching crates
from crates.io. It replaces files atomically, so a search that is running keeps working.

## How it works

`main.js` runs `<appHome>/mods/agent-search/agent-search --supersede <query>` (300 ms after the
last keystroke, queries of 2+ characters). The binary:

1. finds `hc`: on `PATH`, then in `~/.local/bin/hc`, `/opt/homebrew/bin/hc` and `/usr/local/bin/hc`
   (GUI apps on macOS start with a minimal `PATH`);
2. runs `hc ls --json`, then `hc get <address> --json` for each live terminal, to find the
   Claude Code, Codex and OpenCode agents and their working directories;
3. searches the local agents' transcripts (`~/.claude/projects`, the Codex state DB and rollouts,
   the OpenCode DB) in parallel;
4. for each other machine, runs the search there (see below);
5. at the same time, searches the closed Claude sessions of this machine (see History above);
6. prints one JSON object: `{"results": [...], "skipped": [...], "unreachable": [...], "history": [...], "history_partial": false}`.

### Remote search

For agents on another machine, `agent-search` runs:

```
hc exec --on <machine> -- agent-search --agents <query> <agents-json>
```

The query and the agent list are separate argv elements. No shell command string is ever built,
so a query cannot inject commands. If the remote cannot start `agent-search` (hc reports
`spawn_failed`, or the exit code is 127), it tries again with the program
`.local/bin/agent-search`. `hc exec --on` uses the remote home directory as the working directory,
so that relative path is `~/.local/bin/agent-search`, where `install.py` puts the binary. This
works even when `~/.local/bin` is not on the `PATH` that hc gives the process. If both fail, the
machine shows as "Couldn't search <machine> (needs agent-search installed there)".

### Superseding and cancelling a search

Each keystroke can start a new search. To stop old full scans from stacking up:

- `--supersede` (Unix): before it searches, the binary reads the per-user pidfile
  `$TMPDIR/herdr-agent-search-<uid>.pid` and sends SIGTERM to the search recorded there. Then it
  records its own pid and start time.
- `--cancel-search --supersede` only does the kill. `main.js` uses it when the query is cleared
  below 2 characters or the popup closes while a search runs.
- A process is signalled only if all of these are true: the pidfile is a regular file (not a
  symlink), owned by you and less than 90 s old; the pid is not this process; the process still
  runs as your uid; its start time is the same as the recorded one; and its executable is named
  `agent-search`. This prevents a kill of an unrelated process that got a recycled pid. The process
  identity comes from `proc_pidinfo`/`proc_pidpath` on macOS and from `/proc` on Linux. On other
  systems, and on Windows, superseding does nothing.
- The pidfile is created as a new `0600` file (`O_EXCL`) and then renamed into place. A search
  removes it when it exits, if the file still names that search.
- A search that receives SIGTERM, SIGINT or SIGHUP kills its `hc` children (SIGKILL), removes its
  pidfile, and then dies by the same signal. `main.js` counts searches in flight. It drops the
  result of a superseded search and never retries it.

Other flags: `--version`, and `--agents <query> <agents-json>` (the remote entry point, which does
not call hc and has no history).

History flags, placed before the query (each counts as a flag only when a query follows it, so
`agent-search --supersede --no-history` searches for the text `--no-history`):

| Flag | Effect |
|---|---|
| `--no-history` | no history search; the output has no `history` keys (same bytes as before) |
| `--history-only` | only the history search (no hc, no live agents), for tests and timing |
| `--history-max N` | return at most N sessions (default 50) |
| `--history-budget-ms N` | time allowed for the history scan, from process start (default 1500) |

A superseded or cancelled search dies by its signal at once, history threads included.

## Benchmarks

Apple M5 Pro, warm page cache, synthetic corpora, median wall time / peak RSS. A = original
`search.py`, C = this binary. Every run of both matched the generator's expected counts.

| Scenario | Original (A) | Rust (C) | Speed-up |
|---|---|---|---|
| startup floor (1 agent) | 0.063 s / 21 MB | 0.006 s / 3 MB | 10x |
| 100 agents, rare word | 0.291 s | 0.013 s | 22x |
| 1 transcript of 200 MB, 2-character query | 1.23 s / 1.1 GB | 0.059 s / 84 MB | 21x |
| 20 transcripts, 527 MB, 2-character query | 2.69 s / 792 MB | 0.135 s / 82 MB | 20x |
| 1,000 agents, rare word | 6.41 s | 0.076 s | 84x |
| 5,000 agents, rare word | 44.3 s | 0.39 s | 114x |
| 5,000 agents, 2-character query | 57.6 s | 0.47 s / 56 MB | 122x |

On the edge-case corpus (truncated lines, bad UTF-8, NUL bytes, U+2028, non-object JSON, very
long lines) the original missed 3 to 5 of the 12 cases, depending on the query. The Rust port got
all 12 right.

## Known differences from the original

- **Bad lines are skipped, not fatal.** If one JSONL line is not valid JSON or does not have the
  expected shape, the original could drop the whole agent (it went to `skipped`). The port skips
  only that line and still searches the rest of the transcript.
- **Codex state DB is chosen by mtime.** The port uses the newest `state_*.sqlite` by modification
  time. The original used the last name in lexicographic order.
- **Stricter JSON.** `serde_json` rejects `NaN`/`Infinity` and lone UTF-16 surrogates (`\ud800`).
  Python's `json` accepts them. Lines that contain them are skipped.
- **Remote machines need the binary.** The original needed `python3` on the remote machine. The port
  needs `agent-search` on the remote `PATH` or at `~/.local/bin/agent-search`
  (`install.py --bin-only`).
- **Superseding:** the original had no `--supersede` or `--cancel-search`. Each keystroke ran a full
  search to completion.

## License

MIT. See [LICENSE](LICENSE). Original work copyright (c) 2026 rozium. Rust port and changes
copyright (c) 2026 Ahmad Maulvi Alfansuri.
