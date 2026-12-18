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

### Query syntax

The query works like [fzf](https://github.com/junegunn/fzf)'s: several words find agents and
sessions that mention **any** of them, and the ones that match more words come first. The binary
parses the query; `main.js` has a small copy of the parser for the agent-name filter and for
highlighting.

| Query | Matches |
|---|---|
| `ai workflow` | anything with `ai` **or** `workflow` (both words rank first) |
| `ai \| workflow` | the same (`\|` alone is an OR, for fzf habits) |
| `"ai workflow"` | the literal phrase `ai workflow` (what every query meant before) |
| `!draft` | drops every agent/session that has `draft` anywhere in its searched text |
| `'cat` | `cat` as a whole word: `cat`, `Cat-like`, not `concatenate` |
| `!'cat`, `'"a b"`, `!"a b"` | the prefixes combine: `!` first, then `'`, then a quoted phrase |

- Each term is a case-insensitive literal substring (Unicode lowercasing), searched in the same
  fields as before: message text, tool input, tool output. Word boundaries for `'term` are
  non-alphanumeric characters (`char::is_alphanumeric`, Unicode-aware) and the start or end of
  the text.
- Words are split at whitespace. A token that starts with `"` runs to the next `"` that is followed
  by whitespace or the end of the query, so a phrase can hold spaces and quotes
  (`"say "hi""`). A `"` anywhere else, or without such a closing quote, is a literal character, and
  so is `\`.
- One-character words are ignored unless quoted or `'`-prefixed (`"a"`, `'a`). If nothing is left
  (for example `a b`), the whole query is one literal term. The popup still needs 2+ characters.
- A query with only `!terms` matches nothing. At most 16 positive and 16 negative terms are used.
- A one-word query without operators gives exactly the same matches, hit counts and snippets as
  before; only the order of the results changes (ranking instead of recency).
- The prefilter is per term: a raw line is parsed when any positive **or** negative term's
  prefilter hits, so a `!term` also sees lines that hold no positive term.

### Ranking

Each live agent and each closed session gets a `score`:

```
score = 10000 × coverage
      + min(9000, Σ over matched terms of 100 × ln(1 + weighted hits of the term))
      + 10 × 0.5^(age in days / 7)
```

- **coverage**: how many distinct positive terms matched (the dominant key: sessions with all
  terms come first).
- **weighted hits**: each hit counts `place × boundary`. Place: your own messages 3, the session
  title 3 (history only, once per term), the agent's text 2, tool input and output 1. Boundary:
  whole word 2, start of a word 1, inside a word 0.25 (so `ai` in "said" counts far less than
  "AI").
- **recency**: a weak tie-break with a 7-day half-life, from the newest matching message (live
  agents) or the transcript's modification time (history).
- Order: score, then recency, then address / session id. `count` stays the total number of term
  hits (title hits are not counted). Snippets: the best 3 per agent or session, by the number of
  distinct terms in the message, then newest.

### History: closed Claude Code sessions

Below the live agents, the popup lists **History**: closed Claude Code sessions on the Mac that
runs the Herdr app whose transcript holds the query. Each row shows the project folder, the session
title, how many of the query's words it matched (for 2+ words), the hit count, how long ago the
session was last written, and its best matching message.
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
  and snippets). In addition, terms are matched against the session title: a term in a title
  record (`custom-title`, `ai-title`, `summary`) counts toward coverage while scanning, and the
  title shown is checked again before output. A session can match by its title alone (`count` 0).
- Title: the newest `custom-title` record, else the newest `ai-title`, else an old-style `summary`,
  else the first message the person typed (80 characters), else the start of the session id. Title
  records are read from at most the last 2 MiB and the first 1 MiB of the transcript.
- Guardrails: transcripts are read newest first, in 1 MiB chunks, on their own thread pool, at the
  same time as the live search. Every top-level transcript is read (a session hit by a `!term`
  stops being read), and a bounded heap keeps the best `--history-max` (50) by score. The scan
  stops after `--history-budget-ms` (1.5 s) from start; then the output ranks the sessions read so
  far (the newest ones) and has `"history_partial": true`, and the popup says so.
- Codex, OpenCode and other machines have no history search.

History items in the JSON output:

```json
"history": [{"session_id": "…", "cwd": "/Users/me/work/app", "project": "app",
             "title": "Fix login bug", "mtime_ms": 1766000000000, "count": 3,
             "score": 20231.402, "terms_matched": ["login", "bug"],
             "snippets": [{"role": "you", "text": "…", "ts": "2026-12-18T01:02:03.000Z",
                           "terms": ["login", "bug"]}],
             "folder_exists": true}],
"history_partial": false
```

Live results have the same `score`, `terms_matched` and snippet `terms` fields, and `results` is
sorted by score.

Real data (Apple M5 Pro, ~2 GB of transcripts, `--history-only`, warm cache, every transcript
read): `herdr` 0.15 s, `"ai workflow"` 0.22 s, `rust benchmark` 0.28 s, `ai workflow` 0.48 s (the
2-character `ai` makes almost every line a candidate); peak RSS 51 to 101 MB; none partial. Under
heavy load or with a cold cache the 1.5 s budget can end the scan with `history_partial: true`.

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
6. prints one JSON object: `{"results": [...], "skipped": [...], "unreachable": [...], "history": [...], "history_partial": false}`,
   with `results` and `history` sorted by score (see Ranking).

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
- **Query syntax and ranking:** the original searched the whole query as one substring and sorted
  by recency. `"quoted"` gives the old phrase search. A remote machine with an older
  `agent-search` searches the query there as one phrase and sends no `score`; its agents sort
  after the ranked ones.
- **Superseding:** the original had no `--supersede` or `--cancel-search`. Each keystroke ran a full
  search to completion.

## License

MIT. See [LICENSE](LICENSE). Original work copyright (c) 2026 rozium. Rust port and changes
copyright (c) 2026 Ahmad Maulvi Alfansuri.
