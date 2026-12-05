//! OpenCode (v2) backend.
//!
//! OpenCode v2 stores sessions in a single SQLite database at
//! `~/.local/share/opencode/opencode.db` (WAL mode, actively written by a
//! background service while the TUI runs). Reads go straight at that file
//! through a read-only connection, and every view — a scan, one session's
//! turns, one session's raw rows — runs inside a single read transaction, so
//! it sees one consistent version of the database even while the service
//! commits. Nothing is copied, so a multi-gigabyte store costs no temporary
//! space.
//!
//! Side effects, stated plainly because the old copy existed to avoid them:
//! while the service is running its WAL index is present and this is a pure
//! read. When the service is closed and the directory is writable, SQLite
//! creates `-shm` and `-wal` beside the database for the duration of the
//! read. If neither is possible the backend reports an error for that read
//! instead of falling back to copying.

use anyhow::{Context, Result, bail};
use chrono::{Local, TimeZone};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::backends::Backend;
use crate::session::{
    PLACEHOLDER_TITLE, PREVIEW_TURNS, Role, SEARCHABLE_CAP, Session, TITLE_MAX, Turn,
    append_searchable,
};
use crate::util::{OPENCODE_SESSION_FLAGS, is_possibly_live, pgrep_session_flags, truncate};

pub struct OpencodeBackend;

/// Turns the window may grow by before trimming is attempted again.
const SEARCH_TRIM_DEFER: usize = 8;

/// Older turns kept beyond what the cap needs, so a rendering that stops before a
/// scalar too large to fit can still be completed: each older turn consumes at
/// least one byte, and a rendering can end at most three bytes short.
const SEARCH_TAIL_TURNS: usize = 3;

/// Lower-bound floor, in scalars, below which the search window is never
/// trimmed. The cap plus a few bytes is enough — the lower bound cannot exceed
/// what the turn renders to, and a rendering can end at most three bytes short —
/// while keeping the window small: a store of one-byte turns holds about that
/// many entries.
const SEARCH_FLOOR: usize = SEARCHABLE_CAP + 8;

/// How long a read waits for the writer's lock before failing. SQLite's WAL
/// readers do not normally block on a writer, so this only covers checkpoint
/// and recovery contention.
const READ_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

impl OpencodeBackend {
    const NAME: &'static str = "opencode";

    /// Resolve OpenCode's data directory (the one containing `opencode.db`).
    ///
    /// Precedence:
    /// 1. `CCR_OPENCODE_DIR` — full path to the data dir
    /// 2. `XDG_DATA_HOME/opencode` — when `XDG_DATA_HOME` is set
    /// 3. `~/.local/share/opencode` — OpenCode's default on every platform
    fn data_dir() -> Result<PathBuf> {
        if let Ok(dir) = std::env::var("CCR_OPENCODE_DIR") {
            return Ok(PathBuf::from(dir));
        }
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
            && Path::new(&xdg).is_absolute()
        {
            return Ok(Path::new(&xdg).join("opencode"));
        }
        let home = dirs::home_dir().context("no home dir")?;
        Ok(home.join(".local").join("share").join("opencode"))
    }
}

impl Backend for OpencodeBackend {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn scan(&self) -> Result<Vec<Session>> {
        let dir = Self::data_dir()?;
        scan_dir(&dir)
    }

    /// `opencode --session <id>` continues that session (creating it only if
    /// the id does not exist, so a scanned id always resumes).
    fn resume(&self, s: &Session) -> Command {
        let mut cmd = Command::new("opencode");
        cmd.arg("--session").arg(&s.id).current_dir(&s.cwd);
        cmd
    }

    fn open_with_prompt(&self, cwd: &Path, prompt: &str) -> Command {
        let mut cmd = Command::new("opencode");
        cmd.arg("--prompt").arg(prompt).current_dir(cwd);
        cmd
    }

    /// The default guard looks for `--resume`-style argv, which OpenCode
    /// never uses; match its `--session` / `-s` forms instead. Sessions
    /// opened from inside the OpenCode TUI carry no id in argv and stay
    /// undetectable — same accepted blind spot as Gemini's index resume.
    fn running(&self, s: &Session) -> Vec<String> {
        pgrep_session_flags(&s.id, &OPENCODE_SESSION_FLAGS)
    }

    /// All turns for one session, re-read from the store by session id.
    /// (The trait's path-based [`Backend::all_turns_at`] cannot work here —
    /// see below.)
    fn all_turns(&self, s: &Session) -> Result<Vec<Turn>> {
        read_view(&s.origin, |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT type, data FROM session_message \
                     WHERE session_id = ?1 AND type IN ('user','assistant') \
                     ORDER BY seq",
                )
                .context("prepare session_message query")?;
            let rows = stmt
                .query_map([&s.id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .context("query session_message")?;
            let mut turns = Vec::new();
            for row in rows {
                let (kind, data) = row.context("read session_message row")?;
                if let Some(t) = turn_from_row(&kind, &data) {
                    turns.push(t);
                }
            }
            Ok(turns)
        })
    }

    /// A bare path cannot say *which* session in the shared database to
    /// re-read, so the path-based re-read is unsupported for this backend.
    /// It is only used by the TUI's background full-text warm-up, which is
    /// pointless here anyway: the scan already reads the whole store in one
    /// query, so `Session.searchable` carries the (capped) full history from
    /// the start and there is nothing left to warm.
    fn all_turns_at(&self, _origin: &Path) -> Result<Vec<Turn>> {
        bail!("opencode sessions share one db; re-read via all_turns(&Session)")
    }

    /// `ccr show` dumps the raw message rows as JSONL — the db itself is not
    /// plain text, so `cat`-ing the origin file would print binary garbage.
    fn show(&self, s: &Session) -> Result<String> {
        read_view(&s.origin, |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, type, seq, time_created, data FROM session_message \
                     WHERE session_id = ?1 ORDER BY seq",
                )
                .context("prepare session_message query")?;
            let rows = stmt
                .query_map([&s.id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })
                .context("query session_message")?;
            let mut out = String::new();
            for row in rows {
                let (id, kind, seq, created, data) = row.context("read session_message row")?;
                let data: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
                let line = serde_json::json!({
                    "id": id,
                    "type": kind,
                    "seq": seq,
                    "time_created": created,
                    "data": data,
                });
                out.push_str(&line.to_string());
                out.push('\n');
            }
            Ok(out)
        })
    }
}

/// Scan one OpenCode data dir (the one containing `opencode.db`). Missing
/// dir or db is not an error — no sessions. Split from the trait method so
/// tests can pass a fixture path without touching environment variables.
fn scan_dir(dir: &Path) -> Result<Vec<Session>> {
    let db = dir.join("opencode.db");
    match std::fs::metadata(&db) {
        // No store here: this backend simply has no sessions.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        // Anything else (permissions, I/O) is a real failure and must not look
        // like an empty store.
        Err(err) => {
            return Err(err).with_context(|| format!("inspect {}", db.display()));
        }
        Ok(_) => {}
    }
    read_view(&db, |conn| scan_connection(conn, &db))
}

/// One consistent read of the store: both queries below see the same committed
/// version, so a session can never be listed from a generation its messages
/// were not read from.
fn scan_connection(conn: &Connection, db: &Path) -> Result<Vec<Session>> {
    // Message rows grouped by session. Ordered here in memory rather than in
    // SQL on purpose: `ORDER BY session_id, seq` over every message row makes
    // SQLite sort the whole table into its temp store, which on a constrained
    // $TMPDIR fails the read outright. The turns are materialised anyway, so
    // sorting per session costs nothing extra.
    let mut turns_by_session: HashMap<String, SessionTurns> = HashMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT session_id, seq, type, data FROM session_message \
                 WHERE type IN ('user','assistant')",
            )
            .context("prepare session_message query")?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .context("query session_message")?;
        for row in rows {
            let (session_id, seq, kind, data) = row.context("read session_message row")?;
            if let Some(t) = turn_from_row(&kind, &data) {
                turns_by_session.entry(session_id).or_default().push(seq, t);
            }
        }
    }

    // Top-level, unarchived sessions — mirrors `opencode session list`
    // ("top-level sessions"): child sessions (forks, sub-runs) carry a
    // parent_id and archived ones were dismissed in OpenCode's own UI.
    let mut stmt = conn
        .prepare(
            "SELECT id, directory, time_updated FROM session_v2 \
             WHERE parent_id IS NULL AND time_archived IS NULL",
        )
        .context("prepare session_v2 query")?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .context("query session_v2")?;

    let mut out = Vec::new();
    for row in rows {
        let (id, directory, time_updated) = row.context("read session_v2 row")?;
        let turns = turns_by_session.remove(&id).unwrap_or_default();
        out.push(build_session(
            &id,
            &directory,
            time_updated,
            &turns,
            db.to_path_buf(),
        ));
    }
    Ok(out)
}

/// Assemble a `Session` from one `session_v2` row and its seq-ordered turns.
/// What one session needs from its message rows.
///
/// Rows arrive in no guaranteed order — the scan deliberately reads them
/// unordered so SQLite does not sort the whole table into its temp store — so
/// nothing here may depend on arrival order, and nothing may cost more than
/// O(log k) per row: a store of one-byte turns puts a hundred thousand entries in
/// the search window, where an interior insert would be a memmove per row.
///
/// Each session therefore keeps a min-heap of the newest turns by `seq`, capped
/// by a lower-bound budget, the newest `PREVIEW_TURNS` turns, the latest user
/// text, and an exact count. Peak memory is bounded by sessions x budget rather
/// than by the store.
#[derive(Default)]
struct SessionTurns {
    count: usize,
    /// Tiebreak for equal `seq` values, so the heap order is total.
    order: u64,
    /// The newest `PREVIEW_TURNS` turns, in no particular order (sorted when
    /// read), kept apart from the search window so neither shrinks the other.
    preview: Vec<(i64, Turn)>,
    /// Min-heap by `seq` on the newest turns that can fill `SEARCHABLE_CAP`,
    /// each carrying the lower bound on the bytes it renders to.
    search: BinaryHeap<Reverse<(i64, u64, usize, String)>>,
    /// Sum of the costs held in `search`.
    search_bound: usize,
    /// Window size at which trimming is attempted again. Lifting the four oldest
    /// costs a handful of heap operations, so attempts are deferred: the window
    /// grows by `SEARCH_TRIM_DEFER` turns between them, which bounds both the
    /// extra memory and the per-row cost.
    next_trim: usize,
    /// Latest user turn, kept whether or not it survived the window: the title
    /// must not change because a long session pushed it out.
    title: Option<(i64, String)>,
}

impl SessionTurns {
    fn push(&mut self, seq: i64, turn: Turn) {
        self.count += 1;
        self.order += 1;
        if turn.role == Role::User && self.title.as_ref().is_none_or(|(latest, _)| seq > *latest) {
            self.title = Some((seq, turn.text.clone()));
        }
        self.keep_preview(seq, &turn);
        // The lower bound is the scalar count: `append_searchable` lowercases,
        // and lowercasing can shrink text (`K` U+212A is three bytes and renders
        // as one) as well as grow it, so raw bytes are not conservative. Every
        // scalar the renderer emits is at least one byte, and lowercasing never
        // merges scalars away, so the scalar count is.
        let cost = turn.text.chars().count();
        self.search_bound += cost;
        self.search
            .push(Reverse((seq, self.order, cost, turn.text)));
        self.trim_search();
    }

    /// Drops the oldest turns while what is kept would still cover the cap with
    /// headroom.
    ///
    /// The four oldest rows are lifted out once and topped up as they are
    /// dropped, so each drop costs one pop rather than re-lifting the same four
    /// every time. The oldest may only go if everything *before* those four still
    /// reaches the floor: testing the single oldest against the floor is not
    /// equivalent — when the newest turns already reach it on their own, that
    /// test passes while the three turns a rendering needs after the cutoff are
    /// gone — and counting rows kept in total is not equivalent either.
    ///
    /// Attempts are deferred because lifting rows costs a few heap operations:
    /// the window grows by `SEARCH_TRIM_DEFER` turns between them, which bounds
    /// both the extra memory and the cost per row.
    fn trim_search(&mut self) {
        if self.search.len() <= self.next_trim {
            return;
        }
        let mut lifted = Vec::with_capacity(SEARCH_TAIL_TURNS + 1);
        while lifted.len() < SEARCH_TAIL_TURNS + 1 {
            match self.search.pop() {
                Some(item) => lifted.push(item),
                None => break,
            }
        }
        while lifted.len() > SEARCH_TAIL_TURNS {
            let oldest_sum: usize = lifted.iter().map(|Reverse((_, _, cost, _))| *cost).sum();
            if self.search_bound - oldest_sum < SEARCH_FLOOR {
                break;
            }
            if let Some(Reverse((_, _, dropped, _))) = lifted.first() {
                self.search_bound -= *dropped;
            }
            lifted.remove(0);
            while lifted.len() < SEARCH_TAIL_TURNS + 1 {
                match self.search.pop() {
                    Some(item) => lifted.push(item),
                    None => break,
                }
            }
        }
        for item in lifted {
            self.search.push(item);
        }
        self.next_trim = self.search.len() + SEARCH_TRIM_DEFER;
    }

    /// Keeps the newest `PREVIEW_TURNS` turns regardless of arrival order.
    fn keep_preview(&mut self, seq: i64, turn: &Turn) {
        if self.preview.len() < PREVIEW_TURNS {
            self.preview.push((seq, turn.clone()));
            return;
        }
        let oldest = self
            .preview
            .iter()
            .enumerate()
            .min_by_key(|(_, (other, _))| *other)
            .map(|(index, (_, _))| index);
        if let Some(index) = oldest
            && seq > self.preview[index].0
        {
            self.preview[index] = (seq, turn.clone());
        }
    }

    fn title(&self) -> Option<&str> {
        self.title.as_ref().map(|(_, text)| text.as_str())
    }

    fn searchable(&self) -> String {
        let mut ordered: Vec<(i64, u64, &String)> = self
            .search
            .iter()
            .map(|Reverse((seq, order, _, text))| (*seq, *order, text))
            .collect();
        // Newest first: the cap keeps the most recent turns.
        ordered.sort_unstable_by_key(|(seq, order, _)| (Reverse(*seq), Reverse(*order)));
        let mut text = String::new();
        for (_, _, body) in ordered {
            append_searchable(&mut text, body);
        }
        text
    }

    fn preview(&self) -> Vec<Turn> {
        let mut ordered: Vec<(i64, Turn)> = self.preview.clone();
        ordered.sort_by_key(|(seq, _)| *seq);
        ordered.into_iter().map(|(_, turn)| turn).collect()
    }
}

fn build_session(
    id: &str,
    directory: &str,
    time_updated_ms: i64,
    turns: &SessionTurns,
    origin: PathBuf,
) -> Session {
    let cwd = if directory.is_empty() {
        PathBuf::from("(unknown)")
    } else {
        PathBuf::from(directory)
    };
    let title = turns
        .title()
        .map(|text| truncate(text, TITLE_MAX))
        .unwrap_or_else(|| PLACEHOLDER_TITLE.into());
    let last_activity = Local
        .timestamp_millis_opt(time_updated_ms)
        .single()
        .unwrap_or_else(|| Local.timestamp_opt(0, 0).unwrap());

    // Newest-first, so the cap keeps the most recent turns — the same "recent
    // turns searchable" contract the file backends get from their tail-window
    // scan. Order inside the blob does not matter to the substring filter.
    let searchable = turns.searchable();
    let preview = turns.preview();

    Session {
        backend: OpencodeBackend::NAME,
        id: id.to_string(),
        cwd,
        title,
        last_activity,
        // Every message row passes through the accumulator, so the count is
        // exact even though nothing is retained per row.
        message_count: Some(turns.count),
        preview,
        possibly_live: is_possibly_live(last_activity),
        origin,
        searchable,
    }
}

/// One user/assistant message row → `Turn`. Skips rows whose role is
/// unknown or whose visible text is empty (e.g. assistant messages that
/// carry only reasoning/tool parts).
fn turn_from_row(kind: &str, data_json: &str) -> Option<Turn> {
    let role = Role::parse(kind)?;
    let v: Value = serde_json::from_str(data_json).ok()?;
    let text = match role {
        Role::User => v
            .get("text")
            .and_then(|t| t.as_str())
            .map(String::from)
            .unwrap_or_default(),
        Role::Assistant => extract_assistant_text(&v),
    };
    if text.trim().is_empty() {
        return None;
    }
    Some(Turn { role, text })
}

/// Concatenate the `type == "text"` parts of an assistant message's content
/// array. Reasoning and tool parts are not conversation text.
fn extract_assistant_text(v: &Value) -> String {
    match v.get("content") {
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| {
                if p.get("type").and_then(|t| t.as_str()) == Some("text") {
                    p.get("text").and_then(|t| t.as_str()).map(String::from)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

/// Opens the store read-only. No copy, no write path: SQLite is told not to
/// create or modify the database, and the busy timeout covers checkpoint and
/// recovery contention rather than ordinary reads.
fn open_readonly(db: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| {
        format!(
            "open {} read-only (a closed store needs its directory writable the \
             first time, so SQLite can create the WAL index)",
            db.display()
        )
    })?;
    conn.busy_timeout(READ_BUSY_TIMEOUT)
        .context("set busy timeout")?;
    Ok(conn)
}

/// Runs one view against a single read transaction. Without the transaction the
/// two queries in a scan could straddle a commit and report a session whose
/// messages came from a different version.
fn read_view<T>(db: &Path, view: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let mut conn = open_readonly(db)?;
    let txn = conn
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .with_context(|| format!("begin read transaction on {}", db.display()))?;
    // The path belongs on the failure: without it a WAL problem reads as a
    // generic statement error.
    let out = view(&txn).with_context(|| format!("read {}", db.display()))?;
    // Nothing was written; ending the transaction only releases the snapshot.
    drop(txn);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    /// Minimal schema with the columns the backend reads (the real db has
    /// more; the queries never touch them).
    fn create_db(dir: &Path) -> Connection {
        fs::create_dir_all(dir).unwrap();
        let conn = Connection::open(dir.join("opencode.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_v2 (
                id text PRIMARY KEY,
                parent_id text,
                directory text NOT NULL,
                time_archived integer,
                time_created integer NOT NULL,
                time_updated integer NOT NULL
             );
             CREATE TABLE session_message (
                id text PRIMARY KEY,
                session_id text NOT NULL,
                type text NOT NULL,
                seq integer NOT NULL,
                time_created integer NOT NULL,
                data text NOT NULL
             );",
        )
        .unwrap();
        conn
    }

    fn ins_session(conn: &Connection, id: &str, directory: &str, updated_ms: i64) {
        conn.execute(
            "INSERT INTO session_v2 (id, directory, time_created, time_updated) \
             VALUES (?1, ?2, 0, ?3)",
            (id, directory, updated_ms),
        )
        .unwrap();
    }

    fn ins_child(conn: &Connection, id: &str, parent: &str, directory: &str) {
        conn.execute(
            "INSERT INTO session_v2 (id, parent_id, directory, time_created, time_updated) \
             VALUES (?1, ?2, ?3, 0, 0)",
            (id, parent, directory),
        )
        .unwrap();
    }

    fn ins_archived(conn: &Connection, id: &str, directory: &str) {
        conn.execute(
            "INSERT INTO session_v2 (id, directory, time_archived, time_created, time_updated) \
             VALUES (?1, ?2, 123, 0, 0)",
            (id, directory),
        )
        .unwrap();
    }

    fn ins_msg(conn: &Connection, session: &str, kind: &str, seq: i64, data: Value) {
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, data) \
             VALUES (?1, ?2, ?3, ?4, 0, ?5)",
            (
                format!("{session}-{seq}"),
                session,
                kind,
                seq,
                data.to_string(),
            ),
        )
        .unwrap();
    }

    fn user_msg(text: &str) -> Value {
        json!({ "text": text })
    }

    fn asst_msg(text: &str) -> Value {
        json!({ "content": [ { "type": "text", "text": text } ] })
    }

    fn one_session(dir: &Path) -> Session {
        let mut s = scan_dir(dir).expect("scan ok");
        assert_eq!(s.len(), 1, "fixture must yield exactly one session");
        s.remove(0)
    }

    fn temp_dir(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("ccr-opencode-test-{name}-{}", std::process::id()));
        fs::remove_dir_all(&d).ok();
        d
    }

    #[test]
    fn scan_reads_sessions_with_cwd_and_activity() {
        let dir = temp_dir("basic");
        {
            let conn = create_db(&dir);
            ins_session(&conn, "ses_a", "/Users/me/proj", 1_792_440_281_310);
            ins_msg(&conn, "ses_a", "user", 1, user_msg("hello"));
            ins_msg(&conn, "ses_a", "assistant", 2, asst_msg("hi back"));
        }
        let s = one_session(&dir);
        assert_eq!(s.backend, "opencode");
        assert_eq!(s.id, "ses_a");
        assert_eq!(s.cwd, PathBuf::from("/Users/me/proj"));
        assert_eq!(s.title, "hello"); // last user message
        assert_eq!(s.message_count, Some(2));
        assert_eq!(s.preview.len(), 2);
        assert_eq!(
            s.last_activity.timestamp_millis(),
            1_792_440_281_310,
            "last_activity must come from session_v2.time_updated (ms)"
        );
        assert_eq!(s.origin, dir.join("opencode.db"));
        assert!(s.searchable.contains("hi back"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn child_and_archived_sessions_are_hidden() {
        let dir = temp_dir("toplevel");
        {
            let conn = create_db(&dir);
            ins_session(&conn, "ses_top", "/p", 100);
            ins_child(&conn, "ses_kid", "ses_top", "/p");
            ins_archived(&conn, "ses_old", "/p");
            ins_msg(&conn, "ses_top", "user", 1, user_msg("top"));
            ins_msg(&conn, "ses_kid", "user", 1, user_msg("kid"));
            ins_msg(&conn, "ses_old", "user", 1, user_msg("old"));
        }
        let sessions = scan_dir(&dir).expect("scan ok");
        let ids: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["ses_top"]);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn assistant_turns_keep_text_parts_only() {
        let dir = temp_dir("asst");
        {
            let conn = create_db(&dir);
            ins_session(&conn, "ses_x", "/p", 0);
            ins_msg(&conn, "ses_x", "user", 1, user_msg("what?"));
            ins_msg(
                &conn,
                "ses_x",
                "assistant",
                2,
                json!({ "content": [
                    { "type": "reasoning", "text": "thinking hard" },
                    { "type": "tool", "name": "shell", "state": {} },
                    { "type": "text", "text": "part one" },
                    { "type": "text", "text": "part two" },
                ]}),
            );
            // assistant message with only reasoning/tool parts → no turn
            ins_msg(
                &conn,
                "ses_x",
                "assistant",
                3,
                json!({ "content": [ { "type": "tool", "state": {} } ] }),
            );
            // synthetic / idle rows never become turns
            ins_msg(&conn, "ses_x", "synthetic", 4, json!({ "text": "noise" }));
            ins_msg(&conn, "ses_x", "idle", 5, json!({ "text": "noise" }));
        }
        let s = one_session(&dir);
        assert_eq!(s.message_count, Some(2));
        assert_eq!(s.title, "what?");
        assert_eq!(s.preview[1].text, "part one\npart two");
        assert!(!s.searchable.contains("noise"));
        assert!(!s.searchable.contains("thinking hard"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn long_history_capped_preview_and_newest_searchable() {
        let dir = temp_dir("long");
        {
            let conn = create_db(&dir);
            ins_session(&conn, "ses_l", "/p", 0);
            for i in 0..20 {
                ins_msg(&conn, "ses_l", "user", i, user_msg(&format!("msg {i}")));
            }
        }
        let s = one_session(&dir);
        assert_eq!(s.message_count, Some(20));
        assert_eq!(s.preview.len(), PREVIEW_TURNS);
        assert_eq!(s.preview.last().unwrap().text, "msg 19");
        assert_eq!(s.title, "msg 19");
        assert!(s.searchable.contains("msg 19"));
        assert!(s.searchable.contains("msg 0"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn searchable_keeps_newest_turns_when_cap_binds() {
        let dir = temp_dir("cap");
        {
            let conn = create_db(&dir);
            ins_session(&conn, "ses_c", "/p", 0);
            ins_msg(
                &conn,
                "ses_c",
                "user",
                0,
                user_msg("OLDESTNEEDLE at the start"),
            );
            for i in 0..2_000 {
                let filler = "filler ".repeat(100);
                ins_msg(&conn, "ses_c", "user", i + 1, user_msg(&filler));
            }
            ins_msg(
                &conn,
                "ses_c",
                "user",
                2_001,
                user_msg("NEWESTNEEDLE at the end"),
            );
        }
        let s = one_session(&dir);
        assert!(s.searchable.contains("newestneedle"));
        assert!(!s.searchable.contains("oldestneedle"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn session_without_user_messages_gets_placeholder() {
        let dir = temp_dir("placeholder");
        {
            let conn = create_db(&dir);
            ins_session(&conn, "ses_p", "/p", 0);
            ins_msg(&conn, "ses_p", "assistant", 1, asst_msg("just assistant"));
        }
        let s = one_session(&dir);
        assert_eq!(s.title, PLACEHOLDER_TITLE);
        assert_eq!(s.message_count, Some(1));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_db_is_not_an_error() {
        let dir = temp_dir("missing");
        assert!(scan_dir(&dir).unwrap().is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn resume_invocation_opens_session_in_cwd() {
        let s = Session {
            backend: "opencode",
            id: "ses_r".into(),
            cwd: PathBuf::from("/proj"),
            title: "t".into(),
            last_activity: Local::now(),
            message_count: Some(1),
            preview: Vec::new(),
            possibly_live: false,
            origin: PathBuf::from("<db>"),
            searchable: String::new(),
        };
        let cmd = OpencodeBackend.resume(&s);
        assert_eq!(cmd.get_program(), "opencode");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec!["--session", "ses_r"]
        );
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/proj")));
    }

    #[test]
    fn open_with_prompt_uses_prompt_flag() {
        let cmd = OpencodeBackend.open_with_prompt(Path::new("/proj"), "continue this");
        assert_eq!(cmd.get_program(), "opencode");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec!["--prompt", "continue this"]
        );
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/proj")));
    }

    #[test]
    fn all_turns_rereads_one_session_in_order() {
        let dir = temp_dir("allturns");
        {
            let conn = create_db(&dir);
            ins_session(&conn, "ses_1", "/p", 0);
            ins_session(&conn, "ses_2", "/p", 0);
            ins_msg(&conn, "ses_1", "user", 1, user_msg("one"));
            ins_msg(&conn, "ses_2", "user", 1, user_msg("other session"));
            ins_msg(&conn, "ses_1", "assistant", 2, asst_msg("two"));
        }
        let sessions = scan_dir(&dir).unwrap();
        let target = sessions.iter().find(|s| s.id == "ses_1").unwrap();
        let turns = OpencodeBackend.all_turns(target).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].text, "one");
        assert_eq!(turns[1].role, Role::Assistant);
        assert_eq!(turns[1].text, "two");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn all_turns_at_bails_by_design() {
        assert!(
            OpencodeBackend
                .all_turns_at(Path::new("/x/opencode.db"))
                .is_err()
        );
    }

    #[test]
    fn show_dumps_message_rows_as_jsonl() {
        let dir = temp_dir("show");
        {
            let conn = create_db(&dir);
            ins_session(&conn, "ses_s", "/p", 0);
            ins_msg(&conn, "ses_s", "user", 1, user_msg("visible text"));
            ins_msg(&conn, "ses_s", "idle", 2, json!({ "reason": "wait" }));
        }
        let sessions = scan_dir(&dir).unwrap();
        let out = OpencodeBackend.show(&sessions[0]).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["type"], "user");
        assert_eq!(first["data"]["text"], "visible text");
        let second: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["type"], "idle"); // raw rows, not filtered turns
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reads_a_live_wal_store_without_copying_it() {
        let dir = temp_dir("wal");
        // Hold the connection open across the scan: committed frames sit in
        // the -wal sidecar, exactly like the live service leaves them, so this
        // also covers reading a store whose writer is still running.
        let conn = create_db(&dir);
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        ins_session(&conn, "ses_w", "/p", 0);
        ins_msg(&conn, "ses_w", "user", 1, user_msg("wal row"));
        let sessions = scan_dir(&dir).expect("scan ok");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "wal row");
        drop(conn);
        fs::remove_dir_all(&dir).ok();
    }

    fn store_state(dir: &Path) -> Vec<(String, u64, i64)> {
        let mut state: Vec<(String, u64, i64)> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let meta = entry.metadata().unwrap();
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    meta.len(),
                    meta.modified()
                        .unwrap()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos() as i64,
                )
            })
            .collect();
        state.sort();
        state
    }

    #[test]
    fn a_turn_larger_than_the_cap_does_not_shrink_the_preview() {
        let dir = temp_dir("accum-huge");
        {
            let conn = create_db(&dir);
            ins_session(&conn, "ses_a", "/p", 0);
            for seq in 1..=PREVIEW_TURNS as i64 {
                ins_msg(
                    &conn,
                    "ses_a",
                    "user",
                    seq,
                    user_msg(&format!("turn {seq}")),
                );
            }
            let huge = "y".repeat(SEARCHABLE_CAP * 2);
            ins_msg(
                &conn,
                "ses_a",
                "assistant",
                PREVIEW_TURNS as i64 + 1,
                asst_msg(&huge),
            );
        }
        let s = one_session(&dir);
        assert_eq!(
            s.preview.len(),
            PREVIEW_TURNS,
            "an oversized turn must not evict the preview window"
        );
        assert!(!s.searchable.is_empty());
        assert!(s.searchable.len() <= SEARCHABLE_CAP);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn searchable_fills_its_cap_from_the_newest_turns() {
        let dir = temp_dir("accum-search");
        {
            let conn = create_db(&dir);
            ins_session(&conn, "ses_a", "/p", 0);
            // Enough ~900-byte turns to exceed the cap several times over, each
            // carrying a marker so the retained window is observable.
            for seq in 1..=400i64 {
                ins_msg(
                    &conn,
                    "ses_a",
                    "user",
                    seq,
                    user_msg(&format!("old{seq} {}", "z".repeat(900))),
                );
            }
        }
        let s = one_session(&dir);
        assert!(
            s.searchable.len() >= SEARCHABLE_CAP - 2000,
            "the searchable blob fills the cap: {}",
            s.searchable.len()
        );
        assert!(s.searchable.len() <= SEARCHABLE_CAP);
        assert!(
            s.searchable.contains("old400"),
            "the newest turns are the searchable ones"
        );
        assert!(
            !s.searchable.contains("old1\n"),
            "the oldest turns fall out of the window"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn turns_arriving_out_of_order_still_give_the_newest_title_and_preview() {
        let dir = temp_dir("accum-shuffled");
        {
            let conn = create_db(&dir);
            ins_session(&conn, "ses_a", "/p", 0);
            for (seq, text) in [
                (3, "third"),
                (1, "first"),
                (5, "fifth"),
                (2, "second"),
                (4, "fourth"),
            ] {
                ins_msg(&conn, "ses_a", "user", seq, user_msg(text));
            }
        }
        let s = one_session(&dir);
        assert_eq!(s.title, "fifth", "title is the newest user turn");
        let texts: Vec<&str> = s.preview.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["first", "second", "third", "fourth", "fifth"],
            "preview holds the newest turns, ascending by seq"
        );
        assert!(
            s.searchable.find("fifth") < s.searchable.find("first"),
            "searchable starts at the newest turn"
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// The pre-accumulator algorithm: every turn, newest first, appended with
    /// the same helper. Output from the accumulator has to match this exactly.
    fn reference_searchable(turns: &[(i64, String)]) -> String {
        let mut ordered: Vec<&(i64, String)> = turns.iter().collect();
        ordered.sort_by_key(|(seq, _)| *seq);
        let mut text = String::new();
        for (_, body) in ordered.iter().rev() {
            append_searchable(&mut text, body);
        }
        text
    }

    /// Fixture rows that break a naive window: a pair of turns whose boundary
    /// crosses the cap, an oversized turn, text that grows when lowercased
    /// (`İ`), text that shrinks when lowercased (`K` U+212A is three bytes and
    /// renders as one), four-byte scalars that leave a remainder at the cap, and
    /// interleaved short turns.
    fn adversarial_turns() -> Vec<(i64, String)> {
        let mut turns: Vec<(i64, String)> = Vec::new();
        turns.push((1, "İstanbul ".repeat(400))); // lowercases to a longer byte count
        turns.push((2, "a".repeat(60_000)));
        turns.push((3, "b".repeat(60_000))); // this pair straddles the cap
        turns.push((4, "c".repeat(SEARCHABLE_CAP * 2)));
        turns.push((5, "\u{212A}".repeat(30_000))); // 90 KB raw, 30 KB rendered
        turns.push((6, "😀".repeat(9_000))); // 36 KB raw, four-byte scalars
        for seq in 7..40 {
            turns.push((seq, format!("short-{seq}")));
        }
        turns
    }

    fn scan_with_arrival_order(turns: &[(i64, String)], order: &[usize], name: &str) -> Session {
        let dir = temp_dir(name);
        {
            let conn = create_db(&dir);
            ins_session(&conn, "ses_a", "/p", 0);
            for index in order {
                let (seq, body) = &turns[*index];
                if seq % 2 == 0 {
                    ins_msg(&conn, "ses_a", "user", *seq, user_msg(body));
                } else {
                    ins_msg(&conn, "ses_a", "assistant", *seq, asst_msg(body));
                }
            }
        }
        let session = one_session(&dir);
        fs::remove_dir_all(&dir).ok();
        session
    }

    #[test]
    fn searchable_matches_the_reference_renderer() {
        let turns = adversarial_turns();
        let order: Vec<usize> = (0..turns.len()).collect();
        let session = scan_with_arrival_order(&turns, &order, "reference-order");

        let expected = reference_searchable(&turns);
        let actual = session.searchable.clone();
        assert!(
            actual == expected,
            "accumulator {} bytes [{}] reference {} bytes [{}], first difference at byte {}",
            actual.len(),
            &actual[..actual.len().min(24)],
            expected.len(),
            &expected[..expected.len().min(24)],
            actual
                .bytes()
                .zip(expected.bytes())
                .position(|(a, b)| a != b)
                .unwrap_or(actual.len().min(expected.len()))
        );
        assert!(session.searchable.len() <= SEARCHABLE_CAP);
        assert!(
            session.searchable.len() >= SEARCHABLE_CAP - 5000,
            "the window must fill the cap: {}",
            session.searchable.len()
        );
    }

    /// A rendering that stops just before a four-byte scalar leaves up to three
    /// bytes unused, and an older turn can still fill them. Dropping every turn
    /// past the cutoff loses that tail: the reference renderer reaches the cap,
    /// the window would stop three bytes short.
    #[test]
    fn a_rendering_that_ends_mid_scalar_is_completed_from_older_turns() {
        let turns = vec![
            (1, "xy".to_string()),
            // 99,997 bytes of text then scalars that cannot fit, leaving the
            // rendering three bytes short of the cap.
            (
                2,
                format!("{}{}", "a".repeat(99_997), "\u{1F600}".repeat(11)),
            ),
        ];
        let session = scan_with_arrival_order(&turns, &[1, 0], "reference-tail");
        let expected = reference_searchable(&turns);

        assert!(
            session.searchable == expected,
            "window {} bytes, reference {} bytes",
            session.searchable.len(),
            expected.len()
        );
        assert!(
            session.searchable.ends_with("xy"),
            "the tail turn's text completes the rendering"
        );
    }

    /// The rendering spans two turns before it reaches the cap, and the tail that
    /// completes it needs three more turns — one byte each, because each older
    /// turn can only fit its separator before a four-byte scalar. A rule that
    /// keeps a fixed number of turns in total keeps one tail turn too few and
    /// stops a byte short of the reference.
    #[test]
    fn near_cap_tail_wider_than_the_row_count_matches_the_reference() {
        let mut turns: Vec<(i64, String)> =
            (1..=4).map(|seq| (seq, "\u{1F600}".to_string())).collect();
        turns.push((
            5,
            format!("{}{}", "b".repeat(49_996), "\u{1F600}".repeat(11)),
        ));
        turns.push((6, "a".repeat(50_000)));

        let expected = reference_searchable(&turns);
        for (index, arrival) in [
            (0, vec![0, 1, 2, 3, 4, 5]),
            (1, vec![5, 4, 3, 2, 1, 0]),
            (2, vec![3, 0, 5, 1, 4, 2]),
        ] {
            let session = scan_with_arrival_order(&turns, &arrival, &format!("wide-tail-{index}"));
            assert!(
                session.searchable == expected,
                "arrival {index}: window {} bytes, reference {} bytes",
                session.searchable.len(),
                expected.len()
            );
        }
    }

    /// Why the number of retained tail turns matters: each emoji-only turn can
    /// only contribute its separator, so one, two and three of them leave the
    /// rendering 99,998, 99,999 and 100,000 bytes long. Ten rows in total, so the
    /// deferred trim actually runs.
    #[test]
    fn the_number_of_tail_turns_changes_the_rendering() {
        let mut turns: Vec<(i64, String)> =
            (1..=9).map(|seq| (seq, "\u{1F600}".to_string())).collect();
        turns.push((
            10,
            format!("{}{}", "a".repeat(99_997), "\u{1F600}".repeat(11)),
        ));

        let expected = reference_searchable(&turns);
        assert_eq!(expected.len(), SEARCHABLE_CAP);

        for (index, arrival) in [
            (0, (0..turns.len()).collect::<Vec<_>>()),
            (1, (0..turns.len()).rev().collect::<Vec<_>>()),
        ] {
            let session = scan_with_arrival_order(&turns, &arrival, &format!("tail-count-{index}"));
            assert!(
                session.searchable == expected,
                "arrival {index}: window {} bytes, reference {} bytes",
                session.searchable.len(),
                expected.len()
            );
        }
    }

    /// Sweep of near-cap sessions: a long turn whose rendering stops short of the
    /// cap, followed by tails of different lengths and widths, each scanned in two
    /// arrival orders. Every one must equal the reference renderer byte for byte.
    ///
    /// This is the case that kept breaking the eviction rule: whether the newest
    /// turns already reach the scalar floor decides how many turns the rendering
    /// still needs after the cutoff, and a rule that counts rows kept in total
    /// cannot see that.
    #[test]
    fn near_cap_sessions_match_the_reference_renderer() {
        let tails = ["x", "yz", "\u{1F600}", "ab"];
        let mut cases = 0;
        for ascii in [99_993, 99_995, 99_997] {
            for emoji in [1, 4, 8, 11] {
                for tail_len in 0..6 {
                    let mut turns: Vec<(i64, String)> = Vec::new();
                    for index in 0..tail_len {
                        turns.push((index as i64 + 1, tails[index % tails.len()].to_string()));
                    }
                    let newest = tail_len as i64 + 1;
                    turns.push((
                        newest,
                        format!("{}{}", "a".repeat(ascii), "\u{1F600}".repeat(emoji)),
                    ));
                    let ascending: Vec<usize> = (0..turns.len()).collect();
                    let mut descending = ascending.clone();
                    descending.reverse();
                    for arrival in [ascending, descending] {
                        let name = format!("sweep-{ascii}-{emoji}-{tail_len}-{}", arrival[0]);
                        let session = scan_with_arrival_order(&turns, &arrival, &name);
                        let expected = reference_searchable(&turns);
                        assert!(
                            session.searchable == expected,
                            "{name}: window {} bytes, reference {} bytes",
                            session.searchable.len(),
                            expected.len()
                        );
                        cases += 1;
                    }
                }
            }
        }
        assert!(cases >= 140, "the sweep must cover the cases: {cases}");
    }

    /// Shrink-prone text near the cap: with retention judged on raw bytes the
    /// window keeps too few turns and the blob comes out short, because `K`
    /// U+212A renders as a single byte.
    #[test]
    fn shrink_prone_text_still_fills_the_cap() {
        let dir = temp_dir("reference-shrink");
        {
            let conn = create_db(&dir);
            ins_session(&conn, "ses_a", "/p", 0);
            for seq in 1..=40i64 {
                let body = "\u{212A}".repeat(2_500);
                ins_msg(&conn, "ses_a", "assistant", seq, asst_msg(&body));
            }
        }
        let session = one_session(&dir);
        assert!(
            session.searchable.len() >= SEARCHABLE_CAP - 8,
            "the cap must still be filled: {} bytes",
            session.searchable.len()
        );
        assert!(
            session.searchable.chars().all(|c| c == 'k' || c == '\n'),
            "only the lowercased text and its separators belong here"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn searchable_does_not_depend_on_row_arrival_order() {
        let turns = adversarial_turns();
        let ascending: Vec<usize> = (0..turns.len()).collect();
        let mut shuffled = ascending.clone();
        shuffled.rotate_left(7);
        shuffled.reverse();

        let first = scan_with_arrival_order(&turns, &ascending, "reference-ascending");
        let second = scan_with_arrival_order(&turns, &shuffled, "reference-shuffled");

        assert_eq!(
            first.searchable, second.searchable,
            "arrival order changed the text"
        );
        let preview_of = |s: &Session| -> Vec<(Role, String)> {
            s.preview.iter().map(|t| (t.role, t.text.clone())).collect()
        };
        assert_eq!(
            preview_of(&first),
            preview_of(&second),
            "arrival order changed the preview"
        );
        assert_eq!(first.title, second.title, "arrival order changed the title");
        assert_eq!(first.message_count, second.message_count);
    }

    #[test]
    fn unicode_turns_are_counted_and_capped_without_breaking_chars() {
        let dir = temp_dir("accum-unicode");
        {
            let conn = create_db(&dir);
            ins_session(&conn, "ses_a", "/p", 0);
            let umlauts = "äöüß".repeat(400); // ~3.2 KB of multibyte text
            for seq in 1..=60i64 {
                ins_msg(&conn, "ses_a", "assistant", seq, asst_msg(&umlauts));
            }
            ins_msg(&conn, "ses_a", "user", 61, user_msg("Grüße"));
        }
        let s = one_session(&dir);
        assert_eq!(s.title, "Grüße");
        assert!(s.searchable.len() <= SEARCHABLE_CAP);
        assert!(s.searchable.is_char_boundary(s.searchable.len()));
        assert_eq!(s.message_count, Some(61));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reading_the_store_does_not_modify_it() {
        let dir = temp_dir("readonly-untouched");
        {
            let conn = create_db(&dir);
            conn.pragma_update(None, "journal_mode", "WAL").unwrap();
            ins_session(&conn, "ses_a", "/p", 0);
            ins_msg(&conn, "ses_a", "user", 1, user_msg("hello"));
        } // closes the writer: sidecars are gone, exactly as OpenCode leaves a closed store
        let before = store_state(&dir);

        let sessions = scan_dir(&dir).expect("scan ok");
        assert_eq!(sessions.len(), 1);
        let _ = all_turns_for(&dir, &sessions[0]);
        let _ = show_for(&dir, &sessions[0]);

        let after = store_state(&dir);
        for (name, size, mtime) in &before {
            let now = after
                .iter()
                .find(|(other, _, _)| other == name)
                .unwrap_or_else(|| panic!("{name} disappeared"));
            assert_eq!(
                (&now.1, &now.2),
                (size, mtime),
                "{name} was written by a read"
            );
        }
        // A closed WAL store has no index, so the read creates the two sidecars
        // and nothing else; the database itself is untouched. This is the cost
        // of reading in place instead of copying, and it is documented on the
        // module.
        let created: Vec<&str> = after
            .iter()
            .map(|(name, _, _)| name.as_str())
            .filter(|name| !before.iter().any(|(was, _, _)| was == name))
            .collect();
        assert!(
            created
                .iter()
                .all(|name| name.ends_with("-shm") || name.ends_with("-wal")),
            "a read created unexpected files: {created:?}"
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// Runs through `read_view`, the function production uses, so removing the
    /// transaction there fails this test: a commit landing between the two
    /// queries of one view would show up as a changed count.
    #[test]
    fn one_view_sees_a_single_version_across_a_commit() {
        let dir = temp_dir("readonly-version");
        let writer = create_db(&dir);
        writer.pragma_update(None, "journal_mode", "WAL").unwrap();
        ins_session(&writer, "ses_a", "/p", 0);
        ins_msg(&writer, "ses_a", "user", 1, user_msg("first"));
        let db = dir.join("opencode.db");

        let (before, during) = read_view(&db, |conn| {
            let count = |conn: &Connection| -> i64 {
                conn.query_row("SELECT count(*) FROM session_message", [], |row| row.get(0))
                    .unwrap()
            };
            let before = count(conn);
            ins_session(&writer, "ses_b", "/p", 1);
            ins_msg(&writer, "ses_b", "user", 1, user_msg("second"));
            Ok((before, count(conn)))
        })
        .expect("read view");

        assert_eq!(
            before, during,
            "one view must see one version even across a commit"
        );
        let next: i64 = read_view(&db, |conn| {
            Ok(conn
                .query_row("SELECT count(*) FROM session_message", [], |row| row.get(0))
                .unwrap())
        })
        .unwrap();
        assert_eq!(next, before + 1, "the next view sees the commit");
        drop(writer);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_read_connection_refuses_writes() {
        let dir = temp_dir("readonly-refuses");
        {
            let conn = create_db(&dir);
            ins_session(&conn, "ses_a", "/p", 0);
        }
        let conn = open_readonly(&dir.join("opencode.db")).unwrap();
        let write = conn.execute("DELETE FROM session_v2", []);
        assert!(write.is_err(), "a read-only connection must reject writes");
        drop(conn);
        fs::remove_dir_all(&dir).ok();
    }

    fn all_turns_for(dir: &Path, session: &Session) -> Result<Vec<Turn>> {
        OpencodeBackend
            .all_turns(session)
            .map_err(|err| err.context(format!("all_turns against {}", dir.display())))
    }

    fn show_for(dir: &Path, session: &Session) -> Result<String> {
        OpencodeBackend
            .show(session)
            .map_err(|err| err.context(format!("show against {}", dir.display())))
    }
}
