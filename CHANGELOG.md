# Changelog

All notable changes to this project will be documented in this file.

## [Unreleased]

### Bug Fixes

- *(opencode)* Read the live database in place through a read-only connection
  instead of copying it into `$TMPDIR`. The copy cost as much temporary space
  as the whole store and could pair a WAL with a later database, returning a
  state that never existed.
- *(opencode)* Leave no files beside the store: a closed database is opened
  immutably instead of letting SQLite create `-shm`/`-wal` for a read-only
  connection that cannot remove them (owned by another user, they break the
  next OpenCode launch), and a store in a read-only directory stays readable.
- *(tests)* Isolate the OpenCode store in the Gemini CLI fixture, which
  otherwise reads the developer's real sessions.

### Performance

- *(opencode)* Bound the scan's memory: newest turns per session instead of
  every message of every session (890 MB to 8.5 MB on a 1 GiB store), and no
  full-table sort inside SQLite.
- *(opencode)* Read in short per-session transactions instead of one spanning
  the whole scan, so a writer that checkpoints with TRUNCATE is never held off
  for the duration of a scan.

## [0.2.12] - 2026-12-13

### Bug Fixes

- *(tui)* Report a missing working directory on v and o ([#20](https://github.com/brevity1swos/ccr/pull/20))
- *(deps)* Bump serde_json to 1.0.157 for security advisories ([#24](https://github.com/brevity1swos/ccr/pull/24))


## [0.2.11] - 2026-12-04

### Features

- *(opencode)* Resume OpenCode v2 sessions from the SQLite store
- *(tui)* Open-in handoff, clipboard yank, native text selection
- *(tui)* Always-visible search bar with multi-keyword matching

### Build

- *(deps)* Bump rusqlite to 0.43 for RUSTSEC-2026-0459


## [0.2.10] - 2026-12-04

### Bug Fixes

- *(tui)* Show an install hint when agx is missing ([#17](https://github.com/brevity1swos/ccr/pull/17))


## [0.2.9] - 2026-10-27

### Bug Fixes

- *(tui)* Correct the nickname help text

### Documentation

- *(readme)* Fix backend trait, drop dead docs.rs link, state platforms


## [0.2.8] - 2026-10-27

### Bug Fixes

- *(gemini)* Read and replay JSONL sessions ([#10](https://github.com/brevity1swos/ccr/pull/10))
- *(gemini)* List a migrated legacy session once


## [0.2.7] - 2026-10-26

### Bug Fixes

- *(scan)* Skip unreadable entries instead of aborting the backend scan
- *(resume)* Report a missing working directory instead of blaming PATH
- *(tui)* Require an explicit `y` to resume through the live-session warning
- *(tui)* Quit on ctrl+c from any mode
- *(util)* Strip control and bidi characters from displayed session text
- *(state)* Write bookmarks and nicknames atomically, roll back on failure

### Performance

- *(tui)* Take message counts from the background warm-up


## [0.2.6] - 2026-07-06

### Bug Fixes

- *(claude)* Resume from the launch cwd, not the latest recorded cwd


## [0.2.5] - 2026-07-03

### Features

- *(search)* Full-history `/` content search via background warm-up


## [0.2.4] - 2026-07-02

### Bug Fixes

- *(live-check)* Match session id only as a resume argument

### Features

- *(cli)* Add resume <id> subcommand to resume without the picker


## [0.2.3] - 2026-06-19

### Bug Fixes

- *(stats)* Compute exact turn counts after tail-read scan
- *(export)* Emit exact message_count in json instead of null

### Documentation

- *(scan)* Document tail-window searchable scope

### Features

- *(scan)* Add read_tail byte-windowed file reader
- *(util)* Add file_mtime fallback for last_activity
- *(tui)* Compute detail-pane message count lazily

### Performance

- *(claude)* Scan only a tail window instead of full files
- *(codex)* Scan head meta + tail window instead of full files

### Refactoring

- *(session)* Make message_count Option for lazy counting
- *(scan)* Dedup tail-window constants and tidy scan loops
- *(scan)* Extract shared tail-window scan loop into tail::scan_windowed


## [0.2.2] - 2026-06-06

### Refactoring

- Use is_some_and for nickname filter match
Replace map(...).unwrap_or(false) with the clearer is_some_and idiom in the
  session filter predicate. No behavior change.


## [0.2.1](https://github.com/brevity1swos/ccr/compare/v0.2.0...v0.2.1) - 2026-05-23

### Added

- *(tui)* keep auto-title visible under nicknames (3-line layout)

### Other

- *(readme)* add demo gif with reproducible vhs recording

## [0.2.0](https://github.com/brevity1swos/ccr/compare/v0.1.1...v0.2.0) - 2026-05-23

### Added

- [**breaking**] trim ccr to its core picker — drop trash subsystem, add nicknames
- ccr stats — totals, per-tool, per-project, 30-day histogram
- *(export)* ccr export <id> [--format md|json]
- *(cli)* ccr path + ccr show — Unix-composable primitives

### Fixed

- move #[cfg(test)] mod tests to end of main.rs

### Other

- apply cargo fmt to v0.2.0 surface
- refresh README + CHANGELOG for the v0.2.0 surface

> **Breaking change.** The soft-delete / prune / restore subsystem has been
> removed entirely. If you have files in `~/.ccr/trash/` that you still care
> about, restore them with v0.1.1 before upgrading. Otherwise the directory
> can be removed by hand (`rm -rf ~/.ccr/trash`).

### Added
- *(tui)* session nicknames — press `n` on any row to set, edit, or clear a
  custom yellow label that replaces the auto-derived title in the list.
  Persisted in `~/.ccr/nicknames.json` (override with `CCR_NICKNAMES_FILE`).
- *(tui)* nickname matching in the `/` filter; nickname also shown in the
  preview pane as a `nick:` line.

### Changed
- *(backends)* session title is now the **last** user message in the session,
  not the first — better reflects "what was I working on most recently."
- *(scan)* the three backends now run in parallel via rayon
  (`par_iter` at the backend level). Per-file parsing was already parallel.

### Removed
- `ccr prune` and `ccr restore` subcommands.
- TUI keys `d` (soft-delete) and `D` (prune-by-age).
- `Backend::trash()` trait method and its default implementation.
- `auto_prune()` on startup.
- `src/trash.rs` and `src/age.rs` modules.
- `CCR_TRASH_DIR` environment variable.

### Fixed
- Test race between `bookmarks` and `nicknames` modules — both now factor
  out path-accepting inner functions (`save_to` / `load_from`) so tests
  bypass the shared process env vars entirely.

## [0.1.1](https://github.com/brevity1swos/ccr/compare/v0.1.0...v0.1.1) - 2026-04-20

### Added

- ccr restore — move soft-deleted sessions back from trash
- full-turn content search via searchable blob
- *(tui)* v opens selected session in agx
- *(tui)* filter now scans preview turn content

### Fixed

- *(trash)* clippy sort_by_key on newer Rust stable

### Other

- *(scan)* parallelize per-file parsing with rayon
- *(readme)* center banner, pin CI badge to main branch
- *(readme)* post-publish polish
- release v0.1.0 ([#1](https://github.com/brevity1swos/ccr/pull/1))

## [0.1.0](https://github.com/brevity1swos/ccr/releases/tag/v0.1.0) - 2026-04-20

### Added

- *(backends)* add Codex and Gemini CLI backends
- soft-delete + prune-by-age with ~/.ccr/trash
- *(claude)* honor CLAUDE_CONFIG_DIR and CCR_CLAUDE_DIR
- initial ccr — CLI Code Resume TUI for Claude Code

### Fixed

- *(trash)* eliminate test race on CCR_TRASH_DIR

### Other

- prep for crates.io publish
- bump actions/checkout to v5 and pin rust-cache
- *(readme)* genericize examples and show full keybinding surface
- audit-fix sweep — techdebt, simplify, security
- apply simplify-pass review feedback
- add fmt/clippy/test/docs workflow and git-cliff config
- add unit tests for util helpers and Claude parser
- extract Backend trait for multi-tool support
