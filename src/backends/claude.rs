use anyhow::{Context, Result};
use chrono::{DateTime, Local, TimeZone};
use serde_json::Value;
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Cursor};
use std::path::{Path, PathBuf};
use std::process::Command;

use rayon::prelude::*;

use crate::backends::Backend;
use crate::session::{
    PLACEHOLDER_TITLE, PREVIEW_TURNS, Role, Session, TITLE_MAX, Turn, append_searchable,
};
use crate::util::{is_possibly_live, truncate};

pub struct ClaudeBackend;

impl ClaudeBackend {
    const NAME: &'static str = "claude";

    /// Resolve the Claude Code `projects/` directory.
    /// Precedence: `CCR_CLAUDE_DIR` > `CLAUDE_CONFIG_DIR` + `/projects` > `~/.claude/projects`.
    fn projects_dir() -> Result<PathBuf> {
        if let Ok(dir) = std::env::var("CCR_CLAUDE_DIR") {
            return Ok(PathBuf::from(dir));
        }
        if let Ok(config) = std::env::var("CLAUDE_CONFIG_DIR") {
            return Ok(PathBuf::from(config).join("projects"));
        }
        let home = dirs::home_dir().context("no home dir")?;
        Ok(home.join(".claude").join("projects"))
    }
}

impl Backend for ClaudeBackend {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn scan(&self) -> Result<Vec<Session>> {
        let root = Self::projects_dir()?;
        if !root.exists() {
            return Ok(Vec::new());
        }
        let mut files = Vec::new();
        // Per-entry errors (permission denied, a dir removed mid-scan) skip
        // that entry only — one bad project dir must not hide every session.
        for entry in fs::read_dir(&root).with_context(|| format!("read_dir {}", root.display()))? {
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Ok(dir) = fs::read_dir(entry.path()) else {
                continue;
            };
            for f in dir.flatten() {
                let p = f.path();
                if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                files.push(p);
            }
        }
        // Parallel parse — dominates on NFS / shared filesystems where
        // per-file latency is the bottleneck (HPC home dirs, etc.).
        let out: Vec<Session> = files.par_iter().filter_map(|p| scan_one(p)).collect();
        Ok(out)
    }

    fn resume(&self, s: &Session) -> Command {
        let mut cmd = Command::new("claude");
        let cwd = launch_cwd(&s.origin).unwrap_or_else(|| s.cwd.clone());
        cmd.arg("--resume").arg(&s.id).current_dir(cwd);
        cmd
    }

    fn open_with_prompt(&self, cwd: &Path, prompt: &str) -> Command {
        let mut cmd = Command::new("claude");
        cmd.arg(prompt).current_dir(cwd);
        cmd
    }

    fn all_turns_at(&self, origin: &Path) -> Result<Vec<Turn>> {
        let file = fs::File::open(origin).with_context(|| format!("open {}", origin.display()))?;
        let reader = BufReader::new(file);
        let mut turns = Vec::new();
        for line in reader.lines() {
            let Ok(line) = line else { continue };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(role) = v.get("type").and_then(|t| t.as_str()).and_then(Role::parse) else {
                continue;
            };
            let Some(content) = v.get("message").and_then(|m| m.get("content")) else {
                continue;
            };
            let text = extract_text(content);
            if text.trim().is_empty() {
                continue;
            }
            turns.push(Turn { role, text });
        }
        Ok(turns)
    }
}

/// How much of the file head to search for the launch cwd. The first records
/// of a session carry it; the bound keeps resume snappy on huge files.
const LAUNCH_CWD_WINDOW: u64 = 256 * 1024;

/// First `cwd` recorded in the session file — the directory the session was
/// launched from. Claude Code stores the file under that directory's encoding
/// in `projects/`, and `claude --resume <id>` only searches the store slot for
/// the current working directory, so resume must run from the launch cwd.
/// `Session.cwd` is not that: it comes from the tail window, which reports the
/// *latest* cwd when a session changed directory mid-conversation.
fn launch_cwd(origin: &Path) -> Option<PathBuf> {
    use std::io::Read;
    let file = fs::File::open(origin).ok()?;
    let reader = BufReader::new(file.take(LAUNCH_CWD_WINDOW));
    for line in reader.lines() {
        let Ok(line) = line else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(c) = v.get("cwd").and_then(|c| c.as_str()) {
            return Some(PathBuf::from(c));
        }
    }
    None
}

/// Parse one Claude session from a bounded tail window, growing the window
/// (up to `TAIL_WINDOW_MAX`) only while the title is still the placeholder and
/// the file start has not been reached. Returns `None` on unreadable files or
/// empty ids.
fn scan_one(path: &std::path::Path) -> Option<Session> {
    let id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())?
        .to_string();
    crate::tail::scan_windowed(
        path,
        crate::tail::TAIL_WINDOW_INITIAL,
        crate::tail::TAIL_WINDOW_MAX,
        |text, _reached_start| {
            parse_session_from_reader(&id, path.to_path_buf(), Cursor::new(text)).ok()
        },
    )
}

fn extract_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.to_string(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|c| {
                if c.get("type").and_then(|t| t.as_str()) == Some("text") {
                    c.get("text").and_then(|t| t.as_str()).map(String::from)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

pub(crate) fn parse_session_from_reader(
    id: &str,
    origin: PathBuf,
    reader: impl BufRead,
) -> Result<Session> {
    let mut cwd: Option<PathBuf> = None;
    let mut title: Option<String> = None;
    let mut last_ts: Option<DateTime<Local>> = None;
    let mut message_count = 0usize;
    let mut turns: VecDeque<Turn> = VecDeque::with_capacity(PREVIEW_TURNS);
    let mut searchable = String::new();

    for line in reader.lines() {
        let Ok(line) = line else { continue };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if let Some(c) = v.get("cwd").and_then(|c| c.as_str())
            && cwd.is_none()
        {
            cwd = Some(PathBuf::from(c));
        }
        if let Some(ts) = v.get("timestamp").and_then(|t| t.as_str())
            && let Ok(parsed) = DateTime::parse_from_rfc3339(ts)
        {
            last_ts = Some(parsed.with_timezone(&Local));
        }

        let Some(role) = v.get("type").and_then(|t| t.as_str()).and_then(Role::parse) else {
            continue;
        };

        let Some(content) = v.get("message").and_then(|m| m.get("content")) else {
            continue;
        };
        let text = extract_text(content);
        if text.trim().is_empty() {
            continue;
        }
        message_count += 1;
        if role == Role::User {
            title = Some(truncate(&text, TITLE_MAX));
        }
        append_searchable(&mut searchable, &text);
        if turns.len() == PREVIEW_TURNS {
            turns.pop_front();
        }
        turns.push_back(Turn { role, text });
    }

    let cwd = cwd.unwrap_or_else(|| PathBuf::from("(unknown)"));
    let title = title.unwrap_or_else(|| PLACEHOLDER_TITLE.into());
    let last_activity = last_ts.unwrap_or_else(|| Local.timestamp_opt(0, 0).unwrap());

    Ok(Session {
        backend: ClaudeBackend::NAME,
        id: id.to_string(),
        cwd,
        title,
        last_activity,
        message_count: Some(message_count),
        preview: turns.into_iter().collect(),
        possibly_live: is_possibly_live(last_activity),
        origin,
        searchable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn parse(jsonl: &str) -> Session {
        parse_session_from_reader("abc-123", PathBuf::from("<test>"), Cursor::new(jsonl))
            .expect("parse ok")
    }

    #[test]
    fn last_user_message_becomes_title() {
        let jsonl = r#"{"type":"user","cwd":"/home/me/proj","timestamp":"2026-04-19T10:00:00Z","message":{"content":"hello world"}}
{"type":"assistant","timestamp":"2026-04-19T10:00:01Z","message":{"content":"hi back"}}
{"type":"user","cwd":"/home/me/proj","timestamp":"2026-04-19T10:00:02Z","message":{"content":"follow up question"}}
"#;
        let s = parse(jsonl);
        assert_eq!(s.id, "abc-123");
        assert_eq!(s.backend, "claude");
        assert_eq!(s.cwd, PathBuf::from("/home/me/proj"));
        assert_eq!(s.title, "follow up question");
        assert_eq!(s.message_count, Some(3));
        assert_eq!(s.preview.len(), 3);
        assert_eq!(s.preview[0].role, Role::User);
        assert_eq!(s.preview[1].role, Role::Assistant);
        assert_eq!(s.preview[2].role, Role::User);
    }

    #[test]
    fn empty_content_is_skipped_for_title() {
        let jsonl = r#"{"type":"user","cwd":"/x","timestamp":"2026-04-19T10:00:00Z","message":{"content":""}}
{"type":"user","cwd":"/x","timestamp":"2026-04-19T10:00:01Z","message":{"content":"real"}}
"#;
        let s = parse(jsonl);
        assert_eq!(s.title, "real");
        assert_eq!(s.message_count, Some(1));
    }

    #[test]
    fn array_content_extracts_text_parts() {
        let jsonl = r#"{"type":"user","cwd":"/x","timestamp":"2026-04-19T10:00:00Z","message":{"content":[{"type":"text","text":"hi there"},{"type":"image","source":"..."}]}}
"#;
        let s = parse(jsonl);
        assert_eq!(s.title, "hi there");
    }

    #[test]
    fn no_user_messages_gives_placeholder_title() {
        let jsonl = r#"{"type":"permission-mode","sessionId":"x"}
{"type":"file-history-snapshot"}
"#;
        let s = parse(jsonl);
        assert_eq!(s.title, "(no user message)");
        assert_eq!(s.message_count, Some(0));
    }

    #[test]
    fn malformed_lines_do_not_abort_parse() {
        let jsonl = "not json\n\n{\"type\":\"user\",\"cwd\":\"/x\",\"timestamp\":\"2026-04-19T10:00:00Z\",\"message\":{\"content\":\"ok\"}}\n";
        let s = parse(jsonl);
        assert_eq!(s.title, "ok");
        assert_eq!(s.message_count, Some(1));
    }

    #[test]
    fn long_title_is_truncated() {
        let long = "x".repeat(200);
        let jsonl = format!(
            r#"{{"type":"user","cwd":"/x","timestamp":"2026-04-19T10:00:00Z","message":{{"content":"{long}"}}}}
"#
        );
        let s = parse(&jsonl);
        assert!(s.title.chars().count() <= TITLE_MAX + 1);
        assert!(s.title.ends_with('…'));
    }

    #[test]
    fn cwd_comes_from_first_record_that_has_it() {
        let jsonl = r#"{"type":"permission-mode","sessionId":"x"}
{"type":"user","cwd":"/first","timestamp":"2026-04-19T10:00:00Z","message":{"content":"hi"}}
{"type":"user","cwd":"/second","timestamp":"2026-04-19T10:00:01Z","message":{"content":"hey"}}
"#;
        let s = parse(jsonl);
        assert_eq!(s.cwd, PathBuf::from("/first"));
    }

    #[test]
    fn preview_is_capped_at_last_preview_turns() {
        let mut jsonl = String::new();
        for i in 0..20 {
            jsonl.push_str(&format!(
                r#"{{"type":"user","cwd":"/x","timestamp":"2026-04-19T10:00:00Z","message":{{"content":"msg {i}"}}}}
"#
            ));
        }
        let s = parse(&jsonl);
        assert_eq!(s.message_count, Some(20));
        assert_eq!(s.preview.len(), PREVIEW_TURNS);
        assert_eq!(s.preview.last().unwrap().text, "msg 19");
    }

    #[test]
    fn scan_one_reads_tail_and_nulls_count() {
        use std::io::Write;
        let mut path = std::env::temp_dir();
        path.push("ccr-claude-scan-one.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        for i in 0..50 {
            writeln!(
                f,
                r#"{{"type":"user","cwd":"/proj","timestamp":"2026-04-19T10:00:0{}Z","message":{{"content":"msg {}"}}}}"#,
                i % 10, i
            )
            .unwrap();
        }
        let s = scan_one(&path).expect("session");
        assert_eq!(s.cwd, std::path::PathBuf::from("/proj"));
        assert!(s.title.starts_with("msg "));
        assert_eq!(s.message_count, None); // tail window => count not computed
        assert_eq!(s.preview.len(), PREVIEW_TURNS);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn full_searchable_covers_turns_beyond_tail_window() {
        use std::io::Write;
        let mut path = std::env::temp_dir();
        path.push(format!("ccr-full-searchable-{}.jsonl", std::process::id()));
        let mut f = std::fs::File::create(&path).unwrap();
        // First message carries the needle; ~75KB of filler pushes it beyond
        // the 64KB initial tail window (title resolves in that window, so the
        // scan never grows it back to the file start).
        writeln!(
            f,
            r#"{{"type":"user","cwd":"/p","timestamp":"2026-04-19T10:00:00Z","message":{{"content":"earlyneedle77 from the very first turn"}}}}"#
        )
        .unwrap();
        for i in 0..500 {
            writeln!(
                f,
                r#"{{"type":"user","cwd":"/p","timestamp":"2026-04-19T10:00:00Z","message":{{"content":"filler message number {i} padding padding padding padding padding padding"}}}}"#
            )
            .unwrap();
        }
        let s = scan_one(&path).expect("session");
        assert!(
            !s.searchable.contains("earlyneedle77"),
            "tail-window searchable unexpectedly reached the file start — grow the filler"
        );
        let full = crate::backends::full_history(&ClaudeBackend, &path)
            .expect("readable")
            .searchable;
        assert!(full.contains("earlyneedle77"));
        assert!(full.contains("filler message number 0"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn resume_runs_from_launch_cwd_not_latest_cwd() {
        use std::io::Write;
        let mut path = std::env::temp_dir();
        path.push(format!(
            "ccr-resume-launch-cwd-{}.jsonl",
            std::process::id()
        ));
        let mut f = std::fs::File::create(&path).unwrap();
        // Session launched at /launch/root, then cd'd to a subdirectory.
        // ~75KB of filler pushes the first record beyond the 64KB tail window,
        // so the scan only ever sees the post-cd cwd.
        writeln!(
            f,
            r#"{{"type":"user","cwd":"/launch/root","timestamp":"2026-04-19T10:00:00Z","message":{{"content":"start"}}}}"#
        )
        .unwrap();
        for i in 0..500 {
            writeln!(
                f,
                r#"{{"type":"user","cwd":"/launch/root/sub","timestamp":"2026-04-19T10:00:01Z","message":{{"content":"filler message number {i} padding padding padding padding padding padding"}}}}"#
            )
            .unwrap();
        }
        let s = scan_one(&path).expect("session");
        assert_eq!(
            s.cwd,
            PathBuf::from("/launch/root/sub"),
            "tail-window scan should report the latest cwd — grow the filler if not"
        );
        let cmd = ClaudeBackend.resume(&s);
        assert_eq!(
            cmd.get_current_dir(),
            Some(Path::new("/launch/root")),
            "resume must run from the launch cwd or `claude --resume` won't find the session"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn resume_falls_back_to_session_cwd_when_origin_unreadable() {
        let jsonl = r#"{"type":"user","cwd":"/proj","timestamp":"2026-04-19T10:00:00Z","message":{"content":"hi"}}
"#;
        let s = parse_session_from_reader(
            "abc-123",
            PathBuf::from("/nonexistent/origin.jsonl"),
            Cursor::new(jsonl),
        )
        .unwrap();
        let cmd = ClaudeBackend.resume(&s);
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/proj")));
    }

    #[test]
    fn open_with_prompt_passes_prompt_positionally() {
        let cmd = ClaudeBackend.open_with_prompt(Path::new("/proj"), "continue this");
        assert_eq!(cmd.get_program(), "claude");
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), vec!["continue this"]);
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/proj")));
    }

    #[test]
    fn tail_scan_searchable_covers_recent_turns() {
        use std::io::Write;
        let mut path = std::env::temp_dir();
        path.push("ccr-claude-searchable.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        for i in 0..30 {
            writeln!(
                f,
                r#"{{"type":"user","cwd":"/p","timestamp":"2026-04-19T10:00:00Z","message":{{"content":"needle{}"}}}}"#,
                i
            )
            .unwrap();
        }
        let s = scan_one(&path).expect("session");
        // recent turns are present in searchable
        assert!(s.searchable.contains("needle29"));
        std::fs::remove_file(&path).ok();
    }
}
