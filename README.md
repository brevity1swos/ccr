<h1 align="center">ccr — CLI Code Resume</h1>

<p align="center">
  <em>One TUI session picker across every CLI coding assistant you use.</em>
</p>

<p align="center">
  <a href="https://crates.io/crates/ccr"><img src="https://img.shields.io/crates/v/ccr?style=flat-square&labelColor=black&color=orange" alt="crates.io"></a>
  <a href="https://github.com/brevity1swos/ccr/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/brevity1swos/ccr/ci.yml?branch=main&style=flat-square&label=CI&labelColor=black" alt="CI"></a>
  <a href="https://crates.io/crates/ccr"><img src="https://img.shields.io/crates/d/ccr?style=flat-square&labelColor=black" alt="Downloads"></a>
  <a href="./LICENSE"><img src="https://img.shields.io/crates/l/ccr?style=flat-square&labelColor=black" alt="License"></a>
  <a href="./Cargo.toml"><img src="https://img.shields.io/badge/MSRV-1.89-informational?style=flat-square&labelColor=black" alt="MSRV"></a>
</p>

<p align="center">
  <strong>Supported:</strong> Claude Code · Codex · Gemini CLI · OpenCode
</p>

<p align="center">
  <img src="https://raw.githubusercontent.com/brevity1swos/ccr/main/assets/demo.gif" alt="ccr demo — multi-tool session picker, nickname, filter" width="100%">
</p>

## What it does

Scans every supported tool's session store, ranks each session by last
activity, and resumes the one you pick — in its original working directory,
with its original session ID, via the right CLI.

Each row's subtitle is the **last** user message in that session, so you see
what you were working on most recently — not how the chat opened. Press `n`
on any row to add a yellow nickname; nicknamed rows expand to a third line
that keeps the auto-derived title visible (dim) for context, and the
nickname is searched by `/` too.

```
┌─ ccr — 211 sessions  (2 possibly live) ──────────────────────────────────┐
│ Sessions                              │ Preview                          │
│ ▶ [claude] api-service        12m ago │ nick:    panic hotfix            │
│     panic hotfix                      │ tool:    claude                  │
│     actually let's also add a regr…   │ cwd:     ~/projects/api-service  │
│   [codex]  web-app         1h ● live  │ last:    2026-05-23 14:00  (12m) │
│     use exponential backoff capped…   │ msgs:    47                      │
│   [gemini] cli-tool             3d    │ id:      a1b2c3d4-5e6f-…         │
│     update the migration guide se…    │                                  │
│   [claude] docs-site            1w    │ ── recent turns ──               │
│     tighten the intro paragraph a…    │ ❯ user                           │
│                                       │ the panic reproduces only when…  │
│                                       │ ◆ asst                           │
│                                       │ Let me add a None check in the…  │
└──────────────────────────────────────────────────────────────────────────┘
  ↑↓/jk · Enter resume · b bookmark · n nickname · / filter · ? help · q
```

Top row is **nicknamed** — `panic hotfix` shows in yellow, the auto-derived
last-message title stays visible underneath in dim gray. Rows without a
nickname are two lines (tags + auto-title), the same as before.

If a selected session is already running elsewhere (detected via `pgrep`,
matching only processes that carry the id as a resume argument —
`--resume <id>` / `-r <id>` / `resume <id>`), a confirmation modal appears before spawning
a second attachment:

```
        ┌─ Confirm resume ──────────────────────────────────────┐
        │ ⚠  Session may already be running                     │
        │                                                       │
        │ tool:    claude                                       │
        │ session: a1b2c3d4-5e6f-7890-abcd-…                    │
        │ cwd:     ~/projects/web-app                           │
        │                                                       │
        │ matching processes:                                   │
        │ 42318 claude --resume a1b2c3d4-5e6f-…                 │
        │                                                       │
        │ Resuming may interleave writes and corrupt session.   │
        │                                                       │
        │ [y] resume anyway    [n] cancel                       │
        └───────────────────────────────────────────────────────┘
```

## Install

```sh
cargo install ccr
```

Or from source:

```sh
cargo install --path .
```

Platforms: Linux and macOS (both tested in CI). The live-session check
shells out to `pgrep`; without it (e.g. Windows, or slim containers
lacking procps) the check finds nothing and resume proceeds unguarded.
Windows is otherwise untested.

## Use

```sh
ccr
```

| Key         | Action                                  |
|-------------|-----------------------------------------|
| `↑` / `k`   | up                                      |
| `↓` / `j`   | down                                    |
| `g` / `Home`| jump to top                             |
| `G` / `End` | jump to bottom                          |
| `PgUp/Dn`   | page up/down (10 rows)                  |
| `/`         | focus the search bar — space-separated keywords (all must match) across title, cwd, tool, nickname, or full-history content |
| `Enter`     | resume selected session (live-checked)  |
| `o` / `→`   | open in… — continue this conversation in another tool |
| `y`         | yank last user prompt to the clipboard  |
| `v`         | open session in [agx] (timeline viewer) |
| `b`         | toggle bookmark (★ marker, persisted)   |
| `n`         | set / edit / clear session nickname (yellow label) |
| `?` / `F1`  | help overlay                            |
| `q` / `Esc` / `Ctrl+C` | quit                         |

`ccr` never captures the mouse, so click-drag text selection works with
your terminal's native copy-paste anywhere in the picker. `y` is the
shortcut for the common case: it copies the selected row's last user
prompt (full text, not the truncated title) to the system clipboard via
`pbcopy` / `wl-copy` / `xclip` / `xsel`.

## Open in another tool

Pick a session, press `o` (or `→`), and choose a different tool from the
modal: ccr converts the full conversation into a prompt and launches that
tool's CLI in the session's original working directory —
`claude "<transcript>"`, `codex "<transcript>"`, `gemini "<transcript>"`,
or `opencode --prompt "<transcript>"`. The receiving tool starts a **new**
session that carries the old one's context, which is exactly what you want
when a conversation has run out of road in one tool (or one model) and
should continue in another. Transcripts longer than ~48k characters are
trimmed from the oldest end (with a note saying so), so the prompt always
fits every platform's argv limit. Enter still resumes in the original
tool, unchanged.

[agx]: https://github.com/brevity1swos/agx

The search bar sits above the session list and is always visible: press `/`
to focus it, type space-separated keywords, and the list narrows live — every
keyword must match somewhere, each in any field, so `claude panic` finds
Claude sessions about a panic and `codex api retry` keeps only Codex
sessions mentioning both terms. `Enter` applies and returns to the list,
`Esc` clears the query; pressing `/` again keeps the current query so it
can be refined. The bar shows the match count while a query is active.

Keyword search covers each session's **full history**: the conversation
text is indexed by a background thread right after startup (the picker itself
still opens instantly from the tail-window scan), so for the first moments a
content match may cover only recent turns, filling in as the index completes
(the search bar says so while it warms up).

On `Enter`, `ccr` runs a live-check first: `pgrep` prefilters processes that
mention the id, then only those carrying it as a resume argument
(`--resume <id>` / `-r <id>` / `resume <id>`, fused `--resume=<id>` too) count as live — an editor or
`tail -f` with the session file open does not. If a match is found, a
confirmation modal warns before spawning a second attachment (which would
interleave JSONL writes and corrupt the session). Otherwise it execs the
tool's resume command with the session's original `cwd`.

## CLI subcommands

| Command              | Action                                                 |
|----------------------|--------------------------------------------------------|
| `ccr resume <id>`    | resume a session directly by id, skipping the picker (`--force` to override the live-session guard) |
| `ccr list`           | plain-text dump of all sessions (tool id date title)   |
| `ccr path <id>`      | absolute path to session file (pipes well)             |
| `ccr show <id>`      | raw file contents (same as `cat $(ccr path <id>)`)     |
| `ccr export <id>`    | full-turn markdown dump (or `--format json`)           |
| `ccr stats`          | totals, per-tool, per-project, 30-day activity histogram |

`ccr resume <id>` runs the same live-check as the TUI: if the session looks
like it is already open elsewhere (a process carries the id as a resume
argument) it refuses, since a second attachment interleaves JSONL writes and
corrupts the session. Pass `--force` to resume anyway. The id is any id from
`ccr list`. On success the resumed tool's exit code is propagated; a refusal
or any error exits 1.

`ccr` never modifies your session files. If you want to delete one, delete
it where its tool stored it (`~/.claude/projects/...`, `~/.codex/sessions/...`,
`~/.gemini/tmp/...`, or `~/.local/share/opencode/`).

## Environment variables

| Variable              | Purpose                                                    |
|-----------------------|------------------------------------------------------------|
| `CCR_CLAUDE_DIR`      | Full path to Claude's `projects/` dir                      |
| `CLAUDE_CONFIG_DIR`   | Claude Code's native override; `ccr` appends `projects`    |
| `CCR_CODEX_DIR`       | Full path to Codex's `sessions/` dir                       |
| `CCR_GEMINI_DIR`      | Full path to Gemini's `~/.gemini` root                     |
| `CCR_OPENCODE_DIR`    | Full path to OpenCode's data dir (holds `opencode.db`)     |
| `CCR_BOOKMARKS_FILE`  | Override the `~/.ccr/bookmarks.json` location              |
| `CCR_NICKNAMES_FILE`  | Override the `~/.ccr/nicknames.json` location              |

## How it works

Each backend knows where its tool stores sessions and how to resume one.

| Tool | Storage | Resume invocation |
|------|---------|-------------------|
| Claude Code | `~/.claude/projects/<encoded-cwd>/<uuid>.jsonl`         | `claude --resume <uuid>` (cwd set)   |
| Codex       | `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`          | `codex resume <uuid>` (cwd set)      |
| Gemini CLI  | `~/.gemini/tmp/<project>/chats/session-*.json` or `session-*.jsonl` + `projects.json` | `gemini --resume <N>` — ccr looks up the 1-based index at runtime via `gemini --list-sessions` |
| OpenCode    | `~/.local/share/opencode/opencode.db` (SQLite, v2)      | `opencode --session <id>` (cwd set)  |

Gemini JSONL sessions are replayed before previewing, searching, or exporting,
including message replacements, content edits, and rewinds. Legacy JSON
sessions remain supported.

OpenCode v2 keeps every session in one SQLite database that its background
service writes continuously (WAL mode). `ccr` reads that database in place
through a read-only connection, one transaction per view, so every view comes
from a single committed version and nothing is copied; the connection refuses
writes. A read holds a WAL read mark while it runs: a service that checkpoints
passively is unaffected (its WAL grows until the read ends), while a writer that
runs a blocking checkpoint can wait on the read for as long as it takes — which
is why the scan is a single bounded pass. When the service is closed
SQLite may create or reuse `-shm` / `-wal` beside the database to serve the
read. `ccr path <id>` for an OpenCode session prints the db path; `ccr show
<id>` dumps its raw message rows as JSONL instead of catting binary.

For each session `ccr` extracts:

- `cwd` — working directory the session was started in
- title — **last** user message in the session, truncated to 80 chars (so the
  list shows what you were working on most recently, not how the chat opened)
- `last_activity` — most recent turn timestamp (drives the sort and the `● live` flag)
- `message_count` — user + assistant turns only
- `preview` — last 6 turns, rendered in the right pane

Read-only at rest. `ccr` never touches your session files. The only state it
writes is `~/.ccr/bookmarks.json` (when you press `b`) and
`~/.ccr/nicknames.json` (when you press `n`). Both are plain JSON.

## Adding a backend

A backend is any type that implements:

```rust
pub trait Backend: Send + Sync {
    fn name(&self) -> &'static str;
    fn scan(&self) -> Result<Vec<Session>>;
    fn resume(&self, s: &Session) -> std::process::Command;
    // Every user + assistant turn of the session file at `origin`
    // (ccr export, ccr stats, and the TUI's full-history search warm-up).
    fn all_turns_at(&self, origin: &Path) -> Result<Vec<Turn>>;

    fn open_with_prompt(&self, cwd: &Path, prompt: &str) -> std::process::Command;

    // Optional overrides with useful defaults:
    fn running(&self, s: &Session) -> Vec<String>;   // default: id-as-resume-arg pgrep match
    fn all_turns(&self, s: &Session) -> Result<Vec<Turn>>;  // default: all_turns_at(&s.origin)
    fn show(&self, s: &Session) -> Result<String>;   // default: cat the origin file
}
```

Register it in `backends::all()` and sessions surface in the shared TUI with a
`[tool]` tag in the left column.

## Links

- [crates.io/crates/ccr](https://crates.io/crates/ccr)
- [Changelog](./CHANGELOG.md)

## License

MIT
